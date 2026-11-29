//! Models and API key usage from the Vanora API gateway.

use std::{
    collections::VecDeque,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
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
const CACHE_FILE_NAME: &str = "vanora-catalog-cache.json";
const CACHE_VERSION: u32 = 1;

type Catalog = Arc<[ModelRecord]>;

struct CatalogEntry {
    credential: [u8; 32],
    models: Catalog,
}

struct CatalogStore {
    loaded_path: Option<PathBuf>,
    entries: VecDeque<CatalogEntry>,
}

impl CatalogStore {
    const fn new() -> Self {
        Self {
            loaded_path: None,
            entries: VecDeque::new(),
        }
    }

    fn ensure_loaded(&mut self, path: Option<&Path>) {
        let target = path.map(Path::to_path_buf);
        if self.loaded_path == target {
            return;
        }
        self.loaded_path = target.clone();
        self.entries.clear();
        if let Some(path) = target.as_deref()
            && let Some(entries) = read_disk_cache(path)
        {
            self.entries = entries;
        }
    }

    fn current_catalog(&mut self, path: Option<&Path>) -> Option<Vec<ModelRecord>> {
        self.ensure_loaded(path);
        let models = self
            .entries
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

    fn catalog_for_credential(&mut self, path: Option<&Path>, credential: &str) -> Option<Catalog> {
        self.ensure_loaded(path);
        let fingerprint = credential_fingerprint(credential);
        self.entries
            .iter()
            .find(|entry| entry.credential == fingerprint)
            .map(|entry| Arc::clone(&entry.models))
    }

    fn remember(&mut self, path: Option<&Path>, credential: &str, models: Vec<ModelRecord>) {
        self.ensure_loaded(path);
        let fingerprint = credential_fingerprint(credential);
        self.entries.retain(|entry| entry.credential != fingerprint);
        self.entries.push_front(CatalogEntry {
            credential: fingerprint,
            models: models.into(),
        });
        self.entries.truncate(MAX_CATALOGS);
        if let Some(path) = path {
            let _ = write_disk_cache(path, &self.entries);
        }
    }

    fn forget(&mut self, path: Option<&Path>) {
        self.entries.clear();
        self.loaded_path = None;
        if let Some(path) = path {
            let _ = fs::remove_file(path);
        }
    }
}

#[derive(Deserialize, Serialize)]
struct DiskCatalogCache {
    version: u32,
    entries: Vec<DiskCatalogEntry>,
}

#[derive(Deserialize, Serialize)]
struct DiskCatalogEntry {
    credential: String,
    models: Vec<ModelRecord>,
}

static CATALOGS: Mutex<CatalogStore> = Mutex::new(CatalogStore::new());

fn cache_path() -> Option<PathBuf> {
    crate::resolve_agent_dir()
        .ok()
        .map(|directory| directory.join(CACHE_FILE_NAME))
}

/// Key cached Vanora catalogs by OAuth session ID when available so rotating
/// short-lived access tokens continue hitting the same cached catalog, and by
/// a salted SHA-256 digest for API keys so distinct keys stay isolated without
/// writing raw credentials to disk.
fn credential_fingerprint(credential: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    if let Some(session_id) = oauth_session_id(credential) {
        hasher.update(b"oauth-sid:");
        hasher.update(session_id.as_bytes());
    } else {
        hasher.update(b"api-key:");
        hasher.update(credential.as_bytes());
    }
    hasher.finalize().into()
}

fn encode_hex_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_32(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    };
    let mut out = [0_u8; 32];
    let (chunks, _) = bytes.as_chunks::<2>();
    for (slot, chunk) in out.iter_mut().zip(chunks) {
        *slot = (nibble(chunk[0])? << 4) | nibble(chunk[1])?;
    }
    Some(out)
}

fn read_disk_cache(path: &Path) -> Option<VecDeque<CatalogEntry>> {
    let bytes = fs::read(path).ok()?;
    let cache: DiskCatalogCache = serde_json::from_slice(&bytes).ok()?;
    if cache.version != CACHE_VERSION {
        return None;
    }
    let mut entries = VecDeque::new();
    for entry in cache.entries.into_iter().take(MAX_CATALOGS) {
        let Some(credential) = decode_hex_32(&entry.credential) else {
            continue;
        };
        entries.push_back(CatalogEntry {
            credential,
            models: entry.models.into(),
        });
    }
    Some(entries)
}

fn write_disk_cache(path: &Path, entries: &VecDeque<CatalogEntry>) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    fs::create_dir_all(parent)?;
    let payload = DiskCatalogCache {
        version: CACHE_VERSION,
        entries: entries
            .iter()
            .map(|entry| DiskCatalogEntry {
                credential: encode_hex_32(&entry.credential),
                models: entry.models.to_vec(),
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&payload)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

/// The synchronous picker can identify models without resolving a credential.
pub(super) fn current_catalog() -> Option<Vec<ModelRecord>> {
    let path = cache_path();
    CATALOGS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .current_catalog(path.as_deref())
}

/// Resolve metadata and prices only for the credential that fetched them.
pub(crate) fn catalog_for_credential(credential: &str) -> Option<Catalog> {
    let path = cache_path();
    CATALOGS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .catalog_for_credential(path.as_deref(), credential)
}

pub(super) fn remember_catalog(credential: &str, models: Vec<ModelRecord>) {
    let path = cache_path();
    CATALOGS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remember(path.as_deref(), credential, models);
}

pub(super) fn forget_catalogs() {
    let path = cache_path();
    CATALOGS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .forget(path.as_deref());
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
pub(crate) fn oauth_session_id(token: &str) -> Option<String> {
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

    #[test]
    fn vanora_catalog_persists_on_disk_and_survives_oauth_token_rotation() {
        let directory = tempfile::tempdir().unwrap();
        let cache_file = directory.path().join(CACHE_FILE_NAME);
        let models = parse_models(json!({
            "models": [{ "id": "cached-vanora-model", "api": "openai-responses" }]
        }))
        .unwrap();

        let make_jwt = |sid: &str, token_version: &str| {
            let payload = URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&json!({
                    "iss": ISSUER,
                    "azp": CLIENT_ID,
                    "sid": sid,
                    "jti": token_version
                }))
                .unwrap(),
            );
            format!("header.{payload}.sig")
        };
        let oauth_v1 = make_jwt("session-1", "v1");
        let oauth_v2 = make_jwt("session-1", "v2");

        let mut writer = CatalogStore::new();
        writer.remember(Some(&cache_file), &oauth_v1, models.clone());
        assert!(cache_file.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&cache_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let raw = fs::read_to_string(&cache_file).unwrap();
        assert!(
            !raw.contains(&oauth_v1),
            "disk cache must never store raw credentials"
        );

        let mut reader = CatalogStore::new();
        let loaded = reader
            .catalog_for_credential(Some(&cache_file), &oauth_v2)
            .expect("rotated OAuth token with same session ID hits persisted cache");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "cached-vanora-model");
        assert!(
            reader
                .catalog_for_credential(Some(&cache_file), "sk-different-api-key")
                .is_none(),
            "distinct API keys stay isolated"
        );

        reader.forget(Some(&cache_file));
        assert!(!cache_file.exists());
        assert!(
            reader
                .catalog_for_credential(Some(&cache_file), &oauth_v2)
                .is_none()
        );
    }
}
