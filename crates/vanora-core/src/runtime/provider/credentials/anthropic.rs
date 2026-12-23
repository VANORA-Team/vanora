//! Refresh Pi's Anthropic Claude subscription credential and exchange
//! Anthropic workload-identity federation assertions.

use std::{
    collections::HashMap,
    io::Read,
    sync::{Arc, Mutex as StdMutex, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url, header::HeaderMap};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    runtime::Handle,
    sync::{Mutex, watch},
};

use crate::runtime::{
    CancellationToken, ProviderHttpMethod, ProviderHttpRequest, ProviderTransport,
};

use super::RefreshedToken;
use super::endpoints::{anthropic_client_id, anthropic_token_url};

const EXPIRY_SKEW_MS: u128 = 5 * 60 * 1000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const FEDERATION_TOKEN_ENDPOINT: &str = "/oauth/token";
const FEDERATION_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const OAUTH_API_BETA: &str = "oauth-2025-04-20";
const FEDERATION_BETA: &str = "oidc-federation-2026-04-01";
const FEDERATION_MANDATORY_REFRESH_MS: u128 = 30 * 1000;
const FEDERATION_ADVISORY_REFRESH_MS: u128 = 120 * 1000;
const FEDERATION_ADVISORY_BACKOFF_MS: u128 = 5 * 1000;
const MAX_IDENTITY_TOKEN_BYTES: usize = 16 * 1024;
const MAX_TOKEN_RESPONSE_BYTES: usize = 1 << 20;
const MAX_FEDERATION_ERROR_CHARS: usize = 2000;

static FEDERATION_ERROR_TOKEN_PATTERN: OnceLock<regex::Regex> = OnceLock::new();

#[derive(Clone)]
struct CachedFederationToken {
    access_token: String,
    expires_at_ms: u128,
}

type FederationRefreshOutcome = std::result::Result<CachedFederationToken, String>;

struct PendingFederationRefresh {
    generation: u64,
    receiver: watch::Receiver<Option<FederationRefreshOutcome>>,
}

#[derive(Default)]
struct FederationCacheState {
    token: Option<CachedFederationToken>,
    pending: Option<PendingFederationRefresh>,
    generation: u64,
    last_advisory_error_ms: u128,
    force_refresh: bool,
}

struct FederationCacheSlotInner {
    state: Mutex<FederationCacheState>,
    // Retain custom transport identity so its allocation address cannot be
    // reused while the corresponding cache key remains live.
    _transport_identity: Option<Arc<dyn ProviderTransport>>,
}

type FederationCacheSlot = Arc<FederationCacheSlotInner>;

impl FederationCacheSlotInner {
    fn new(transport_identity: Option<Arc<dyn ProviderTransport>>) -> Self {
        Self {
            state: Mutex::new(FederationCacheState::default()),
            _transport_identity: transport_identity,
        }
    }
}

#[derive(Clone)]
struct FederationRefreshRequest {
    client: Client,
    base_url: String,
    federation_rule_id: String,
    organization_id: String,
    service_account_id: Option<String>,
    workspace_id: Option<String>,
    identity_token_file: String,
    user_agent: String,
    transport: Option<Arc<dyn ProviderTransport>>,
    timeout: Duration,
}

impl FederationRefreshRequest {
    async fn exchange(&self, signal: Option<&CancellationToken>) -> Result<(String, u128)> {
        exchange_federation_token(
            &self.client,
            &self.base_url,
            &self.federation_rule_id,
            &self.organization_id,
            self.service_account_id.as_deref(),
            self.workspace_id.as_deref(),
            &self.identity_token_file,
            &self.user_agent,
            self.transport.as_deref(),
            self.timeout,
            signal,
        )
        .await
    }
}

static FEDERATION_TOKEN_CACHE: OnceLock<StdMutex<HashMap<String, FederationCacheSlot>>> =
    OnceLock::new();

fn federation_token_cache() -> &'static StdMutex<HashMap<String, FederationCacheSlot>> {
    FEDERATION_TOKEN_CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn federation_cache_slot(
    key: &str,
    transport_identity: Option<Arc<dyn ProviderTransport>>,
) -> FederationCacheSlot {
    let mut cache = federation_token_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.len() >= 64 && !cache.contains_key(key) {
        cache.clear();
    }
    cache
        .entry(key.to_owned())
        .or_insert_with(|| Arc::new(FederationCacheSlotInner::new(transport_identity)))
        .clone()
}

