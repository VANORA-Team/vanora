//! Models and API key usage from the Vanora API gateway.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::future::BoxFuture;
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use crate::runtime::{
    ModelRecord, PlanQuota, PlanQuotaWindow,
    images::{ImageModality, ImageModelCost, ImagesInputModality, ImagesModel, OPENAI_IMAGES_API},
    model_catalog::parse_provider_catalog,
    storage::cache,
};

pub(crate) const ID: &str = "vanora";
pub(super) const BASE_URL: &str = "https://vanora.dev/v1";
const DEFAULT_ISSUER: &str = "https://auth.vanora.dev/realms/vanora";
const DEFAULT_CLIENT_ID: &str = "vanora-agent";
const AUTHORIZATION_PATH: &str = "/protocol/openid-connect/auth";
const DEVICE_AUTHORIZATION_PATH: &str = "/protocol/openid-connect/auth/device";
const TOKEN_PATH: &str = "/protocol/openid-connect/token";
// These timeouts have no models.json field. Keep them fixed rather than
// expanding the provider schema for two Vanora-specific tuning knobs.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
const PLAN_QUOTA_TTL: Duration = Duration::from_secs(60);
const MAX_CATALOGS: usize = 8;
const MAX_PLAN_QUOTAS: usize = 16;

/// The configured Vanora API gateway, falling back to the public gateway.
///
/// A `models.json` provider `baseUrl` is the supported endpoint override; it
/// also applies to catalog, usage, and plan-quota requests that use the gateway
/// root instead of a chat endpoint.
pub(super) fn base_url() -> String {
    configured_base_url()
        .unwrap_or_else(|| BASE_URL.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

fn configured_base_url() -> Option<String> {
    let config = crate::runtime::ModelConfig::load_default_shared().ok()?;
    let kind = config.provider_kind(ID).ok().flatten()?;
    kind.configured_runtime()?.base_url.clone()
}

/// The origin of the configured gateway. Errors when an override is not an
/// absolute HTTP(S) URL so credentials are never sent to an unintended host.
pub(super) fn origin() -> Result<String> {
    let base_url = base_url();
    let url = Url::parse(&base_url)
        .with_context(|| format!("invalid Vanora API base URL {base_url:?}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        bail!("Vanora API base URL must be an absolute HTTP or HTTPS URL");
    }
    Ok(url.origin().ascii_serialization())
}

/// The configured OIDC issuer, normally a Keycloak realm URL.
pub(super) fn issuer() -> String {
    super::endpoint_env("VANORA_AUTH_ISSUER")
        .unwrap_or_else(|| DEFAULT_ISSUER.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

/// The configured OIDC client id.
pub(super) fn client_id() -> String {
    super::endpoint_env("VANORA_AUTH_CLIENT_ID").unwrap_or_else(|| DEFAULT_CLIENT_ID.to_owned())
}

fn issuer_endpoint(variable: &str, path: &str) -> String {
    super::endpoint_env(variable).unwrap_or_else(|| format!("{}{}", issuer(), path))
}

/// The browser authorization endpoint for the Vanora OIDC client.
pub(super) fn authorization_url() -> String {
    issuer_endpoint("VANORA_AUTH_AUTHORIZATION_URL", AUTHORIZATION_PATH)
}

/// The device authorization endpoint for the Vanora OIDC client.
pub(super) fn device_authorization_url() -> String {
    issuer_endpoint(
        "VANORA_AUTH_DEVICE_AUTHORIZATION_URL",
        DEVICE_AUTHORIZATION_PATH,
    )
}

/// The token endpoint for the Vanora OIDC client.
pub(super) fn token_url() -> String {
    issuer_endpoint("VANORA_AUTH_TOKEN_URL", TOKEN_PATH)
}

type Catalog = Arc<[ModelRecord]>;

struct CatalogEntry {
    credential: [u8; 32],
    models: Catalog,
    images: Vec<ImagesModel>,
}

impl CatalogEntry {
    fn new(credential: [u8; 32], records: Vec<ModelRecord>) -> Self {
        // The gateway labels image-only models as chat. Split both fresh and persisted
        // records here so an existing account cache needs no migration or new login.
        let (images, chat): (Vec<_>, Vec<_>) = records
            .into_iter()
            .partition(|model| model.capabilities.output_modalities == ["image"]);
        let images = images
            .into_iter()
            .map(|model| ImagesModel {
                provider: ID.to_owned(),
                id: model.id,
                name: model.name,
                api: OPENAI_IMAGES_API.to_owned(),
                base_url: model.base_url.unwrap_or_else(base_url),
                input: vec![ImagesInputModality::Text],
                output: vec![ImageModality::Image],
                headers: Default::default(),
                cost: ImageModelCost {
                    input: model.cost.input.unwrap_or_default(),
                    output: model.cost.output.unwrap_or_default(),
                    cache_read: model.cost.cache_read.unwrap_or_default(),
                    cache_write: model.cost.cache_write.unwrap_or_default(),
                    ..Default::default()
                },
            })
            .collect();
        Self {
            credential,
            models: chat.into(),
            images,
        }
    }
}

struct CatalogStore {
    loaded_path: Option<PathBuf>,
    connection: Option<rusqlite::Connection>,
    data_version: Option<i64>,
    entries: VecDeque<CatalogEntry>,
}

impl CatalogStore {
    const fn new() -> Self {
        Self {
            loaded_path: None,
            connection: None,
            data_version: None,
            entries: VecDeque::new(),
        }
    }

    fn ensure_loaded(&mut self, path: Option<&Path>) {
        if self.loaded_path.as_deref() != path {
            self.loaded_path = path.map(Path::to_path_buf);
            self.connection = None;
            self.data_version = None;
            self.entries.clear();
        }
        if self.connection.is_none()
            && let Some(path) = path
        {
            self.connection = cache::open_existing(path).ok().flatten();
        }
        let Some(connection) = &self.connection else {
            return;
        };
        let version = connection
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .ok();
        if version.is_some()
            && version != self.data_version
            && let Ok(entries) = read_catalogs(connection)
        {
            self.entries = entries;
            self.data_version = version;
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
        self.catalog_for_account(path, credential_fingerprint(credential))
    }

    fn catalog_for_account(
        &mut self,
        path: Option<&Path>,
        fingerprint: [u8; 32],
    ) -> Option<Catalog> {
        self.ensure_loaded(path);
        self.entries
            .iter()
            .find(|entry| entry.credential == fingerprint)
            .map(|entry| Arc::clone(&entry.models))
    }

    fn images(&mut self, path: Option<&Path>, credential: Option<&str>) -> Vec<ImagesModel> {
        self.ensure_loaded(path);
        let account = credential.map(credential_fingerprint);
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| account.is_none_or(|key| entry.credential == key))
        else {
            return Vec::new();
        };
        let mut images = entry.images.clone();
        if account.is_none() {
            for image in &mut images {
                image.cost = ImageModelCost::default();
            }
        }
        images
    }

    fn remember(&mut self, path: Option<&Path>, credential: &str, models: Vec<ModelRecord>) {
        self.ensure_loaded(path);
        let fingerprint = credential_fingerprint(credential);
        if self.connection.is_none()
            && let Some(path) = path
        {
            self.connection = cache::open(path).ok();
        }
        if let Some(connection) = &mut self.connection {
            if let Err(error) = cache::put_scoped_catalog(
                connection,
                ID,
                &encode_hex_32(&fingerprint),
                &models,
                MAX_CATALOGS,
            ) {
                log::warn!("vanora: cannot save model catalog cache: {error:#}");
            } else {
                self.data_version = None;
            }
        }
        self.entries.retain(|entry| entry.credential != fingerprint);
        self.entries
            .push_front(CatalogEntry::new(fingerprint, models));
        self.entries.truncate(MAX_CATALOGS);
    }

    fn forget(&mut self, path: Option<&Path>) {
        self.ensure_loaded(path);
        self.entries.clear();
        if let Some(connection) = &self.connection
            && let Err(error) =
                connection.execute("DELETE FROM model_catalogs WHERE provider = ?1", [ID])
        {
            log::warn!("vanora: cannot clear model catalog cache: {error:#}");
        }
    }
}

static CATALOGS: Mutex<CatalogStore> = Mutex::new(CatalogStore::new());

fn cache_path() -> Option<PathBuf> {
    crate::runtime::resolve_agent_dir()
        .ok()
        .map(|directory| cache::path(&directory))
}

/// Key cached Vanora catalogs by OAuth session ID when available so rotating
/// short-lived access tokens continue hitting the same cached catalog, and by
/// a salted SHA-256 digest for API keys so distinct keys stay isolated without
/// writing raw credentials to disk.
pub(super) fn credential_fingerprint(credential: &str) -> [u8; 32] {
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

fn read_catalogs(connection: &rusqlite::Connection) -> Result<VecDeque<CatalogEntry>> {
    let mut statement = connection.prepare(
        "SELECT credential_scope, payload FROM model_catalogs WHERE provider = ?1
         ORDER BY recency DESC LIMIT ?2",
    )?;
    let mut rows = statement.query(rusqlite::params![ID, MAX_CATALOGS])?;
    let mut entries = VecDeque::new();
    while let Some(row) = rows.next()? {
        let Some(credential) = row.get_ref(0)?.as_str().ok().and_then(decode_hex_32) else {
            continue;
        };
        let Ok(payload) = row.get_ref(1)?.as_str() else {
            continue;
        };
        let Ok(models) = serde_json::from_str::<Vec<ModelRecord>>(payload) else {
            log::warn!("vanora: ignoring a malformed account model catalog");
            continue;
        };
        // Drop cached rows written before the Vanora provider switched
        // exclusively to the unified `vanora-message` wire protocol.
        if models.iter().any(|model| {
            model.capabilities.output_modalities != ["image"] && model.api != "vanora-message"
        }) {
            log::debug!("vanora: discarding stale non-vanora-message catalog cache entry");
            continue;
        }
        entries.push_back(CatalogEntry::new(credential, models));
    }
    Ok(entries)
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

pub(crate) fn image_models(credential: Option<&str>) -> Vec<ImagesModel> {
    CATALOGS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .images(cache_path().as_deref(), credential)
}

pub(crate) fn account_model(account: [u8; 32], model: &str) -> Option<ModelRecord> {
    let path = cache_path();
    let models = CATALOGS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .catalog_for_account(path.as_deref(), account)?;
    models.iter().find(|m| m.id == model).cloned()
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
    plan_quotas().clear();
}

/// Credential handle used to query Vanora's subscription plan quota.
#[derive(Clone)]
pub(super) enum PlanAuth {
    OAuth {
        session_id: String,
        fallback_token: String,
        fingerprint: [u8; 32],
        gateway: String,
    },
    ApiKey {
        key: String,
        fingerprint: [u8; 32],
        gateway: String,
    },
}

#[derive(Default)]
struct PlanQuotaEntry {
    fetched_at: Option<Instant>,
    fetching: bool,
    quota: Option<PlanQuota>,
}

static PLAN_QUOTAS: OnceLock<Mutex<HashMap<[u8; 32], PlanQuotaEntry>>> = OnceLock::new();

fn plan_quotas() -> std::sync::MutexGuard<'static, HashMap<[u8; 32], PlanQuotaEntry>> {
    PLAN_QUOTAS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

impl PlanAuth {
    fn fingerprint(&self) -> [u8; 32] {
        match self {
            Self::OAuth { fingerprint, .. } | Self::ApiKey { fingerprint, .. } => *fingerprint,
        }
    }

    fn is_api_key(&self) -> bool {
        matches!(self, Self::ApiKey { .. })
    }

    fn gateway(&self) -> &str {
        match self {
            Self::OAuth { gateway, .. } | Self::ApiKey { gateway, .. } => gateway,
        }
    }

    async fn resolve_credential(&self) -> String {
        match self {
            Self::OAuth {
                session_id,
                fallback_token,
                ..
            } => super::credentials::live_vanora_token(session_id)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| fallback_token.clone()),
            Self::ApiKey { key, .. } => key.clone(),
        }
    }
}

/// Build a plan-quota handle when `api_key` targets the configured Vanora gateway.
pub(super) fn plan_auth(api_key: &str, base_url: Option<&str>) -> Option<PlanAuth> {
    if api_key.is_empty() {
        return None;
    }
    let gateway = origin().ok()?;
    let default_gateway = base_url
        .map(str::trim)
        .filter(|base| !base.is_empty())
        .is_none_or(|base| {
            Url::parse(base).is_ok_and(|parsed| parsed.origin().ascii_serialization() == gateway)
        });
    if !default_gateway {
        return None;
    }
    let fingerprint = credential_fingerprint(api_key);
    if let Some(session_id) = oauth_session_id(api_key) {
        Some(PlanAuth::OAuth {
            session_id,
            fallback_token: api_key.to_owned(),
            fingerprint,
            gateway,
        })
    } else {
        Some(PlanAuth::ApiKey {
            key: api_key.to_owned(),
            fingerprint,
            gateway,
        })
    }
}

/// The account's plan quota as last fetched, when one has been.
pub(super) fn plan_quota(auth: &PlanAuth) -> Option<PlanQuota> {
    plan_quotas().get(&auth.fingerprint())?.quota.clone()
}

/// A future that reads the account's plan quota now, reusing a fresh cached value when available.
pub(super) fn plan_quota_fetch(auth: &PlanAuth) -> BoxFuture<'static, Option<PlanQuota>> {
    let auth = auth.clone();
    let key = auth.fingerprint();
    Box::pin(async move {
        {
            let quotas = plan_quotas();
            if let Some(entry) = quotas.get(&key)
                && entry
                    .fetched_at
                    .is_some_and(|fetched| fetched.elapsed() < PLAN_QUOTA_TTL)
            {
                return entry.quota.clone();
            }
        }
        let fetched = fetch_plan_quota(&auth).await;
        let mut quotas = plan_quotas();
        evict_stale_plan_quotas(&mut quotas, key);
        let entry = quotas.entry(key).or_default();
        entry.fetched_at = Some(Instant::now());
        if let Ok(quota) = fetched {
            entry.quota = quota;
        }
        entry.quota.clone()
    })
}

/// Fetch the account's plan quota in the background when the cached entry has gone stale.
pub(super) fn refresh_plan_quota(auth: &PlanAuth) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let auth = auth.clone();
    let key = auth.fingerprint();
    {
        let mut quotas = plan_quotas();
        evict_stale_plan_quotas(&mut quotas, key);
        let entry = quotas.entry(key).or_default();
        if entry.fetching
            || entry
                .fetched_at
                .is_some_and(|fetched| fetched.elapsed() < PLAN_QUOTA_TTL)
        {
            return;
        }
        entry.fetching = true;
    }
    runtime.spawn(async move {
        let fetched = fetch_plan_quota(&auth).await;
        let mut quotas = plan_quotas();
        let entry = quotas.entry(key).or_default();
        entry.fetching = false;
        entry.fetched_at = Some(Instant::now());
        if let Ok(quota) = fetched {
            entry.quota = quota;
        }
    });
}

fn evict_stale_plan_quotas(quotas: &mut HashMap<[u8; 32], PlanQuotaEntry>, keep: [u8; 32]) {
    if quotas.len() < MAX_PLAN_QUOTAS || quotas.contains_key(&keep) {
        return;
    }
    if let Some(oldest) = quotas
        .iter()
        .filter(|(key, entry)| **key != keep && !entry.fetching)
        .min_by_key(|(_, entry)| entry.fetched_at)
        .map(|(key, _)| *key)
    {
        quotas.remove(&oldest);
    }
}

async fn fetch_plan_quota(auth: &PlanAuth) -> Result<Option<PlanQuota>> {
    let credential = auth.resolve_credential().await;
    if credential.is_empty() {
        return Ok(None);
    }
    let response = super::http_client::shared_provider_client()?
        .get(format!("{}/api/subscription/self", auth.gateway()))
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(&credential)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .context("request Vanora API /api/subscription/self")?;
    let status = response.status();
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Ok(None);
    }
    if !status.is_success() {
        bail!("Vanora API /api/subscription/self returned {status}");
    }
    let payload: Value = response
        .json()
        .await
        .context("decode Vanora API /api/subscription/self response")?;
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        });
    Ok(parse_plan_quota(&payload, auth.is_api_key(), now_secs))
}

#[derive(Deserialize)]
struct SubscriptionSelfData {
    #[serde(default)]
    billing_preference: Option<String>,
    #[serde(default)]
    subscriptions: Vec<SubscriptionItem>,
}

#[derive(Deserialize)]
struct SubscriptionItem {
    #[serde(default)]
    plan_title: Option<String>,
    #[serde(default)]
    vanora_client_only: Option<bool>,
    #[serde(default)]
    usable_in_current_client: Option<bool>,
    #[serde(default)]
    quota_reset_period: Option<String>,
    #[serde(default)]
    quota_reset_custom_seconds: Option<u64>,
    subscription: SubscriptionRecord,
}

#[derive(Deserialize)]
struct SubscriptionRecord {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    start_time: Option<i64>,
    #[serde(default)]
    end_time: Option<i64>,
    #[serde(default)]
    last_reset_time: Option<i64>,
    #[serde(default)]
    next_reset_time: Option<i64>,
    #[serde(default)]
    unlimited_quota: Option<bool>,
    #[serde(default)]
    amount_used_display: Option<f64>,
    #[serde(default)]
    amount_total_display: Option<f64>,
    #[serde(default)]
    amount_remaining_display: Option<f64>,
    #[serde(default)]
    remaining_display: Option<f64>,
    #[serde(default)]
    amount_used: Option<f64>,
    #[serde(default)]
    amount_total: Option<f64>,
    #[serde(default)]
    vanora_client_only: Option<bool>,
    #[serde(default)]
    quota_reset_period: Option<String>,
    #[serde(default)]
    quota_reset_custom_seconds: Option<u64>,
}

fn parse_plan_quota(payload: &Value, is_api_key: bool, now_secs: i64) -> Option<PlanQuota> {
    let data = payload.get("data").unwrap_or(payload);
    let self_data: SubscriptionSelfData = serde_json::from_value(data.clone()).ok()?;
    if self_data
        .billing_preference
        .as_deref()
        .map(str::trim)
        .is_some_and(|pref| pref.eq_ignore_ascii_case("wallet_only"))
    {
        return None;
    }

    for item in self_data.subscriptions {
        let sub = item.subscription;
        if !sub
            .status
            .as_deref()
            .map(str::trim)
            .is_some_and(|status| status.eq_ignore_ascii_case("active"))
        {
            continue;
        }
        if let Some(end_time) = sub.end_time.filter(|ts| *ts > 0)
            && now_secs > 0
            && end_time <= now_secs
        {
            continue;
        }
        if item.usable_in_current_client == Some(false) {
            continue;
        }
        let client_only = item
            .vanora_client_only
            .or(sub.vanora_client_only)
            .unwrap_or(false);
        if is_api_key && client_only {
            continue;
        }
        if sub.unlimited_quota == Some(true) {
            continue;
        }
        let Some(used_percent) = subscription_used_percent(&sub) else {
            continue;
        };
        let reset_period = sub
            .quota_reset_period
            .as_deref()
            .or(item.quota_reset_period.as_deref())
            .map(str::trim);
        let custom_seconds = sub
            .quota_reset_custom_seconds
            .or(item.quota_reset_custom_seconds);
        let window_minutes = match reset_period {
            Some(period) if period.eq_ignore_ascii_case("daily") => Some(1_440),
            Some(period) if period.eq_ignore_ascii_case("weekly") => Some(10_080),
            Some(period) if period.eq_ignore_ascii_case("monthly") => Some(43_200),
            Some(period) if period.eq_ignore_ascii_case("custom") => custom_seconds
                .filter(|seconds| *seconds > 0)
                .or_else(|| {
                    let next = sub.next_reset_time.filter(|ts| *ts > 0)?;
                    let anchor = sub
                        .last_reset_time
                        .filter(|ts| *ts > 0)
                        .or_else(|| sub.start_time.filter(|ts| *ts > 0))?;
                    u64::try_from(next.checked_sub(anchor)?).ok()
                })
                .filter(|seconds| *seconds > 0)
                .map(|seconds| seconds.div_ceil(60)),
            _ => None,
        };
        let resets_at = sub
            .next_reset_time
            .filter(|ts| *ts > 0)
            .or_else(|| sub.end_time.filter(|ts| *ts > 0));
        let plan = item
            .plan_title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned);
        return Some(PlanQuota {
            plan,
            windows: vec![PlanQuotaWindow {
                used_percent,
                window_minutes,
                resets_at,
            }],
        });
    }
    None
}

