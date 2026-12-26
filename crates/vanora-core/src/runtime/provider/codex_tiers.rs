//! Account-specific Fast, Persistent, and default-reasoning metadata from the ChatGPT Codex model catalog.

use std::{collections::BTreeMap, path::Path, time::Duration};

use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::openai_codex::{DEFAULT_CODEX_BASE_URL, codex_user_agent, extract_account_id};
use crate::runtime::{ModelRecord, storage::cache};

// Keep these rows separate from the unscoped model metadata for openai-codex.
const CACHE_ID: &str = "openai-codex-speeds";

#[derive(Deserialize)]
struct Catalog {
    models: Vec<Model>,
}

#[derive(Deserialize)]
struct Model {
    slug: String,
    #[serde(default)]
    service_tiers: Vec<Tier>,
    #[serde(default)]
    default_reasoning_level: Option<String>,
    #[serde(default)]
    supported_reasoning_levels: Vec<Value>,
    model_messages: Option<ModelMessages>,
}

#[derive(Deserialize)]
struct ModelMessages {
    persistent_turn_budget: Option<TurnBudget>,
}

/// Only use timing parameters from the account catalog. Remote prompt text
/// does not become a Vanora developer instruction.
#[derive(Clone, Copy, Deserialize, Serialize)]
pub(crate) struct TurnBudget {
    pub budget_seconds: u32,
    pub refresh_interval_seconds: Option<u32>,
}

const BUDGET_KEY: &str = "codexPersistentBudget";

pub(crate) fn persistent_budget(model: &ModelRecord) -> Option<TurnBudget> {
    let budget: TurnBudget = serde_json::from_value(model.extra.get(BUDGET_KEY)?.clone()).ok()?;
    (budget.budget_seconds > 0).then_some(budget)
}

fn normalize_default_reasoning_level(level: Option<&str>) -> Option<&'static str> {
    match level?.trim().to_ascii_lowercase().as_str() {
        "none" | "off" => Some("off"),
        "minimal" => Some("minimal"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        "persistent" => Some("persistent"),
        _ => None,
    }
}

#[derive(Deserialize)]
struct Tier {
    id: String,
    description: Option<String>,
}

fn scope(account: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(account.as_bytes()))
}

impl Catalog {
    fn save(self, path: &Path, account: &str) -> Result<()> {
        let mut descriptions = BTreeMap::new();
        for model in self.models {
            let fast = model
                .service_tiers
                .iter()
                .find(|tier| tier.id == "priority")
                .map(|tier| {
                    tier.description
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("increased usage")
                });
            let budget = model
                .model_messages
                .and_then(|messages| messages.persistent_turn_budget)
                .filter(|budget| {
                    budget.budget_seconds != 0
                        && model
                            .supported_reasoning_levels
                            .iter()
                            .any(|level| level["effort"] == "persistent")
                });
            let default_level =
                normalize_default_reasoning_level(model.default_reasoning_level.as_deref());
            if fast.is_some() || budget.is_some() || default_level.is_some() {
                descriptions.insert(
                    model.slug,
                    json!({"fast": fast, "budget": budget, "default": default_level}),
                );
            }
        }
        // A successful empty result revokes any previously advertised tiers.
        cache::put_scoped_catalog(
            &mut cache::open(path)?,
            CACHE_ID,
            &scope(account),
            &descriptions,
            8,
        )
    }
}

fn official(base: Option<&str>) -> bool {
    base.is_none_or(|url| url.trim_end_matches('/') == DEFAULT_CODEX_BASE_URL)
}

pub(crate) async fn refresh(credential: Option<&str>, base: Option<&str>) -> Result<()> {
    if !official(base) {
        return Ok(());
    }
    let stored;
    let token = match credential {
        Some(token) => token,
        None => {
            stored = super::resolve_pi_credential_token("openai-codex").await?;
            let Some(token) = stored.as_deref() else {
                return Ok(());
            };
            token
        }
    };
    let account = extract_account_id(token)?;
    let catalog = super::http_client::shared_provider_client()?
        .get(format!("{DEFAULT_CODEX_BASE_URL}/codex/models"))
        .query(&[("client_version", "0.177.3")])
        .bearer_auth(token)
        .header("chatgpt-account-id", &account)
        .header("originator", "pi")
        .header("user-agent", codex_user_agent(None))
        .timeout(Duration::from_secs(4))
        .send()
        .await?
        .error_for_status()?
        .json::<Catalog>()
        .await?;
    catalog.save(
        &cache::path(&crate::runtime::resolve_agent_dir()?),
        &account,
    )
}