/// Resolve an Anthropic workload-identity token and cache it in memory. Tokens
/// inside the SDK's 30–120 second advisory window are returned while a
/// deduplicated background refresh is scheduled. The cache key contains only a
/// hash of the base URL, federation configuration, and custom transport identity.
#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_federated_token(
    client: &Client,
    base_url: &str,
    federation_rule_id: &str,
    organization_id: &str,
    service_account_id: Option<&str>,
    workspace_id: Option<&str>,
    identity_token_file: &str,
    user_agent: &str,
    transport: Option<Arc<dyn ProviderTransport>>,
    timeout: Duration,
    signal: Option<&CancellationToken>,
) -> Result<(String, String)> {
    let transport_identity = transport
        .as_ref()
        .map(|transport| Arc::as_ptr(transport) as *const () as usize);
    let key = federation_cache_key(
        base_url,
        federation_rule_id,
        organization_id,
        service_account_id,
        workspace_id,
        identity_token_file,
        transport_identity,
    );
    let slot = federation_cache_slot(&key, transport.clone());
    let mut state = lock_cache_slot(&slot, signal).await?;
    let now = super::now_millis()?;
    let refresh = FederationRefreshRequest {
        client: client.clone(),
        base_url: base_url.to_owned(),
        federation_rule_id: federation_rule_id.to_owned(),
        organization_id: organization_id.to_owned(),
        service_account_id: service_account_id.map(str::to_owned),
        workspace_id: workspace_id.map(str::to_owned),
        identity_token_file: identity_token_file.to_owned(),
        user_agent: user_agent.to_owned(),
        transport,
        timeout,
    };
    if state
        .pending
        .as_ref()
        .is_some_and(|pending| pending.receiver.has_changed().is_err())
    {
        state.pending = None;
    }

    if state.force_refresh {
        state.force_refresh = false;
        state.generation = state.generation.wrapping_add(1);
        state.pending = None;
        let (access_token, expires_at_ms) = refresh.exchange(signal).await?;
        state.token = Some(CachedFederationToken {
            access_token: access_token.clone(),
            expires_at_ms,
        });
        state.last_advisory_error_ms = 0;
        return Ok((access_token, key));
    }

    let cached_token = state.token.as_ref().map(|token| {
        (
            token.expires_at_ms.saturating_sub(now),
            token.access_token.clone(),
        )
    });
    if let Some((remaining_ms, access_token)) = cached_token
        && remaining_ms > FEDERATION_MANDATORY_REFRESH_MS
    {
        if remaining_ms <= FEDERATION_ADVISORY_REFRESH_MS {
            schedule_advisory_federation_refresh(&slot, &mut state, refresh, now);
        }
        return Ok((access_token, key));
    }

    let pending = state
        .pending
        .as_ref()
        .map(|pending| (pending.receiver.clone(), pending.receiver.has_changed()));
    if let Some((receiver, status)) = pending {
        match status {
            Ok(false) => {
                drop(state);
                let token = wait_for_federation_refresh(receiver, signal).await?;
                return Ok((token.access_token, key));
            }
            Ok(true) => {
                state.pending = None;
                drop(state);
                let token = wait_for_federation_refresh(receiver, signal).await?;
                return Ok((token.access_token, key));
            }
            Err(_) => state.pending = None,
        }
    }

    let (access_token, expires_at_ms) = refresh.exchange(signal).await?;
    state.token = Some(CachedFederationToken {
        access_token: access_token.clone(),
        expires_at_ms,
    });
    state.last_advisory_error_ms = 0;
    Ok((access_token, key))
}

pub(super) async fn invalidate_federated_token(key: &str) {
    let slot = federation_token_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(key)
        .cloned();
    if let Some(slot) = slot {
        let mut state = slot.state.lock().await;
        state.token = None;
        state.force_refresh = true;
        state.generation = state.generation.wrapping_add(1);
        state.pending = None;
    }
}