fn subscription_used_percent(sub: &SubscriptionRecord) -> Option<f64> {
    if let Some(total) = sub
        .amount_total_display
        .filter(|value| value.is_finite() && *value > 0.0)
    {
        if let Some(used) = sub.amount_used_display.filter(|value| value.is_finite()) {
            return Some((used / total * 100.0).clamp(0.0, 100.0));
        }
        if let Some(remaining) = sub
            .amount_remaining_display
            .or(sub.remaining_display)
            .filter(|value| value.is_finite())
        {
            return Some(((total - remaining) / total * 100.0).clamp(0.0, 100.0));
        }
        return None;
    }
    let total = sub
        .amount_total
        .filter(|value| value.is_finite() && *value > 0.0)?;
    let used = sub
        .amount_used
        .filter(|value| value.is_finite())
        .unwrap_or(0.0);
    Some((used / total * 100.0).clamp(0.0, 100.0))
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

fn oauth_claims(token: &str) -> Option<Value> {
    let claims = token.split('.').nth(1)?;
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).ok()?).ok()?;
    if claims.get("iss")?.as_str()? != issuer() || claims.get("azp")?.as_str()? != client_id() {
        return None;
    }
    Some(claims)
}

/// Identify access tokens from the same Vanora login after a token rotation.
pub(crate) fn oauth_session_id(token: &str) -> Option<String> {
    oauth_claims(token)?
        .get("sid")?
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// The subject binds a local cache to an account across separate sign-ins.
pub(super) fn oauth_subject(token: &str) -> Option<String> {
    oauth_claims(token)?
        .get("sub")?
        .as_str()
        .filter(|subject| !subject.trim().is_empty())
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

static DEFAULT_MODEL: OnceLock<Mutex<Option<String>>> = OnceLock::new();

#[allow(dead_code)]
pub(crate) fn default_model() -> Option<String> {
    DEFAULT_MODEL
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn parse_models(payload: Value) -> Result<Vec<ModelRecord>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GatewayConfig {
        base_url: Option<String>,
        default_model: Option<String>,
        models: Vec<Value>,
    }

    let config: GatewayConfig =
        serde_json::from_value(payload).context("decode Vanora API model config")?;
    if let Some(default_id) = config
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        *DEFAULT_MODEL
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(default_id.to_owned());
    }
    let base_url = config.base_url.unwrap_or_else(base_url);
    let endpoint = Url::parse(&base_url).context("invalid Vanora API config baseUrl")?;
    let origin = Url::parse(&origin()?).expect("a validated Vanora gateway origin is a URL");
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
    let chat_entries = config
        .models
        .into_iter()
        .filter_map(|mut model| {
            let entry = model.as_object_mut()?;
            if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
                return None;
            }
            let model_type = entry.get("type").and_then(Value::as_str).unwrap_or("chat");
            if model_type != "chat" {
                return None;
            }
            // The Vanora provider speaks only the unified Vanora Message wire
            // protocol; `/v1/config` supplies pure semantic model capabilities.
            entry.insert("api".to_owned(), Value::String("vanora-message".to_owned()));
            entry.insert("baseUrl".to_owned(), Value::String(base_url.to_owned()));
            entry.remove("headers");
            entry.remove("compat");
            entry.remove("providers");
            entry.remove("supported_endpoint_types");
            if entry.get("cost").is_some_and(Value::is_null) {
                entry.remove("cost");
            }
            Some(model)
        })
        .collect::<Vec<_>>();
    parse_provider_catalog(ID, Value::Array(chat_entries))
}

