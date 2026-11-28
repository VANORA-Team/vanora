//! Models and API key usage from the Vanora API gateway.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{ModelRecord, model_catalog::parse_provider_catalog};

pub(crate) const ID: &str = "vanora";
pub(super) const BASE_URL: &str = "https://vanora.dev/v1";
const ISSUER: &str = "https://auth.vanora.dev/realms/vanora";
pub(super) const CLIENT_ID: &str = "vanora-desktop";
pub(super) const AUTHORIZATION_URL: &str =
    "https://auth.vanora.dev/realms/vanora/protocol/openid-connect/auth";
pub(super) const TOKEN_URL: &str =
    "https://auth.vanora.dev/realms/vanora/protocol/openid-connect/token";
const ORIGIN: &str = "https://vanora.dev";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_CATALOGS: usize = 8;

type Catalog = Arc<[ModelRecord]>;

struct CatalogEntry {
    credential: [u8; 32],
    models: Catalog,
}

static CATALOGS: Mutex<VecDeque<CatalogEntry>> = Mutex::new(VecDeque::new());

/// The synchronous picker can identify models without resolving a credential.
pub(super) fn current_catalog() -> Option<Vec<ModelRecord>> {
    let models = CATALOGS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .front()
        .map(|entry| Arc::clone(&entry.models))?;
    Some(
        models
            .iter()
            .cloned()
            .map(|mut model| {
                model.cost = Default::default();
                model
            })
            .collect(),
    )
}

/// Resolve metadata and prices only for the credential that fetched them.
pub(super) fn catalog_for_credential(credential: &str) -> Option<Catalog> {
    let fingerprint: [u8; 32] = Sha256::digest(credential.as_bytes()).into();
    CATALOGS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|entry| entry.credential == fingerprint)
        .map(|entry| Arc::clone(&entry.models))
}

pub(super) fn remember_catalog(credential: &str, models: Vec<ModelRecord>) {
    let credential = Sha256::digest(credential.as_bytes()).into();
    let mut catalogs = CATALOGS.lock().unwrap_or_else(PoisonError::into_inner);
    catalogs.retain(|entry| entry.credential != credential);
    catalogs.push_front(CatalogEntry {
        credential,
        models: models.into(),
    });
    catalogs.truncate(MAX_CATALOGS);
}

pub(super) fn forget_catalogs() {
    CATALOGS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

#[derive(Deserialize)]
pub(super) struct TokenResponse {
    pub(super) access_token: String,
    pub(super) refresh_token: Option<String>,
    expires_in: u64,
}

impl TokenResponse {
    pub(super) fn expiry_ms(&self) -> Result<u64> {
        if self.expires_in == 0 || self.access_token.is_empty() {
            bail!("Vanora OAuth response has an empty or expired access token");
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        let expires = now
            .as_millis()
            .saturating_add(u128::from(self.expires_in).saturating_mul(1000));
        expires
            .try_into()
            .context("Vanora OAuth expiry is out of range")
    }
}

/// Identify access tokens from the same desktop login after a token rotation.
pub(super) fn oauth_session_id(token: &str) -> Option<String> {
    let claims = token.split('.').nth(1)?;
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).ok()?).ok()?;
    if claims.get("iss")?.as_str()? != ISSUER || claims.get("azp")?.as_str()? != CLIENT_ID {
        return None;
    }
    claims
        .get("sid")?
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

pub(super) async fn models(credential: &str) -> Result<Vec<ModelRecord>> {
    let payload = get_json("/v1/config", credential).await?;
    parse_models(payload)
}

pub(crate) async fn refresh_catalog(credential: &str) -> Result<()> {
    let models = models(credential).await?;
    remember_catalog(credential, models);
    Ok(())
}

fn parse_models(payload: Value) -> Result<Vec<ModelRecord>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GatewayConfig {
        base_url: Option<String>,
        models: Vec<Value>,
    }

    let config: GatewayConfig =
        serde_json::from_value(payload).context("decode Vanora API model config")?;
    let base_url = config.base_url.as_deref().unwrap_or(BASE_URL);
    let endpoint = Url::parse(base_url).context("invalid Vanora API config baseUrl")?;
    let origin = Url::parse(ORIGIN).expect("Vanora gateway has a valid origin");
    // Requests reuse the credential that retrieved the catalog.
    if endpoint.origin() != origin.origin()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        bail!("Vanora API config baseUrl must be a gateway URL");
    }
    let base_url = endpoint.as_str().trim_end_matches('/');
    let google_url = origin.join("/v1beta")?;
    let chat_entries = config
        .models
        .into_iter()
        .filter_map(|mut model| {
            let entry = model.as_object_mut()?;
            if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
                return None;
            }
            let api = entry.get("api")?.as_str()?;
            let endpoint = match api {
                "openai-completions" | "openai-responses" | "anthropic-messages" => base_url,
                "google-generative-ai" => google_url.as_str(),
                _ => return None,
            };
            entry.insert("baseUrl".to_owned(), Value::String(endpoint.to_owned()));
            entry.remove("headers");
            if entry.get("cost").is_some_and(Value::is_null) {
                entry.remove("cost");
            }
            Some(model)
        })
        .collect::<Vec<_>>();
    parse_provider_catalog(ID, Value::Array(chat_entries))
}