async fn lock_cache_slot<'a>(
    slot: &'a FederationCacheSlot,
    signal: Option<&CancellationToken>,
) -> Result<tokio::sync::MutexGuard<'a, FederationCacheState>> {
    match signal {
        Some(signal) => tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("Anthropic federation token request was aborted"),
            guard = slot.state.lock() => Ok(guard),
        },
        None => Ok(slot.state.lock().await),
    }
}

fn schedule_advisory_federation_refresh(
    slot: &FederationCacheSlot,
    state: &mut FederationCacheState,
    refresh: FederationRefreshRequest,
    now_ms: u128,
) {
    if state.pending.is_some()
        || (state.last_advisory_error_ms > 0
            && now_ms
                < state
                    .last_advisory_error_ms
                    .saturating_add(FEDERATION_ADVISORY_BACKOFF_MS))
    {
        return;
    }
    let Ok(runtime) = Handle::try_current() else {
        return;
    };

    let generation = state.generation.wrapping_add(1);
    state.generation = generation;
    let (sender, receiver) = watch::channel(None);
    state.pending = Some(PendingFederationRefresh {
        generation,
        receiver,
    });
    let slot = Arc::clone(slot);
    runtime.spawn(async move {
        let outcome = refresh
            .exchange(None)
            .await
            .map(|(access_token, expires_at_ms)| CachedFederationToken {
                access_token,
                expires_at_ms,
            })
            .map_err(|error| format!("{error:#}"));
        {
            let mut state = slot.state.lock().await;
            if state.generation == generation {
                match &outcome {
                    Ok(token) => {
                        state.token = Some(token.clone());
                        state.last_advisory_error_ms = 0;
                    }
                    Err(_) => {
                        state.last_advisory_error_ms = super::now_millis().unwrap_or_default();
                    }
                }
                if state
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.generation == generation)
                {
                    state.pending = None;
                }
            }
        }
        sender.send_replace(Some(outcome));
    });
}

async fn wait_for_federation_refresh(
    mut receiver: watch::Receiver<Option<FederationRefreshOutcome>>,
    signal: Option<&CancellationToken>,
) -> Result<CachedFederationToken> {
    loop {
        if let Some(outcome) = receiver.borrow().clone() {
            return outcome.map_err(|error| {
                anyhow::anyhow!("Anthropic federation token exchange failed: {error}")
            });
        }
        match signal {
            Some(signal) => tokio::select! {
                biased;
                _ = signal.cancelled() => bail!("Anthropic federation token request was aborted"),
                changed = receiver.changed() => {
                    if changed.is_err() {
                        bail!("Anthropic federation token refresh task was cancelled");
                    }
                }
            },
            None => {
                if receiver.changed().await.is_err() {
                    bail!("Anthropic federation token refresh task was cancelled");
                }
            }
        }
    }
}

