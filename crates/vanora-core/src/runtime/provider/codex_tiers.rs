//! Account-specific Fast availability from the ChatGPT Codex model catalog.

use std::{collections::BTreeMap, path::Path, time::Duration};

use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::Value;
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
            if let Some(tier) = model
                .service_tiers
                .into_iter()
                .find(|tier| tier.id == "priority")
            {
                let text = tier
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("increased usage");
                descriptions.insert(model.slug, text.to_owned());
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
        if official(model.base_url.as_deref())
            && let Some(Value::String(text)) = tiers.as_ref().and_then(|map| map.get(&model.id))
        {
            model
                .extra
                .insert("fastDescription".into(), Value::String(text.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn codex_fast_follows_account_catalog_across_refreshes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = cache::path(dir.path());
        let mut models = crate::runtime::model_catalog::parse_provider_catalog(
            "openai-codex",
            json!([
                {"id":"gpt-6.2-sol", "api":"openai-codex-responses"},
                {"id":"gpt-next", "api":"openai-codex-responses"}
            ]),
        )?;
        let catalog: Catalog = serde_json::from_value(json!({"models":[
            {"slug":"gpt-6.2-sol", "service_tiers":[{"id":"ultrafast"}]},
            {"slug":"gpt-next", "service_tiers":[{"id":"priority","description":"account speed"}]}
        ]}))?;
        catalog.save(&path, "first")?;
        apply_cached(&mut models, Some((&path, "first")));
        assert!(!models[0].supports_fast());
        assert_eq!(models[1].fast_description(), Some("account speed"));
        apply_cached(&mut models, Some((&path, "second")));
        assert!(!models[1].supports_fast());
        let revoked: Catalog = serde_json::from_value(json!({"models":[{"slug":"gpt-next"}]}))?;
        revoked.save(&path, "first")?;
        apply_cached(&mut models, Some((&path, "first")));
        assert!(!models[1].supports_fast());
        Ok(())
    }
}