fn stored_account() -> Option<String> {
    let credentials = super::credentials::stored_credentials().ok()?;
    let auth = credentials.get("openai-codex")?;
    extract_account_id(auth["access"].as_str()?).ok()
}

pub(crate) fn apply(models: &mut [ModelRecord], credential: Option<&str>, base: Option<&str>) {
    let account = match credential {
        Some(token) => extract_account_id(token).ok(),
        None => stored_account(),
    };
    let path = crate::runtime::resolve_agent_dir()
        .ok()
        .map(|dir| cache::path(&dir));
    let tiers = path
        .as_deref()
        .zip(account.as_deref())
        .filter(|_| official(base));
    apply_cached(models, tiers);
}

fn apply_cached(models: &mut [ModelRecord], source: Option<(&Path, &str)>) {
    let tiers = source.and_then(|(path, account)| {
        cache::scoped_catalog(path, CACHE_ID, &scope(account))
            .ok()
            .flatten()
    });
    for model in models {
        model.extra.remove("fastDescription");
        model.extra.remove(BUDGET_KEY);
        model.extra.remove("defaultThinkingLevel");
        if official(model.base_url.as_deref())
            && let Some(entry) = tiers.as_ref().and_then(|map| map.get(&model.id))
        {
            // Older cache entries contain only the priority tier description.
            if let Some(text) = entry.as_str().or_else(|| entry["fast"].as_str()) {
                model
                    .extra
                    .insert("fastDescription".into(), Value::String(text.to_owned()));
            }
            if entry["budget"].is_object() {
                model
                    .extra
                    .insert(BUDGET_KEY.into(), entry["budget"].clone());
            }
            if let Some(level) = normalize_default_reasoning_level(entry["default"].as_str()) {
                model.extra.insert(
                    "defaultThinkingLevel".into(),
                    Value::String(level.to_owned()),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{ThinkingLevel, ThinkingSelection};
    use serde_json::json;

    #[test]
    fn codex_fast_persistent_and_default_level_follow_account_catalog_across_refreshes()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = cache::path(dir.path());
        let mut models = crate::runtime::model_catalog::parse_provider_catalog(
            "openai-codex",
            json!([
                {"id":"gpt-6.2-sol", "api":"openai-codex-responses"},
                {"id":"gpt-next", "api":"openai-codex-responses", "reasoning":true}
            ]),
        )?;
        let catalog: Catalog = serde_json::from_value(json!({"models":[
            {"slug":"gpt-6.2-sol", "service_tiers":[{"id":"ultrafast"}]},
            {"slug":"gpt-next",
             "service_tiers":[{"id":"priority","description":"account speed"}],
             "default_reasoning_level":"high",
             "supported_reasoning_levels":[{"effort":"persistent"}],
             "model_messages":{"persistent_turn_budget":{"budget_seconds":86400,"refresh_interval_seconds":43200}}}
        ]}))?;
        catalog.save(&path, "first")?;
        apply_cached(&mut models, Some((&path, "first")));
        assert!(!models[0].supports_fast());
        assert_eq!(models[1].fast_description(), Some("account speed"));
        assert!(models[1].supports_persistent());
        assert_eq!(
            models[1].declared_default_thinking_selection(),
            Some(ThinkingSelection::Level(ThinkingLevel::High))
        );
        apply_cached(&mut models, Some((&path, "second")));
        assert!(!models[1].supports_fast());
        assert!(!models[1].supports_persistent());
        assert_eq!(models[1].declared_default_thinking_selection(), None);
        let revoked: Catalog = serde_json::from_value(json!({"models":[{"slug":"gpt-next"}]}))?;
        revoked.save(&path, "first")?;
        apply_cached(&mut models, Some((&path, "first")));
        assert!(!models[1].supports_fast());
        assert!(!models[1].supports_persistent());
        assert_eq!(models[1].declared_default_thinking_selection(), None);
        Ok(())
    }
}