fn federation_cache_key(
    base_url: &str,
    federation_rule_id: &str,
    organization_id: &str,
    service_account_id: Option<&str>,
    workspace_id: Option<&str>,
    identity_token_file: &str,
    transport_identity: Option<usize>,
) -> String {
    let mut digest = Sha256::new();
    for value in [
        base_url.trim_end_matches('/'),
        federation_rule_id,
        organization_id,
        service_account_id.unwrap_or_default(),
        workspace_id.unwrap_or_default(),
        identity_token_file,
    ] {
        digest.update((value.len() as u64).to_be_bytes());
        digest.update(value.as_bytes());
    }
    match transport_identity {
        Some(identity) => {
            digest.update([1]);
            digest.update(identity.to_be_bytes());
        }
        None => digest.update([0]),
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn exchange_federation_token(
    client: &Client,
    base_url: &str,
    federation_rule_id: &str,
    organization_id: &str,
    service_account_id: Option<&str>,
    workspace_id: Option<&str>,
    identity_token_file: &str,
    user_agent: &str,
    transport: Option<&dyn ProviderTransport>,
    timeout: Duration,
    signal: Option<&CancellationToken>,
) -> Result<(String, u128)> {
    let endpoint = federation_token_endpoint(base_url)?;
    if signal.is_some_and(CancellationToken::is_cancelled) {
        bail!("Anthropic federation token request was aborted");
    }
    let mut assertion = String::new();
    std::fs::File::open(identity_token_file)
        .with_context(|| format!("open Anthropic identity token file at {identity_token_file}"))?
        .take((MAX_IDENTITY_TOKEN_BYTES + 1) as u64)
        .read_to_string(&mut assertion)
        .with_context(|| format!("read Anthropic identity token file at {identity_token_file}"))?;
    let assertion = assertion.trim();
    if assertion.is_empty() {
        bail!("Anthropic identity token file at {identity_token_file} is empty");
    }
    if assertion.len() > MAX_IDENTITY_TOKEN_BYTES {
        bail!(
            "Anthropic identity token exceeds the {} KiB assertion limit",
            MAX_IDENTITY_TOKEN_BYTES / 1024
        );
    }
    if signal.is_some_and(CancellationToken::is_cancelled) {
        bail!("Anthropic federation token request was aborted");
    }

    let mut payload = json!({
        "grant_type": FEDERATION_GRANT_TYPE,
        "assertion": assertion,
        "federation_rule_id": federation_rule_id,
        "organization_id": organization_id,
    });
    if let Some(service_account_id) = service_account_id {
        payload["service_account_id"] = json!(service_account_id);
    }
    if let Some(workspace_id) = workspace_id {
        payload["workspace_id"] = json!(workspace_id);
    }
    let body = serde_json::to_vec(&payload).context("encode Anthropic federation token request")?;
    let response = send_federation_exchange(
        client, &endpoint, &body, user_agent, transport, timeout, signal,
    )
    .await?;
    let status = response.status;
    let request_id = response
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("request-id"))
        .or_else(|| {
            response
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("x-request-id"))
        })
        .map(|(_, value)| value.clone());
    if !(200..300).contains(&status) {
        let request_id = request_id
            .as_deref()
            .map(|value| format!("; request-id={value}"))
            .unwrap_or_default();
        let diagnostic = redact_federation_error_body(&response.body, assertion);
        let hint = if status == 401 {
            let workspace_hint = if workspace_id.is_none_or(str::is_empty) {
                " If your federation rule is scoped to multiple workspaces, set the ANTHROPIC_WORKSPACE_ID environment variable or the workspace_id config key."
            } else {
                ""
            };
            format!(
                " Ensure your federation rule matches your identity token.{workspace_hint} View your authentication events in the Workload identity page of Claude Console for more details."
            )
        } else {
            String::new()
        };
        bail!(
            "Anthropic federation token exchange failed with status {status}{request_id}: {diagnostic}{hint}"
        );
    }
    let token_response: Value = serde_json::from_slice(&response.body)
        .context("Anthropic federation token endpoint returned invalid JSON")?;
    let access_token = token_response
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .context("Anthropic federation token endpoint response has no access_token")?
        .to_owned();
    if token_response
        .get("token_type")
        .and_then(Value::as_str)
        .is_some_and(|token_type| !token_type.eq_ignore_ascii_case("bearer"))
    {
        bail!("Anthropic federation token endpoint returned a non-Bearer token_type");
    }
    let expires_in = token_response
        .get("expires_in")
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        })
        .filter(|seconds| seconds.is_finite())
        .context("Anthropic federation token endpoint response has no finite expires_in")?;
    let expires_at_ms = super::now_millis()?.saturating_add((expires_in * 1000.0).round() as u128);
    Ok((access_token, expires_at_ms))
}

fn redact_federation_error_body(body: &[u8], assertion: &str) -> String {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return "non-JSON response body omitted".to_owned();
    };
    let Some(object) = value.as_object() else {
        return "non-object response body omitted".to_owned();
    };

    let mut safe = serde_json::Map::new();
    for key in ["error", "error_description", "error_uri"] {
        let Some(value) = object.get(key).and_then(Value::as_str) else {
            continue;
        };
        let value = value.replace(assertion, "[REDACTED]");
        let token_pattern = FEDERATION_ERROR_TOKEN_PATTERN.get_or_init(|| {
            regex::Regex::new(
                r"(?i)\bBearer\s+\S+|\bsk-ant-[A-Za-z0-9_-]+\b|\beyJ[A-Za-z0-9_-]*\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\b",
            )
            .expect("federation error token-redaction pattern is valid")
        });
        safe.insert(
            key.to_owned(),
            Value::String(token_pattern.replace_all(&value, "[REDACTED]").into_owned()),
        );
    }
    truncate_federation_error(&serde_json::to_string(&Value::Object(safe)).unwrap_or_default())
}