pub(super) async fn api_key_summary(credential: &str) -> Result<String> {
    let (token_result, user_result) = tokio::join!(
        get_json("/api/usage/token/", credential),
        get_json("/api/user/self", credential),
    );
    let payload = token_result?;
    let usage: KeyUsage = serde_json::from_value(
        payload
            .get("data")
            .cloned()
            .context("Vanora API usage has no data")?,
    )
    .context("decode Vanora API key usage")?;
    let wallet = user_result
        .ok()
        .and_then(|payload| payload.get("data").cloned())
        .and_then(|data| serde_json::from_value::<UserBalanceSummary>(data).ok())
        .and_then(UserBalanceSummary::wallet_balance);
    Ok(usage.summary(wallet))
}

async fn get_json(path: &str, credential: &str) -> Result<Value> {
    if credential.is_empty() {
        bail!("Vanora API requires a credential");
    }
    let origin = origin()?;
    let response = super::http_client::shared_provider_client()?
        .get(format!("{origin}{path}"))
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
    currency: Option<String>,
    remaining_amount: Option<f64>,
    remaining: Option<Remaining>,
    expires_at: Option<u64>,
}

#[derive(Deserialize)]
struct Remaining {
    currency: String,
    key: Option<f64>,
    wallet: Option<f64>,
}