pub(super) async fn api_key_summary(credential: &str) -> Result<String> {
    let payload = get_json("/api/usage/token/", credential).await?;
    let usage: KeyUsage = serde_json::from_value(
        payload
            .get("data")
            .cloned()
            .context("Vanora API usage has no data")?,
    )
    .context("decode Vanora API key usage")?;
    Ok(usage.summary())
}

async fn get_json(path: &str, credential: &str) -> Result<Value> {
    if credential.is_empty() {
        bail!("Vanora API requires a credential");
    }
    let response = super::http_client::shared_provider_client()?
        .get(format!("{ORIGIN}{path}"))
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(credential)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .with_context(|| format!("request Vanora API {path}"))?;
    let status = response.status();
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        bail!("Vanora API rejected the credential ({status}); sign in again with /login vanora");
    }
    if !status.is_success() {
        bail!("Vanora API {path} returned {status}");
    }
    response
        .json()
        .await
        .with_context(|| format!("decode Vanora API {path} response"))
}

#[derive(Deserialize)]
struct KeyUsage {
    name: Option<String>,
    remaining: Option<Remaining>,
    expires_at: Option<u64>,
}

#[derive(Deserialize)]
struct Remaining {
    currency: String,
    key: Option<f64>,
    wallet: Option<f64>,
}

impl KeyUsage {
    fn summary(self) -> String {
        let mut parts = Vec::new();
        if let Some(name) = self.name.filter(|name| !name.trim().is_empty()) {
            parts.push(format!("Key: {name}"));
        }
        if let Some(remaining) = self.remaining {
            if let Some(key) = remaining.key {
                parts.push(format!("Key balance: {} {key}", remaining.currency));
            }
            if let Some(wallet) = remaining.wallet {
                parts.push(format!("Wallet: {} {wallet}", remaining.currency));
            }
        }
        if let Some(expires_at) = self.expires_at.filter(|expires_at| *expires_at > 0)
            && let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH)
        {
            let remaining = expires_at.saturating_sub(now.as_secs());
            match remaining {
                0 => parts.push("Key expired".to_owned()),
                1..=3599 => parts.push("Key expires in under an hour".to_owned()),
                3600..=86399 => parts.push(format!("Key expires in {}h", remaining / 3600)),
                _ => parts.push(format!("Key expires in {}d", remaining / 86_400)),
            }
        }
        parts.join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn vanora_config_loads_enabled_chat_models_and_advertised_metadata() {
        let models = parse_models(json!({
            "baseUrl": "https://vanora.dev/gateway/v1/",
            "models": [
                {
                    "id": "z-ai/glm-5.3-flash",
                    "type": "chat",
                    "api": "openai-completions",
                    "enabled": true,
                    "reasoning": true,
                    "thinkingLevelMap": { "off": null, "medium": null, "high": "high" },
                    "input": ["text", "image"],
                    "maxTokens": 131072
                },
                { "id": "disabled", "type": "chat", "api": "openai-completions", "enabled": false },
                { "id": "image", "type": "image", "api": "openai-completions" },
                { "id": "gemini", "api": "google-generative-ai", "cost": null }
            ],
            "profiles": [{ "id": "profile-without-a-model" }]
        }))
        .unwrap();

        let [gemini, glm] = models.as_slice() else {
            panic!("expected two chat models");
        };
        assert_eq!(gemini.id, "gemini");
        assert_eq!(gemini.api, "google-generative-ai");
        assert_eq!(
            gemini.base_url.as_deref(),
            Some("https://vanora.dev/v1beta")
        );
        assert_eq!(gemini.cost, Default::default());
        assert_eq!(glm.id, "z-ai/glm-5.3-flash");
        assert_eq!(
            glm.base_url.as_deref(),
            Some("https://vanora.dev/gateway/v1")
        );
        assert_eq!(glm.max_output_tokens, 131072);
        assert_eq!(glm.cost, Default::default());
        assert!(glm.capabilities.reasoning);
        let levels = glm.thinking_level_map.as_ref().unwrap();
        assert_eq!(levels["medium"], None);
        assert_eq!(levels["high"].as_deref(), Some("high"));
    }

    #[test]
    fn vanora_config_uses_the_default_endpoint_for_legacy_payloads() {
        let models = parse_models(json!({
            "models": [{ "id": "legacy", "api": "openai-responses" }]
        }))
        .unwrap();
        assert_eq!(models[0].base_url.as_deref(), Some(BASE_URL));
        assert!(
            parse_models(json!({
                "baseUrl": "https://other.example/v1",
                "models": []
            }))
            .is_err()
        );
    }
}