fn truncate_federation_error(value: &str) -> String {
    let char_count = value.chars().count();
    if char_count <= MAX_FEDERATION_ERROR_CHARS {
        return value.to_owned();
    }
    let suffix = format!(
        "... <{} more chars>",
        char_count - MAX_FEDERATION_ERROR_CHARS
    );
    let prefix_char_count = MAX_FEDERATION_ERROR_CHARS.saturating_sub(suffix.chars().count());
    let prefix = value.chars().take(prefix_char_count).collect::<String>();
    format!("{prefix}{suffix}")
}

fn federation_token_endpoint(base_url: &str) -> Result<String> {
    let parsed = Url::parse(base_url)
        .with_context(|| format!("invalid Anthropic federation base URL {base_url:?}"))?;
    let secure = parsed.scheme() == "https";
    let local_http = parsed.scheme() == "http"
        && parsed.host_str().is_some_and(|host| {
            matches!(
                host.trim_start_matches('[')
                    .trim_end_matches(']')
                    .to_ascii_lowercase()
                    .as_str(),
                "localhost" | "127.0.0.1" | "::1"
            )
        });
    if !secure && !local_http {
        bail!("refusing to send Anthropic federation assertion over non-HTTPS URL {base_url:?}");
    }
    Ok(format!(
        "{}{}",
        crate::runtime::provider::anthropic::versioned_api_root(base_url),
        FEDERATION_TOKEN_ENDPOINT
    ))
}

struct FederationResponse {
    status: u16,
    headers: std::collections::BTreeMap<String, String>,
    body: Vec<u8>,
}

async fn send_federation_exchange(
    client: &Client,
    endpoint: &str,
    body: &[u8],
    user_agent: &str,
    transport: Option<&dyn ProviderTransport>,
    timeout: Duration,
    signal: Option<&CancellationToken>,
) -> Result<FederationResponse> {
    let mut headers = std::collections::BTreeMap::from([
        (
            "anthropic-beta".to_owned(),
            format!("{OAUTH_API_BETA},{FEDERATION_BETA}"),
        ),
        ("content-type".to_owned(), "application/json".to_owned()),
        ("user-agent".to_owned(), user_agent.to_owned()),
    ]);
    if headers["user-agent"].is_empty() {
        headers.remove("user-agent");
    }
    if let Some(transport) = transport {
        let send = transport.send(ProviderHttpRequest {
            method: ProviderHttpMethod::Post,
            url: endpoint.to_owned(),
            headers,
            body: Some(body.to_vec()),
            timeout_ms: Some(timeout.as_millis().min(u128::from(u64::MAX)) as u64),
        });
        let response = match signal {
            Some(signal) => tokio::select! {
                biased;
                _ = signal.cancelled() => bail!("Anthropic federation token request was aborted"),
                response = tokio::time::timeout(timeout, send) => response
                    .context("Anthropic federation token exchange timed out")??,
            },
            None => tokio::time::timeout(timeout, send)
                .await
                .context("Anthropic federation token exchange timed out")??,
        };
        let status = response.metadata.status;
        let response_headers = response.metadata.headers.clone();
        let read_body = read_injected_federation_body(response.body);
        let bytes = match signal {
            Some(signal) => tokio::select! {
                biased;
                _ = signal.cancelled() => bail!("Anthropic federation token request was aborted"),
                bytes = tokio::time::timeout(timeout, read_body) => bytes
                    .context("read Anthropic federation token response timed out")??,
            },
            None => tokio::time::timeout(timeout, read_body)
                .await
                .context("read Anthropic federation token response timed out")??,
        };
        return Ok(FederationResponse {
            status,
            headers: response_headers,
            body: bytes,
        });
    }

    let mut request_headers = HeaderMap::new();
    request_headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    request_headers.insert(
        reqwest::header::HeaderName::from_static("anthropic-beta"),
        reqwest::header::HeaderValue::from_static("oauth-2025-04-20,oidc-federation-2026-04-01"), // gitleaks:allow
    );
    if !user_agent.is_empty() {
        request_headers.insert(
            reqwest::header::USER_AGENT,
            reqwest::header::HeaderValue::from_str(user_agent)
                .context("invalid Anthropic federation user-agent")?,
        );
    }
    let send = client
        .post(endpoint)
        .headers(request_headers)
        .body(body.to_vec())
        .timeout(timeout)
        .send();
    let response = match signal {
        Some(signal) => tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("Anthropic federation token request was aborted"),
            response = send => response.context("send Anthropic federation token request")?,
        },
        None => send
            .await
            .context("send Anthropic federation token request")?,
    };
    let status = response.status().as_u16();
    let response_headers = response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_ascii_lowercase(), value.to_owned()))
        })
        .collect();
    let read_body = read_reqwest_federation_body(response);
    let bytes = match signal {
        Some(signal) => tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("Anthropic federation token request was aborted"),
            bytes = tokio::time::timeout(timeout, read_body) => bytes
                .context("read Anthropic federation token response timed out")??,
        },
        None => tokio::time::timeout(timeout, read_body)
            .await
            .context("read Anthropic federation token response timed out")??,
    };
    Ok(FederationResponse {
        status,
        headers: response_headers,
        body: bytes,
    })
}