#[derive(Deserialize)]
struct UserBalanceSummary {
    display_currency: Option<String>,
    balance_amount: Option<f64>,
}

impl UserBalanceSummary {
    fn wallet_balance(self) -> Option<(String, f64)> {
        let currency = self
            .display_currency
            .filter(|currency| !currency.trim().is_empty())?;
        let amount = self.balance_amount.filter(|amount| amount.is_finite())?;
        Some((currency, amount))
    }
}

impl KeyUsage {
    fn summary(self, wallet: Option<(String, f64)>) -> String {
        let mut parts = Vec::new();
        if let Some(name) = self.name.filter(|name| !name.trim().is_empty()) {
            parts.push(format!("Key: {name}"));
        }
        let mut has_wallet = false;
        if let (Some(currency), Some(key)) = (
            self.currency
                .as_deref()
                .map(str::trim)
                .filter(|currency| !currency.is_empty()),
            self.remaining_amount.filter(|amount| amount.is_finite()),
        ) {
            parts.push(format!("Key balance: {currency} {key}"));
        } else if let Some(remaining) = self.remaining {
            if let Some(key) = remaining.key {
                parts.push(format!("Key balance: {} {key}", remaining.currency));
            }
            if let Some(wallet_amount) = remaining.wallet {
                parts.push(format!("Wallet: {} {wallet_amount}", remaining.currency));
                has_wallet = true;
            }
        }
        if !has_wallet && let Some((currency, wallet_amount)) = wallet {
            parts.push(format!("Wallet: {currency} {wallet_amount}"));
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

    // The account catalog is process-wide. Isolate this refresh from other
    // sessions and from the user's cache, even when tests run in parallel.
    #[tokio::test]
    async fn goal_setup_disconnect_during_model_refresh_persists_blocked() -> Result<()> {
        use crate::runtime::{
            AgentEvent, AgentSession, CancellationToken, SessionStore,
            session_tree::branch_navigation_tests::run_config,
        };

        let directory = tempfile::tempdir()?;
        if std::env::var_os("VANORA_TEST_GOAL_REFRESH").is_none() {
            let result = std::process::Command::new(std::env::current_exe()?)
                .arg("goal_setup_disconnect_during_model_refresh_persists_blocked")
                .env("VANORA_TEST_GOAL_REFRESH", "1")
                .env("VANORA_AGENT_DIR", directory.path())
                .output()?;
            assert!(result.status.success(), "{result:?}");
            return Ok(());
        }

        let mut config = run_config(directory.path());
        config.provider = ID.parse()?;
        config.api = None;
        config.model = "refresh-goal".into();
        config.base_url = Some("http://127.0.0.1:9/v1".into());
        let key = config.api_key.clone();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let mut session = AgentSession::create(config, store.clone())?;
        session.apply_goal_action(&json!({"action":"set", "objective":"Verify release"}))?;
        remember_catalog(
            &key,
            parse_models(json!({"models":[{"id":"refresh-goal", "type":"chat"}]}))?,
        );
        let error = session
            .continue_goal(&CancellationToken::new(), &mut |event| {
                if matches!(event, AgentEvent::SessionModelChanged { .. }) {
                    bail!("client disconnected during refresh");
                }
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("client disconnected"));
        let saved = store.load(session.session_id().unwrap())?;
        assert_eq!(
            saved.entries.last().unwrap().data["goal"]["status"],
            "blocked"
        );
        Ok(())
    }

    #[test]
    fn vanora_config_loads_enabled_chat_models_and_semantic_metadata() {
        let models = parse_models(json!({
            "baseUrl": "https://vanora.dev/gateway/v1/",
            "currency": "USD",
            "defaultModel": "gpt-new",
            "models": [
                {
                    "id": "z-ai/glm-5.3-flash",
                    "type": "chat",
                    "enabled": true,
                    "reasoning": true,
                    "thinkingLevelMap": { "off": null, "medium": null, "high": "high" },
                    "input": ["text", "image"],
                    "maxTokens": 131072
                },
                {
                    "id": "gpt-new",
                    "name": "GPT New",
                    "type": "chat",
                    "enabled": true,
                    "supportsFast": true,
                    "contextWindow": 272000,
                    "maxTokens": 128000,
                    "input": ["text", "image"],
                    "output": ["text"],
                    "compat": {"supportsNativeToolSearch": true},
                    "headers": {"X-Ignored": "1"},
                    "reasoning": true,
                    "thinkingLevelMap": { "high": "high", "max": null, "persistent": "persistent" },
                    "cost": { "input": 2.5, "output": 15.0, "cacheRead": 0.25, "cacheWrite": 0.0 }
                },
                {
                    "id": "gpt-standard",
                    "type": "chat",
                    "reasoning": true,
                    "thinkingLevelMap": { "persistent": null },
                    "cost": null
                },
                { "id": "disabled", "type": "chat", "enabled": false },
                { "id": "image", "type": "image" },
                { "id": "embed-v1", "type": "embedding", "enabled": true }
            ]
        }))
        .unwrap();

        assert_eq!(default_model().as_deref(), Some("gpt-new"));
        let [fast, standard, glm] = models.as_slice() else {
            panic!("expected three enabled chat models");
        };
        assert_eq!(fast.id, "gpt-new");
        assert_eq!(fast.api, "vanora-message");
        assert_eq!(
            fast.base_url.as_deref(),
            Some("https://vanora.dev/gateway/v1")
        );
        assert!(fast.supports_fast());
        assert!(fast.supports_persistent());
        assert!(fast.compat.is_none());
        assert!(fast.headers.is_empty());
        assert_eq!(
            fast.thinking_level_map.as_ref().unwrap()["persistent"].as_deref(),
            Some("persistent")
        );
        assert_eq!(fast.thinking_level_map.as_ref().unwrap()["max"], None);
        assert_eq!(fast.cost.input, Some(2.5));

        assert_eq!(standard.id, "gpt-standard");
        assert_eq!(standard.api, "vanora-message");
        assert!(!standard.supports_fast());
        assert!(!standard.supports_persistent());
        assert_eq!(
            standard.thinking_level_map.as_ref().unwrap()["persistent"],
            None
        );
        assert_eq!(standard.cost, Default::default());

        assert_eq!(glm.id, "z-ai/glm-5.3-flash");
        assert_eq!(glm.api, "vanora-message");
        assert_eq!(
            glm.base_url.as_deref(),
            Some("https://vanora.dev/gateway/v1")
        );
        assert_eq!(glm.max_output_tokens, 131072);
        assert!(!glm.supports_fast());
        assert!(!glm.supports_persistent());
        assert_eq!(glm.cost, Default::default());
        assert!(glm.capabilities.reasoning);
        let levels = glm.thinking_level_map.as_ref().unwrap();
        assert_eq!(levels["medium"], None);
        assert_eq!(levels["high"].as_deref(), Some("high"));
    }

    #[test]
    fn vanora_config_uses_the_default_endpoint_when_base_url_is_omitted() {
        let models = parse_models(json!({
            "models": [{ "id": "semantic-default", "type": "chat" }]
        }))
        .expect("payload without a base URL uses the default gateway endpoint");
        assert_eq!(models[0].api, "vanora-message");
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
        let cache_file = cache::path(directory.path());
        let models = parse_models(json!({
            "models": [
                { "id": "cached-vanora-model", "type": "chat" },
                { "id": "art", "type": "chat", "output": ["image"] }
            ]
        }))
        .unwrap();

        let make_jwt = |sid: &str, token_version: &str| {
            let payload = URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&json!({
                    "iss": issuer(),
                    "azp": client_id(),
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
            let mode = std::fs::metadata(&cache_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let connection = cache::open(&cache_file).unwrap();
        let raw: String = connection
            .query_row(
                "SELECT credential_scope || payload FROM model_catalogs WHERE provider = ?1",
                [ID],
                |row| row.get(0),
            )
            .unwrap();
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
        assert_eq!(loaded[0].api, "vanora-message");
        let images = reader.images(Some(&cache_file), Some(&oauth_v2));
        assert_eq!(images[0].id, "art");
        assert!(
            reader
                .images(Some(&cache_file), Some("another-account"))
                .is_empty()
        );
        assert!(
            reader
                .catalog_for_credential(Some(&cache_file), "sk-different-api-key")
                .is_none(),
            "distinct API keys stay isolated"
        );

        assert!(plan_auth("", Some(BASE_URL)).is_none());
        assert!(plan_auth("sk-vanora-key", Some("https://proxy.example/v1")).is_none());

        reader.forget(Some(&cache_file));
        assert!(
            reader
                .catalog_for_credential(Some(&cache_file), &oauth_v2)
                .is_none()
        );
    }

    #[test]
    fn vanora_catalog_observes_updates_and_discards_stale_non_vanora_message_cache() {
        let directory = tempfile::tempdir().unwrap();
        let path = cache::path(directory.path());
        let credential = "fixture-key";
        let models = |max_tokens: u64| {
            parse_models(json!({
                "models": [{ "id": "current-model", "type": "chat", "maxTokens": max_tokens }]
            }))
            .unwrap()
        };
        let mut reader = CatalogStore::new();
        let mut writer = CatalogStore::new();
        writer.remember(Some(&path), credential, models(16_384));
        let cached_max_tokens = |reader: &mut CatalogStore| {
            reader
                .catalog_for_credential(Some(&path), credential)
                .unwrap()[0]
                .max_output_tokens
        };
        assert_eq!(cached_max_tokens(&mut reader), 16_384);

        let other_key = "other-key";
        let mut other_writer = CatalogStore::new();
        other_writer.remember(Some(&path), other_key, models(32_768));
        writer.remember(Some(&path), credential, models(65_536));
        assert_eq!(cached_max_tokens(&mut reader), 65_536);
        assert_eq!(
            reader
                .catalog_for_credential(Some(&path), other_key)
                .unwrap()[0]
                .max_output_tokens,
            32_768
        );

        // Stale pre-migration cache entries pointing at legacy dialects are dropped.
        let mut stale = models(32_768);
        stale[0].api = "openai-responses".to_owned();
        cache::open(&path)
            .unwrap()
            .execute(
                "UPDATE model_catalogs SET payload = ?1 WHERE credential_scope = ?2",
                rusqlite::params![
                    serde_json::to_string(&stale).unwrap(),
                    encode_hex_32(&credential_fingerprint(other_key)),
                ],
            )
            .unwrap();
        writer.remember(Some(&path), credential, models(128_000));
        assert_eq!(cached_max_tokens(&mut reader), 128_000);
        assert!(
            reader
                .catalog_for_credential(Some(&path), other_key)
                .is_none()
        );
    }

    #[test]
    fn parse_plan_quota_reads_display_and_legacy_subscription_fields() {
        let now = 1_764_000_000;
        let payload = json!({
            "data": {
                "billing_preference": "wallet_first",
                "subscriptions": [
                    {
                        "plan_title": "Plus",
                        "vanora_client_only": false,
                        "quota_reset_period": "weekly",
                        "subscription": {
                            "status": "active",
                            "end_time": now + 86_400 * 30,
                            "next_reset_time": now + 86_400 * 5,
                            "unlimited_quota": false,
                            "amount_used_display": 5.0,
                            "amount_total_display": 20.0
                        }
                    }
                ]
            }
        });

        let quota = parse_plan_quota(&payload, true, now).expect("plan quota for API key");
        assert_eq!(quota.plan.as_deref(), Some("Plus"));
        assert_eq!(quota.windows.len(), 1);
        assert!((quota.windows[0].used_percent - 25.0).abs() < 1e-9);
        assert!((quota.windows[0].remaining_percent() - 75.0).abs() < 1e-9);
        assert_eq!(quota.windows[0].resets_at, Some(now + 86_400 * 5));

        let remaining_only = json!({
            "data": {
                "billing_preference": "subscription_first",
                "subscriptions": [
                    {
                        "plan_title": "Pro",
                        "usable_in_current_client": true,
                        "subscription": {
                            "status": "active",
                            "start_time": now,
                            "end_time": now + 86_400,
                            "next_reset_time": now + 18_000,
                            "amount_total_display": 50.0,
                            "amount_remaining_display": 10.0,
                            "quota_reset_period": "custom"
                        }
                    }
                ]
            }
        });
        let quota =
            parse_plan_quota(&remaining_only, false, now).expect("amount_remaining_display");
        assert_eq!(quota.plan.as_deref(), Some("Pro"));
        assert!((quota.windows[0].used_percent - 80.0).abs() < 1e-9);
        assert_eq!(quota.windows[0].resets_at, Some(now + 18_000));

        let unusable = json!({
            "data": {
                "subscriptions": [
                    {
                        "plan_title": "Client Only",
                        "usable_in_current_client": false,
                        "quota_reset_period": "never",
                        "subscription": {
                            "status": "active",
                            "end_time": now + 3_600,
                            "amount_used_display": 1.0,
                            "amount_total_display": 20.0
                        }
                    }
                ]
            }
        });
        assert!(parse_plan_quota(&unusable, false, now).is_none());

        let legacy = json!({
            "data": {
                "subscriptions": [
                    {
                        "plan_title": "Legacy",
                        "subscription": {
                            "status": "active",
                            "end_time": now + 7_200,
                            "amount_used": 12_000_000,
                            "amount_total": 10_000_000
                        }
                    }
                ]
            }
        });
        let quota = parse_plan_quota(&legacy, true, now).expect("legacy amount fallback");
        assert!((quota.windows[0].used_percent - 100.0).abs() < 1e-9);
        assert_eq!(quota.windows[0].resets_at, Some(now + 7_200));
    }

    #[test]
    fn parse_plan_quota_respects_wallet_only_client_only_expiry_and_unlimited() {
        let now = 1_764_000_000;
        let wallet_only = json!({
            "data": {
                "billing_preference": "wallet_only",
                "subscriptions": [
                    {
                        "plan_title": "Plus",
                        "subscription": {
                            "status": "active",
                            "end_time": now + 3_600,
                            "amount_used_display": 1.0,
                            "amount_total_display": 10.0
                        }
                    }
                ]
            }
        });
        assert!(parse_plan_quota(&wallet_only, false, now).is_none());

        let client_only = json!({
            "data": {
                "subscriptions": [
                    {
                        "plan_title": "Desktop Plus",
                        "vanora_client_only": true,
                        "subscription": {
                            "status": "active",
                            "end_time": now + 3_600,
                            "amount_used_display": 2.0,
                            "amount_total_display": 10.0
                        }
                    }
                ]
            }
        });
        assert!(parse_plan_quota(&client_only, true, now).is_none());
        assert_eq!(
            parse_plan_quota(&client_only, false, now)
                .and_then(|quota| quota.plan)
                .as_deref(),
            Some("Desktop Plus")
        );

        let skipped = json!({
            "data": {
                "subscriptions": [
                    {
                        "plan_title": "Expired",
                        "subscription": {
                            "status": "active",
                            "end_time": now - 1,
                            "amount_used_display": 2.0,
                            "amount_total_display": 10.0
                        }
                    },
                    {
                        "plan_title": "Unlimited",
                        "subscription": {
                            "status": "active",
                            "end_time": now + 3_600,
                            "unlimited_quota": true
                        }
                    },
                    {
                        "plan_title": "Cancelled",
                        "subscription": {
                            "status": "cancelled",
                            "end_time": now + 3_600,
                            "amount_used_display": 2.0,
                            "amount_total_display": 10.0
                        }
                    }
                ]
            }
        });
        assert!(parse_plan_quota(&skipped, false, now).is_none());
    }

    #[test]
    fn key_usage_summary_supports_current_and_legacy_payloads() {
        let current: KeyUsage = serde_json::from_value(json!({
            "name": "Example App",
            "currency": "USD",
            "remaining_amount": 8.72,
            "expires_at": 0
        }))
        .unwrap();
        assert_eq!(current.remaining_amount, Some(8.72));

        let unlimited: KeyUsage = serde_json::from_value(json!({
            "name": "Shared Key",
            "currency": "USD",
            "remaining_amount": null,
            "expires_at": 0
        }))
        .unwrap();
        assert_eq!(unlimited.remaining_amount, None);

        let legacy: KeyUsage = serde_json::from_value(json!({
            "name": "Legacy",
            "remaining": { "currency": "USD", "key": 5.0, "wallet": 20.0 },
            "expires_at": 0
        }))
        .unwrap();
        let remaining = legacy.remaining.expect("legacy remaining amounts");
        assert_eq!(remaining.currency, "USD");
        assert_eq!(remaining.key, Some(5.0));
        assert_eq!(remaining.wallet, Some(20.0));
    }
}