async fn read_reqwest_federation_body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("read Anthropic federation token response")?
    {
        append_federation_body(&mut bytes, &chunk)?;
    }
    Ok(bytes)
}

async fn read_injected_federation_body(
    mut body: crate::runtime::ProviderResponseBody,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = body
        .next_chunk()
        .await
        .transpose()
        .context("read injected Anthropic federation token response")?
    {
        append_federation_body(&mut bytes, &chunk)?;
    }
    Ok(bytes)
}

fn append_federation_body(body: &mut Vec<u8>, chunk: &[u8]) -> Result<()> {
    if body.len().saturating_add(chunk.len()) > MAX_TOKEN_RESPONSE_BYTES {
        bail!("Anthropic federation token response exceeds the 1 MiB size limit");
    }
    body.extend_from_slice(chunk);
    Ok(())
}

pub(super) async fn request_refresh(refresh_token: &str) -> Result<RefreshedToken> {
    let token_url = anthropic_token_url();
    let client_id = anthropic_client_id();
    let client = crate::runtime::provider::http_client_builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("create HTTP client for Pi Anthropic token refresh")?;
    let response = client
        .post(token_url.as_str())
        .header(reqwest::header::ACCEPT, "application/json")
        .json(&serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": client_id,
            "refresh_token": refresh_token,
        }))
        .send()
        .await
        .context("request Pi Anthropic OAuth token refresh")?;
    let status = response.status();
    let body = response
        .text()
        .await
        .context("read Pi Anthropic OAuth refresh response")?;
    if !status.is_success() {
        let diagnostic = redact_federation_error_body(body.as_bytes(), refresh_token);
        bail!(
            "Anthropic token refresh request failed. url={token_url}; status={status}; detail={diagnostic}"
        );
    }
    let payload: Value = serde_json::from_str(&body).with_context(|| {
        format!("Anthropic token refresh returned invalid JSON. url={token_url}")
    })?;
    let access = require_string(&payload, "access_token")?;
    let refresh = super::rotated_refresh_token(&payload)?;
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("Anthropic OAuth refresh response has invalid expires_in")?;
    let expires = super::now_millis()?
        .saturating_add((expires_in * 1000.0).round() as u128)
        .saturating_sub(EXPIRY_SKEW_MS)
        .try_into()
        .context("Anthropic OAuth refresh expiry is out of range")?;
    Ok(RefreshedToken::new(access, refresh, expires))
}

fn require_string(payload: &Value, field: &str) -> Result<String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("Anthropic OAuth refresh response has no {field}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_error_redaction_strips_tokens_and_raw_secrets() {
        let body = serde_json::json!({
            "error": "invalid_grant",
            "error_description": "invalid token sk-ant-oat01-secret and rt-live-token",
            "access_token": "sk-ant-oat01-leaked",
            "refresh_token": "rt-live-token"
        })
        .to_string();
        let diagnostic = redact_federation_error_body(body.as_bytes(), "rt-live-token");
        assert!(diagnostic.contains("invalid_grant"), "{diagnostic}");
        assert!(!diagnostic.contains("sk-ant-oat01-secret"), "{diagnostic}");
        assert!(!diagnostic.contains("sk-ant-oat01-leaked"), "{diagnostic}");
        assert!(!diagnostic.contains("rt-live-token"), "{diagnostic}");
    }
}
