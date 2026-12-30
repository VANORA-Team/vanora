//! Vanora's provider credential store.
//!
//! Credentials are read from and written to `~/.vanora/auth.json`. The older
//! `~/.vanora/agent/auth.json` is read as a fallback while the current file is
//! incomplete. Pi's `~/.pi` files are not read or written.

use std::{
    collections::BTreeMap,
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::{Map, Value};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    time::{Instant, sleep, timeout},
};

use super::radius_config::RadiusGatewayConfig;
use super::{ProviderEnv, ProviderHeaders, ProviderKind, ProviderRequestOptions};

mod anthropic;
pub(super) mod device_key;
pub(crate) mod endpoints;
mod github_copilot;
mod kimi_coding;
mod meta;
mod openai_chatgpt;
mod radius;

/// A bounded excerpt of a non-success response body for an error message.
/// Auth endpoints occasionally echo submitted token material or return
/// large diagnostics, and neither belongs in full in an error that travels
/// through logs and UIs.
pub(super) fn error_body_excerpt(body: &str) -> String {
    let mut end = body.len().min(2_000);
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    if end < body.len() {
        format!("{}... [truncated {} bytes]", &body[..end], body.len() - end)
    } else {
        body.to_owned()
    }
}
mod xai;

const OAUTH_REFRESH_WINDOW_MS: u128 = 5 * 60 * 1000;

pub(super) fn oauth_refresh_window_ms(provider_id: &str) -> u128 {
    if provider_id == super::vanora_api::ID {
        // The desktop access token can expire within the common refresh window.
        30_000
    } else {
        OAUTH_REFRESH_WINDOW_MS
    }
}
const AUTH_LOCK_STALE_AFTER: Duration = Duration::from_secs(30);
const AUTH_LOCK_WAIT_LIMIT: Duration = Duration::from_secs(60);
const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const COMMAND_CONFIG_VALUE_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const CLOUDFLARE_API_KEY_ENV: &str = "CLOUDFLARE_API_KEY";
const CLOUDFLARE_ACCOUNT_ID_ENV: &str = "CLOUDFLARE_ACCOUNT_ID";
const CLOUDFLARE_GATEWAY_ID_ENV: &str = "CLOUDFLARE_GATEWAY_ID";
static AUTH_TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Provider auth resolved from Vanora's credential store.
///
/// `api_key` remains separate from `headers` for compatibility with callers
/// that construct provider clients from a token. Some providers, such as
/// Cloudflare AI Gateway, authenticate through request headers instead.
#[derive(Clone, Default)]
pub struct PiCredentialAuth {
    pub api_key: Option<String>,
    /// Credential kind from `auth.json`, used to filter provider model lists.
    pub credential_type: Option<String>,
    /// Model ids the credential's plan enables, when the provider reports them.
    pub available_model_ids: Option<Vec<String>>,
    /// Provider-specific endpoint derived from the credential, such as the
    /// GitHub Copilot proxy endpoint encoded in its OAuth access token.
    pub base_url: Option<String>,
    pub env: ProviderEnv,
    pub headers: ProviderHeaders,
}

/// Runtime auth and request options resolved for a provider.
#[derive(Clone, Default)]
pub struct ResolvedProviderAuth {
    pub api_key: String,
    /// Credential kind from `auth.json`, used to filter provider model lists.
    pub credential_type: Option<String>,
    /// Model ids the credential's plan enables, when the provider reports them.
    pub available_model_ids: Option<Vec<String>>,
    /// Auth-derived endpoint. Explicit caller configuration takes precedence.
    pub base_url: Option<String>,
    pub request_options: ProviderRequestOptions,
    /// Whether stored credentials, provider env, an explicit key, or supported
    /// ambient credentials make this provider available for model selection.
    pub configured: bool,
}

enum PiCredentialAuthResolution {
    Resolved(PiCredentialAuth),
    Unconfigured,
    StoredCredentialBlocksAmbient,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum AuthResolutionMode {
    Resolve,
    CheckOnly,
}

/// Pre-loaded snapshot of `auth.json` and the legacy fallback `agent/auth.json`
/// so multi-provider model discovery reads and parses credential files once.
#[derive(Clone, Default)]
pub(crate) struct StoredAuthSnapshot {
    sources: Vec<(PathBuf, Value)>,
}

impl StoredAuthSnapshot {
    pub(crate) fn load() -> Result<Self> {
        Self::from_paths(&vanora_auth_path()?, &legacy_vanora_auth_path()?)
    }

    pub(crate) fn from_paths(current_path: &Path, legacy_path: &Path) -> Result<Self> {
        let mut sources = Vec::new();
        for path in [current_path, legacy_path] {
            let Some(data) = read_auth_data(path)? else {
                continue;
            };
            if !data.is_object() {
                bail!("credentials at {} must be a JSON object", path.display());
            }
            sources.push((path.to_path_buf(), data));
        }
        Ok(Self { sources })
    }

    fn location_for(&self, provider_id: &str) -> Option<LocatedAuth> {
        for (path, data) in &self.sources {
            if data
                .as_object()
                .is_some_and(|credentials| credentials.contains_key(provider_id))
            {
                return Some(LocatedAuth {
                    path: path.clone(),
                    data: data.clone(),
                });
            }
        }
        None
    }
}

/// Resolve request auth using the same sources as the CLI and TUI.
///
/// `allow_generic_api_key` must only be true when the provider is already
/// selected. `VANORA_API_KEY` does not identify a provider by itself and must
/// not make every provider appear available during global model discovery.
pub async fn resolve_provider_auth(
    provider: ProviderKind,
    explicit_api_key: Option<String>,
    gateway: Option<&str>,
    allow_generic_api_key: bool,
) -> Result<ResolvedProviderAuth> {
    let is_vanora = provider.id() == super::vanora_api::ID;
    let mut auth = resolve_provider_auth_sources(
        provider,
        explicit_api_key,
        gateway,
        allow_generic_api_key,
        AuthResolutionMode::Resolve,
        None,
    )
    .await?;
    if is_vanora && auth.configured {
        if super::vanora_api::catalog_for_credential(&auth.api_key).is_none() {
            super::vanora_api::refresh_catalog(&auth.api_key).await?;
        }
        // Session metadata treats the OAuth credential marker as a subscription.
        auth.credential_type = auth.credential_type.filter(|kind| kind != "oauth");
    }
    Ok(auth)
}

/// Resolve a Vanora gateway Bearer credential for standalone tool endpoints
/// without fetching `/v1/config` model catalogs.
pub(crate) async fn resolve_vanora_search_credential(
    allow_generic_api_key: bool,
) -> Result<Option<String>> {
    let provider = if let Ok(config) = crate::runtime::ModelConfig::load_default_shared()
        && let Some(provider) = config.provider_kind(super::vanora_api::ID)?
    {
        provider
    } else {
        super::vanora_api::ID.parse::<ProviderKind>()?
    };
    let empty_snapshot = StoredAuthSnapshot::default();
    let snapshot = vanora_auth_path().is_err().then_some(&empty_snapshot);
    let auth = resolve_provider_auth_sources(
        provider,
        None,
        None,
        allow_generic_api_key,
        AuthResolutionMode::Resolve,
        snapshot,
    )
    .await?;
    Ok(auth
        .configured
        .then_some(auth.api_key)
        .filter(|key| !key.trim().is_empty()))
}

/// Check provider auth locally without refreshing expired OAuth tokens or
/// fetching remote model catalogs over the network.
///
/// Matches Pi's `Models.checkAuth`: stored OAuth credentials report their
/// retained access token and model filters immediately, while `ProviderClient`
/// refreshes expired tokens lazily on the first real request.
pub async fn check_provider_auth(
    provider: ProviderKind,
    explicit_api_key: Option<String>,
    gateway: Option<&str>,
    allow_generic_api_key: bool,
) -> Result<ResolvedProviderAuth> {
    let snapshot = StoredAuthSnapshot::load()?;
    check_provider_auth_with_snapshot(
        provider,
        explicit_api_key,
        gateway,
        allow_generic_api_key,
        &snapshot,
    )
    .await
}

pub(crate) async fn check_provider_auth_with_snapshot(
    provider: ProviderKind,
    explicit_api_key: Option<String>,
    gateway: Option<&str>,
    allow_generic_api_key: bool,
    snapshot: &StoredAuthSnapshot,
) -> Result<ResolvedProviderAuth> {
    let is_vanora = provider.id() == super::vanora_api::ID;
    let mut auth = resolve_provider_auth_sources(
        provider,
        explicit_api_key,
        gateway,
        allow_generic_api_key,
        AuthResolutionMode::CheckOnly,
        Some(snapshot),
    )
    .await?;
    if is_vanora && auth.configured {
        // Session metadata treats the OAuth credential marker as a subscription.
        auth.credential_type = auth.credential_type.filter(|kind| kind != "oauth");
    }
    Ok(auth)
}

async fn resolve_provider_auth_sources(
    provider: ProviderKind,
    explicit_api_key: Option<String>,
    gateway: Option<&str>,
    allow_generic_api_key: bool,
    mode: AuthResolutionMode,
    snapshot: Option<&StoredAuthSnapshot>,
) -> Result<ResolvedProviderAuth> {
    let configured = provider.configured_runtime().cloned();
    let gateway = gateway.or_else(|| {
        configured
            .as_ref()
            .and_then(|config| config.base_url.as_deref())
    });
    if provider.id() == super::llama_cpp::ID {
        let auth = resolve_llama_auth(
            gateway,
            explicit_api_key,
            configured.as_ref().and_then(|c| c.api_key.as_deref()),
            snapshot,
        )
        .await?;
        return apply_model_config_auth(provider.id(), configured.as_ref(), auth).await;
    }
    if let Some(api_key) = explicit_api_key {
        let resolved = resolve_provider_auth_without_model_config(
            provider.clone(),
            Some(api_key),
            gateway,
            allow_generic_api_key,
            mode,
            snapshot,
        )
        .await?;
        return apply_model_config_auth(provider.id(), configured.as_ref(), resolved).await;
    }

    if let Some(config) = configured.as_ref()
        && let Some(raw_api_key) = config.api_key.as_deref()
    {
        if let Some(auth) =
            resolve_pi_stored_credential_auth(provider.id(), gateway, mode, snapshot).await?
        {
            if auth.api_key.as_deref().is_none_or(str::is_empty)
                && auth.base_url.is_none()
                && auth.env.is_empty()
                && auth.headers.is_empty()
            {
                return Ok(ResolvedProviderAuth::default());
            }
            return apply_model_config_auth(
                provider.id(),
                configured.as_ref(),
                resolved_auth_from_pi_credential(auth),
            )
            .await;
        }
        let Some(api_key) = resolve_config_value(raw_api_key, None, None).await? else {
            return Ok(ResolvedProviderAuth::default());
        };
        if api_key.is_empty() {
            return Ok(ResolvedProviderAuth::default());
        }
        let resolved = resolve_model_config_api_key(&provider, api_key).await?;
        return apply_model_config_auth(provider.id(), configured.as_ref(), resolved).await;
    }

    let resolved = resolve_provider_auth_without_model_config(
        provider.clone(),
        None,
        gateway,
        allow_generic_api_key,
        mode,
        snapshot,
    )
    .await?;
    apply_model_config_auth(provider.id(), configured.as_ref(), resolved).await
}

/// Resolve the request headers contributed by one `models.json` model.
///
/// Provider auth resolves configured model headers alongside model auth and merges them
/// after provider-level auth headers. Keep this separate from provider auth
/// discovery because each model may define different headers.
pub async fn apply_configured_model_auth(
    provider: &ProviderKind,
    model_id: &str,
    mut resolved: ResolvedProviderAuth,
) -> Result<ResolvedProviderAuth> {
    let Some(model) = provider
        .configured_runtime()
        .and_then(|runtime| runtime.models.iter().find(|model| model.id == model_id))
    else {
        return Ok(resolved);
    };
    let mut headers = resolved.request_options.headers.take().unwrap_or_default();
    for (name, raw_value) in &model.headers {
        let value = resolve_config_value(raw_value, None, resolved.request_options.env.as_ref())
            .await?
            .with_context(|| {
                format!(
                    "header {name:?} for model {}/{} references an unset environment variable",
                    provider.id(),
                    model_id
                )
            })?;
        remove_case_insensitive_header(&mut headers, name);
        headers.insert(name.clone(), Some(value));
    }
    if !headers.is_empty() {
        resolved.request_options.headers = Some(headers);
    }
    Ok(resolved)
}

/// A router URL enables local inference even without a key. A generic cloud
/// credential must never be forwarded to the local router.
async fn resolve_llama_auth(
    gateway: Option<&str>,
    explicit_key: Option<String>,
    configured_key: Option<&str>,
    snapshot: Option<&StoredAuthSnapshot>,
) -> Result<ResolvedProviderAuth> {
    use super::llama_cpp::{ID, server_url};
    let location = match snapshot {
        Some(snapshot) => snapshot.location_for(ID),
        None => auth_location_for(ID)?,
    };
    let stored = location.as_ref().and_then(|location| location.data.get(ID));
    let scoped = stored.and_then(|stored| stored.get("env"));
    let url = gateway
        .map(str::to_owned)
        .or_else(|| {
            scoped
                .and_then(|env| env["LLAMA_BASE_URL"].as_str())
                .map(str::to_owned)
        })
        .or_else(|| env::var("LLAMA_BASE_URL").ok());
    let Some(url) = url.filter(|url| !url.trim().is_empty()) else {
        return Ok(ResolvedProviderAuth::default());
    };
    let url = server_url(&url)?;
    let key = match explicit_key {
        Some(key) => Some(key),
        None => match stored
            .and_then(|stored| stored["key"].as_str())
            .or(configured_key)
        {
            Some(key) => resolve_config_value(key, scoped, None).await?,
            None => None,
        },
    };
    let api_key = key
        .or_else(|| env::var("LLAMA_API_KEY").ok())
        .filter(|key| !key.is_empty())
        .unwrap_or_else(|| "local".to_owned());
    Ok(ResolvedProviderAuth {
        base_url: Some(format!("{url}/v1")),
        configured: true,
        api_key,
        credential_type: Some("api_key".into()),
        ..Default::default()
    })
}

async fn resolve_provider_auth_without_model_config(
    provider: ProviderKind,
    explicit_api_key: Option<String>,
    gateway: Option<&str>,
    allow_generic_api_key: bool,
    mode: AuthResolutionMode,
    snapshot: Option<&StoredAuthSnapshot>,
) -> Result<ResolvedProviderAuth> {
    if let Some(api_key) = explicit_api_key
        && provider_supports_credential_type(provider.id(), "api_key")?
    {
        if matches!(
            provider.id(),
            "cloudflare-workers-ai" | "cloudflare-ai-gateway"
        ) {
            let credential = Map::from_iter([
                ("type".to_owned(), Value::String("api_key".to_owned())),
                ("key".to_owned(), Value::String(api_key)),
            ]);
            let Some(auth) = resolve_cloudflare_auth(provider.id(), &credential, false).await?
            else {
                return Ok(ResolvedProviderAuth::default());
            };
            return Ok(resolved_auth_from_pi_credential(auth));
        }
        let configured = !api_key.is_empty();
        return Ok(ResolvedProviderAuth {
            api_key,
            base_url: None,
            request_options: ProviderRequestOptions::default(),
            configured,
            ..ResolvedProviderAuth::default()
        });
    }

    let mut request_options = ProviderRequestOptions::default();
    match resolve_pi_credential_auth_resolution_with_options(provider.id(), gateway, mode, snapshot)
        .await?
    {
        PiCredentialAuthResolution::Resolved(auth) => {
            return Ok(resolved_auth_from_pi_credential(auth));
        }
        PiCredentialAuthResolution::StoredCredentialBlocksAmbient => {
            return Ok(ResolvedProviderAuth {
                api_key: String::new(),
                base_url: None,
                request_options,
                configured: false,
                ..ResolvedProviderAuth::default()
            });
        }
        PiCredentialAuthResolution::Unconfigured => {}
    }

    if provider.id() == "anthropic"
        && let Some(auth_token) = env::var("ANTHROPIC_AUTH_TOKEN")
            .ok()
            .filter(|token| !token.is_empty())
    {
        request_options.headers = Some(BTreeMap::from([(
            "authorization".to_owned(),
            Some(format!("Bearer {auth_token}")),
        )]));
        return Ok(ResolvedProviderAuth {
            api_key: String::new(),
            base_url: None,
            request_options,
            configured: true,
            ..ResolvedProviderAuth::default()
        });
    }

    for name in provider.api_key_env() {
        // Cloudflare's auth resolver requires account and gateway metadata as
        // well as a key. The key alone is not a complete credential.
        if matches!(
            provider.id(),
            "cloudflare-workers-ai" | "cloudflare-ai-gateway"
        ) {
            continue;
        }
        // These Anthropic values use Bearer auth and must not be sent through
        // the provider's x-api-key path.
        if provider.id() == "anthropic" && *name == "ANTHROPIC_AUTH_TOKEN" {
            continue;
        }
        if let Some(api_key) = env::var(name).ok().filter(|value| !value.is_empty()) {
            return Ok(ResolvedProviderAuth {
                api_key,
                base_url: None,
                request_options,
                configured: true,
                ..ResolvedProviderAuth::default()
            });
        }
    }

    // Anthropic resolves workload identity federation after its bearer/API-key
    // environment sources. The native adapter exchanges this configuration for
    // an access token; discovery must still treat a complete WIF setup as auth.
    if provider.id() == "anthropic"
        && let Some(federation_env) = anthropic_federation_env()
    {
        request_options.env = Some(federation_env);
        return Ok(ResolvedProviderAuth {
            api_key: String::new(),
            base_url: None,
            request_options,
            configured: true,
            ..ResolvedProviderAuth::default()
        });
    }

    if allow_generic_api_key
        && let Some(api_key) = env::var("VANORA_API_KEY")
            .ok()
            .filter(|value| !value.is_empty())
    {
        return Ok(ResolvedProviderAuth {
            api_key,
            base_url: None,
            request_options,
            configured: true,
            ..ResolvedProviderAuth::default()
        });
    }

    Ok(ResolvedProviderAuth {
        configured: provider.id() == "amazon-bedrock" && bedrock_ambient_credentials_configured(),
        base_url: None,
        api_key: String::new(),
        request_options,
        ..ResolvedProviderAuth::default()
    })
}

async fn resolve_model_config_api_key(
    provider: &ProviderKind,
    api_key: String,
) -> Result<ResolvedProviderAuth> {
    if matches!(
        provider.id(),
        "cloudflare-workers-ai" | "cloudflare-ai-gateway"
    ) {
        let credential = Map::from_iter([
            ("type".to_owned(), Value::String("api_key".to_owned())),
            ("key".to_owned(), Value::String(api_key)),
        ]);
        return Ok(resolve_cloudflare_auth(provider.id(), &credential, false)
            .await?
            .map(resolved_auth_from_pi_credential)
            .unwrap_or_default());
    }
    Ok(ResolvedProviderAuth {
        api_key,
        configured: true,
        ..ResolvedProviderAuth::default()
    })
}

async fn apply_model_config_auth(
    provider_id: &str,
    config: Option<&super::ConfiguredProviderRuntime>,
    mut resolved: ResolvedProviderAuth,
) -> Result<ResolvedProviderAuth> {
    let Some(config) = config else {
        return Ok(resolved);
    };
    let mut headers = resolved.request_options.headers.take().unwrap_or_default();
    for (name, raw_value) in &config.headers {
        let value = resolve_config_value(raw_value, None, resolved.request_options.env.as_ref())
            .await?
            .with_context(|| format!("header {name:?} for provider {provider_id:?} references an unset environment variable"))?;
        remove_case_insensitive_header(&mut headers, name);
        headers.insert(name.clone(), Some(value));
    }
    if config.auth_header {
        if resolved.api_key.is_empty() {
            bail!("provider {provider_id:?}: authHeader requires a resolved API key");
        }
        remove_case_insensitive_header(&mut headers, "authorization");
        headers.insert(
            "Authorization".to_owned(),
            Some(format!("Bearer {}", resolved.api_key)),
        );
    }
    if !headers.is_empty() {
        resolved.request_options.headers = Some(headers);
    }
    Ok(resolved)
}

fn remove_case_insensitive_header(headers: &mut ProviderHeaders, name: &str) {
    headers.retain(|existing, _| !existing.eq_ignore_ascii_case(name));
}

fn resolved_auth_from_pi_credential(auth: PiCredentialAuth) -> ResolvedProviderAuth {
    let mut request_options = ProviderRequestOptions::default();
    if !auth.env.is_empty() {
        request_options.env = Some(auth.env);
    }
    if !auth.headers.is_empty() {
        request_options.headers = Some(auth.headers);
    }
    ResolvedProviderAuth {
        api_key: auth.api_key.unwrap_or_default(),
        credential_type: auth.credential_type,
        available_model_ids: auth.available_model_ids,
        base_url: auth.base_url,
        request_options,
        configured: true,
    }
}

struct LocatedAuth {
    path: PathBuf,
    data: Value,
}

fn auth_location_for(provider_id: &str) -> Result<Option<LocatedAuth>> {
    auth_location_for_paths(
        &vanora_auth_path()?,
        &legacy_vanora_auth_path()?,
        provider_id,
    )
}

fn auth_location_for_paths(
    current_path: &Path,
    legacy_path: &Path,
    provider_id: &str,
) -> Result<Option<LocatedAuth>> {
    for path in [current_path, legacy_path] {
        let Some(data) = read_auth_data(path)? else {
            continue;
        };
        let credentials = data
            .as_object()
            .with_context(|| format!("credentials at {} must be a JSON object", path.display()))?;
        if credentials.contains_key(provider_id) {
            return Ok(Some(LocatedAuth {
                path: path.to_path_buf(),
                data,
            }));
        }
    }
    Ok(None)
}

async fn resolve_pi_stored_credential_auth(
    provider_id: &str,
    gateway: Option<&str>,
    mode: AuthResolutionMode,
    snapshot: Option<&StoredAuthSnapshot>,
) -> Result<Option<PiCredentialAuth>> {
    let found = match snapshot {
        Some(snapshot) => snapshot.location_for(provider_id).is_some(),
        None => auth_location_for(provider_id)?.is_some(),
    };
    if !found {
        return Ok(None);
    }
    Ok(Some(
        match resolve_pi_credential_auth_resolution_with_options(
            provider_id,
            gateway,
            mode,
            snapshot,
        )
        .await?
        {
            PiCredentialAuthResolution::Resolved(auth) => auth,
            PiCredentialAuthResolution::Unconfigured
            | PiCredentialAuthResolution::StoredCredentialBlocksAmbient => {
                PiCredentialAuth::default()
            }
        },
    ))
}

fn anthropic_federation_env() -> Option<ProviderEnv> {
    let mut federation = ProviderEnv::new();
    for name in [
        "ANTHROPIC_FEDERATION_RULE_ID",
        "ANTHROPIC_ORGANIZATION_ID",
        "ANTHROPIC_IDENTITY_TOKEN_FILE",
    ] {
        let value = env::var(name).ok().filter(|value| !value.is_empty())?;
        federation.insert(name.to_owned(), value);
    }
    for name in ["ANTHROPIC_SERVICE_ACCOUNT_ID", "ANTHROPIC_WORKSPACE_ID"] {
        if let Some(value) = env::var(name).ok().filter(|value| !value.is_empty()) {
            federation.insert(name.to_owned(), value);
        }
    }
    Some(federation)
}

/// Resolve the active credential token for a provider from Vanora's `auth.json`.
///
/// API-key entries support literal keys and environment-variable templates.
/// OAuth entries are refreshed with their provider-specific token endpoints
/// and rotated credentials are written back to the same auth file.
pub async fn resolve_pi_credential_token(provider_id: &str) -> Result<Option<String>> {
    resolve_pi_credential_token_for_gateway(provider_id, None).await
}

/// Resolve a stored credential while allowing a caller-selected Radius gateway.
///
/// `gateway` is only used when a Radius OAuth credential needs refreshing. If
/// it is absent, the resolver honors `PI_RADIUS_GATEWAY` and then the built-in default
/// Radius gateway.
pub async fn resolve_pi_credential_token_for_gateway(
    provider_id: &str,
    gateway: Option<&str>,
) -> Result<Option<String>> {
    resolve_pi_credential_token_for_gateway_with_env(provider_id, gateway, None).await
}

/// Resolve stored authentication for a request, including provider-scoped env and
/// header overrides produced by custom auth resolvers.
///
/// The token-only resolver remains available for callers that only need an
/// API key. Cloudflare, Bedrock, and Vertex return additional request options
/// when their stored credential has provider-specific configuration.
pub async fn resolve_pi_credential_auth_for_gateway(
    provider_id: &str,
    gateway: Option<&str>,
) -> Result<Option<PiCredentialAuth>> {
    match resolve_pi_credential_auth_resolution(provider_id, gateway).await? {
        PiCredentialAuthResolution::Resolved(auth) => Ok(Some(auth)),
        PiCredentialAuthResolution::Unconfigured
        | PiCredentialAuthResolution::StoredCredentialBlocksAmbient => Ok(None),
    }
}

/// Resolve the signed-in Vanora account through the shared credential refresh path.
pub async fn resolve_vanora_relay_token() -> Result<String> {
    let auth = resolve_pi_credential_auth_for_gateway(super::vanora_api::ID, None)
        .await?
        .filter(|auth| auth.credential_type.as_deref() == Some("oauth"));
    auth.and_then(|auth| auth.api_key)
        .filter(|token| super::vanora_api::oauth_session_id(token).is_some())
        .context("sign in to your Vanora account with /login to use the official Relay")
}

async fn resolve_pi_credential_auth_resolution(
    provider_id: &str,
    gateway: Option<&str>,
) -> Result<PiCredentialAuthResolution> {
    resolve_pi_credential_auth_resolution_with_options(
        provider_id,
        gateway,
        AuthResolutionMode::Resolve,
        None,
    )
    .await
}

async fn resolve_pi_credential_auth_resolution_with_options(
    provider_id: &str,
    gateway: Option<&str>,
    mode: AuthResolutionMode,
    snapshot: Option<&StoredAuthSnapshot>,
) -> Result<PiCredentialAuthResolution> {
    let location = match snapshot {
        Some(snapshot) => snapshot.location_for(provider_id),
        None => auth_location_for(provider_id)?,
    };
    let Some(location) = location else {
        return Ok(resolve_ambient_custom_auth(provider_id, None)
            .await?
            .map(PiCredentialAuthResolution::Resolved)
            .unwrap_or(PiCredentialAuthResolution::Unconfigured));
    };
    let path = location.path;
    let data = location.data;
    let credentials = data
        .as_object()
        .with_context(|| format!("credentials at {} must be a JSON object", path.display()))?;
    let Some(credential) = credentials.get(provider_id) else {
        return Ok(resolve_ambient_custom_auth(provider_id, None)
            .await?
            .map(PiCredentialAuthResolution::Resolved)
            .unwrap_or(PiCredentialAuthResolution::Unconfigured));
    };
    let credential = credential.as_object().with_context(|| {
        format!("credential for provider {provider_id:?} must be a JSON object")
    })?;
    let credential_type = credential
        .get("type")
        .and_then(Value::as_str)
        .with_context(|| format!("credential for provider {provider_id:?} has no type"))?;

    if !provider_supports_credential_type(provider_id, credential_type)? {
        return Ok(PiCredentialAuthResolution::StoredCredentialBlocksAmbient);
    }

    match credential_type {
        "api_key" => {
            if provider_id == "cloudflare-workers-ai" || provider_id == "cloudflare-ai-gateway" {
                return Ok(resolve_cloudflare_auth(provider_id, credential, true)
                    .await?
                    .map(PiCredentialAuthResolution::Resolved)
                    .unwrap_or(PiCredentialAuthResolution::Unconfigured));
            }
            if provider_id == "google-vertex" {
                return Ok(resolve_vertex_auth(Some(credential))
                    .await?
                    .map(PiCredentialAuthResolution::Resolved)
                    .unwrap_or(PiCredentialAuthResolution::Unconfigured));
            }
            let key = match credential.get("key").and_then(Value::as_str) {
                Some(key) => resolve_config_value(key, credential.get("env"), None).await?,
                None => None,
            }
            .filter(|key| !key.is_empty());
            if let Some(api_key) = key {
                return Ok(PiCredentialAuthResolution::Resolved(PiCredentialAuth {
                    api_key: Some(api_key),
                    credential_type: Some(credential_type.to_owned()),
                    available_model_ids: None,
                    base_url: None,
                    env: provider_env_from_credential(credential.get("env")),
                    headers: ProviderHeaders::new(),
                }));
            }
            Ok(resolve_ambient_custom_auth(provider_id, Some(credential))
                .await?
                .map(PiCredentialAuthResolution::Resolved)
                .unwrap_or(PiCredentialAuthResolution::Unconfigured))
        }
        "oauth" => {
            let token = match mode {
                AuthResolutionMode::CheckOnly => {
                    let access = credential
                        .get("access")
                        .and_then(Value::as_str)
                        .filter(|access| !access.is_empty())
                        .with_context(|| {
                            format!(
                                "OAuth credential for provider {provider_id:?} has no access token"
                            )
                        })?;
                    Some(access.to_owned())
                }
                AuthResolutionMode::Resolve => {
                    resolve_pi_credential_token_for_gateway_with_env(provider_id, gateway, None)
                        .await?
                }
            };
            Ok(match token {
                Some(api_key) => {
                    let base_url = (provider_id == "github-copilot")
                        .then(|| github_copilot::resolve_auth_base_url(&api_key, credential));
                    PiCredentialAuthResolution::Resolved(PiCredentialAuth {
                        api_key: Some(api_key),
                        credential_type: Some(credential_type.to_owned()),
                        available_model_ids: credential
                            .get("availableModelIds")
                            .and_then(Value::as_array)
                            .map(|ids| {
                                ids.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect::<Vec<_>>()
                            }),
                        base_url,
                        ..PiCredentialAuth::default()
                    })
                }
                None => PiCredentialAuthResolution::StoredCredentialBlocksAmbient,
            })
        }
        _ => unreachable!("credential type was validated before resolution"),
    }
}

fn provider_supports_credential_type(provider_id: &str, credential_type: &str) -> Result<bool> {
    // Mirror Pi's built-in provider auth declarations. OpenAI Codex is the only
    // built-in provider without an API-key handler; the OAuth list is the set
    // of providers that declare one.
    match credential_type {
        "api_key" => Ok(provider_id != "openai-codex"),
        "oauth" => Ok(matches!(
            provider_id,
            "anthropic"
                | "github-copilot"
                | "kimi-coding"
                | "meta"
                | "openai"
                | "openai-codex"
                | "openrouter"
                | "radius"
                | super::vanora_api::ID
                | "xai"
        )),
        other => bail!("unsupported credential type {other:?} for provider {provider_id:?}"),
    }
}

async fn resolve_ambient_custom_auth(
    provider_id: &str,
    credential: Option<&Map<String, Value>>,
) -> Result<Option<PiCredentialAuth>> {
    match provider_id {
        "cloudflare-workers-ai" | "cloudflare-ai-gateway" => {
            let empty = Map::new();
            resolve_cloudflare_auth(provider_id, credential.unwrap_or(&empty), true).await
        }
        "amazon-bedrock" => resolve_bedrock_scoped_auth(credential),
        "google-vertex" => resolve_vertex_scoped_auth(credential).await,
        _ => Ok(None),
    }
}

async fn resolve_cloudflare_auth(
    provider_id: &str,
    credential: &Map<String, Value>,
    resolve_command_key: bool,
) -> Result<Option<PiCredentialAuth>> {
    let kind_is_gateway = provider_id == "cloudflare-ai-gateway";
    let api_key = if let Some(key) = credential.get("key").and_then(Value::as_str) {
        let resolved = if resolve_command_key {
            resolve_config_value(key, credential.get("env"), None).await?
        } else {
            Some(key.to_owned())
        };
        match resolved {
            Some(value) => Some(value),
            None => env::var(CLOUDFLARE_API_KEY_ENV).ok(),
        }
    } else {
        env::var(CLOUDFLARE_API_KEY_ENV).ok()
    };
    let account_id = cloudflare_credential_value(credential, CLOUDFLARE_ACCOUNT_ID_ENV);
    let gateway_id = kind_is_gateway
        .then(|| cloudflare_credential_value(credential, CLOUDFLARE_GATEWAY_ID_ENV))
        .flatten();
    if !api_key.as_deref().is_some_and(|value| !value.is_empty())
        || !account_id.as_deref().is_some_and(|value| !value.is_empty())
        || (kind_is_gateway && !gateway_id.as_deref().is_some_and(|value| !value.is_empty()))
    {
        return Ok(None);
    }

    let mut env = ProviderEnv::from([(
        CLOUDFLARE_ACCOUNT_ID_ENV.to_owned(),
        account_id.expect("validated Cloudflare account ID"),
    )]);
    if let Some(gateway_id) = gateway_id {
        env.insert(CLOUDFLARE_GATEWAY_ID_ENV.to_owned(), gateway_id);
    }
    let api_key = api_key.expect("validated Cloudflare API key");
    let mut headers = ProviderHeaders::new();
    if kind_is_gateway {
        headers.insert(
            "cf-aig-authorization".to_owned(),
            Some(format!("Bearer {api_key}")),
        );
        headers.insert("Authorization".to_owned(), None);
        headers.insert("x-api-key".to_owned(), None);
    }
    Ok(Some(PiCredentialAuth {
        // Keep the key available to legacy/token-only callers. Header
        // overrides select the correct Cloudflare AI Gateway auth on requests.
        api_key: Some(api_key),
        credential_type: Some("api_key".to_owned()),
        available_model_ids: None,
        base_url: None,
        env,
        headers,
    }))
}

fn cloudflare_credential_value(credential: &Map<String, Value>, name: &str) -> Option<String> {
    let configured = credential
        .get("env")
        .and_then(Value::as_object)
        .and_then(|env| env.get(name));
    if let Some(value) = configured {
        return value.as_str().map(str::to_owned);
    }
    env::var(name).ok()
}

fn resolve_bedrock_scoped_auth(
    credential: Option<&Map<String, Value>>,
) -> Result<Option<PiCredentialAuth>> {
    if let Some(token) = env::var("AWS_BEARER_TOKEN_BEDROCK")
        .ok()
        .filter(|token| !token.is_empty())
    {
        return Ok(Some(PiCredentialAuth {
            api_key: Some(token),
            ..PiCredentialAuth::default()
        }));
    }
    let env = credential
        .map(|credential| provider_env_from_credential(credential.get("env")))
        .unwrap_or_default();
    let profile = env
        .get("AWS_PROFILE")
        .cloned()
        .or_else(|| env::var("AWS_PROFILE").ok());
    if profile
        .as_deref()
        .is_some_and(|profile| !profile.is_empty())
        || bedrock_ambient_credentials_configured()
    {
        return Ok(Some(PiCredentialAuth {
            env,
            ..PiCredentialAuth::default()
        }));
    }
    Ok(None)
}

fn bedrock_ambient_credentials_configured() -> bool {
    if env::var("AWS_BEARER_TOKEN_BEDROCK")
        .ok()
        .is_some_and(|value| !value.is_empty())
        || env::var("AWS_PROFILE")
            .ok()
            .is_some_and(|value| !value.is_empty())
    {
        return true;
    }
    let access_key = env::var("AWS_ACCESS_KEY_ID")
        .ok()
        .is_some_and(|value| !value.is_empty());
    let secret_key = env::var("AWS_SECRET_ACCESS_KEY")
        .ok()
        .is_some_and(|value| !value.is_empty());
    (access_key && secret_key)
        || env::var("AWS_WEB_IDENTITY_TOKEN_FILE")
            .ok()
            .is_some_and(|value| !value.is_empty())
        || env::var("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI")
            .ok()
            .is_some_and(|value| !value.is_empty())
        || env::var("AWS_CONTAINER_CREDENTIALS_FULL_URI")
            .ok()
            .is_some_and(|value| !value.is_empty())
}

async fn resolve_vertex_scoped_auth(
    credential: Option<&Map<String, Value>>,
) -> Result<Option<PiCredentialAuth>> {
    resolve_vertex_auth(credential).await
}

async fn resolve_vertex_auth(
    credential: Option<&Map<String, Value>>,
) -> Result<Option<PiCredentialAuth>> {
    let configured_env = credential.and_then(|credential| credential.get("env"));
    let key = match credential
        .and_then(|credential| credential.get("key"))
        .and_then(Value::as_str)
    {
        Some(key) => resolve_config_value(key, configured_env, None).await?,
        None => None,
    }
    .or_else(|| std::env::var("GOOGLE_CLOUD_API_KEY").ok());
    if let Some(api_key) = key.filter(|key| !key.is_empty()) {
        return Ok(Some(PiCredentialAuth {
            api_key: Some(api_key),
            ..PiCredentialAuth::default()
        }));
    }

    let env = provider_env_from_credential(configured_env);
    let credentials_path = env
        .get("GOOGLE_APPLICATION_CREDENTIALS")
        .cloned()
        .or_else(|| std::env::var("GOOGLE_APPLICATION_CREDENTIALS").ok());
    let credentials_path = credentials_path
        .map(|path| expand_home(PathBuf::from(path)))
        .unwrap_or_else(|| {
            home_directory()
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".config/gcloud/application_default_credentials.json")
        });
    let project = env
        .get("GOOGLE_CLOUD_PROJECT")
        .cloned()
        .or_else(|| std::env::var("GOOGLE_CLOUD_PROJECT").ok())
        .or_else(|| std::env::var("GCLOUD_PROJECT").ok());
    let location = env
        .get("GOOGLE_CLOUD_LOCATION")
        .cloned()
        .or_else(|| std::env::var("GOOGLE_CLOUD_LOCATION").ok());
    if credentials_path.is_file()
        && project.as_deref().is_some_and(|value| !value.is_empty())
        && location.as_deref().is_some_and(|value| !value.is_empty())
    {
        return Ok(Some(PiCredentialAuth {
            env,
            ..PiCredentialAuth::default()
        }));
    }
    Ok(None)
}

fn provider_env_from_credential(value: Option<&Value>) -> ProviderEnv {
    value
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|values| values.iter())
        .filter_map(|(name, value)| value.as_str().map(|value| (name.clone(), value.to_owned())))
        .collect()
}

/// Read the legacy Radius model catalog embedded in a stored OAuth credential.
///
/// The current model store keeps this catalog separately. This accessor lets
/// Vanora migrate credentials written by the earlier Radius implementation.
pub fn load_legacy_radius_gateway_config() -> Result<Option<RadiusGatewayConfig>> {
    Ok(legacy_radius_config(auth_location_for("radius")?))
}

pub(crate) fn legacy_radius_catalog_at(directory: &Path) -> Result<Option<Value>> {
    let location = auth_location_for_paths(
        &directory.join("auth.json"),
        &directory.join("agent/auth.json"),
        "radius",
    )?;
    Ok(legacy_radius_config(location).map(|config| {
        let models = super::radius_gateway_models("radius", &config);
        let images = super::radius_gateway_image_models("radius", &config);
        let classifiers = super::radius_gateway_classifier_models("radius", &config);
        super::radius_typed_models_store_entry(&models, &images, &classifiers, 0)
    }))
}

fn legacy_radius_config(location: Option<LocatedAuth>) -> Option<RadiusGatewayConfig> {
    let location = location?;
    let credential = location.data.get("radius").and_then(Value::as_object)?;
    if credential.get("type").and_then(Value::as_str) != Some("oauth") {
        return None;
    }
    let config = credential.get("gatewayConfig").cloned()?;
    // An invalid legacy gatewayConfig is treated as absent, so ignore
    // malformed cached data here as well.
    super::radius_config::parse_radius_gateway_config(config).ok()
}

/// Resolve a stored credential while applying per-request provider environment
/// overrides to auth-file templates and ambient API-key resolution.
pub(crate) async fn resolve_pi_credential_token_with_env(
    provider_id: &str,
    env_override: Option<&ProviderEnv>,
) -> Result<Option<String>> {
    resolve_pi_credential_token_for_gateway_with_env(provider_id, None, env_override).await
}

async fn resolve_pi_credential_token_for_gateway_with_env(
    provider_id: &str,
    gateway: Option<&str>,
    env_override: Option<&ProviderEnv>,
) -> Result<Option<String>> {
    let Some(location) = auth_location_for(provider_id)? else {
        return Ok(None);
    };
    let path = location.path;
    let data = location.data;
    let credentials = data
        .as_object()
        .with_context(|| format!("credentials at {} must be a JSON object", path.display()))?;
    let Some(credential) = credentials.get(provider_id) else {
        return Ok(None);
    };
    let credential = credential.as_object().with_context(|| {
        format!("credential for provider {provider_id:?} must be a JSON object")
    })?;
    let credential_type = credential
        .get("type")
        .and_then(Value::as_str)
        .with_context(|| format!("credential for provider {provider_id:?} has no type"))?;

    match credential_type {
        "api_key" => {
            let Some(key) = credential.get("key") else {
                return Ok(None);
            };
            let key = key.as_str().with_context(|| {
                format!("API-key credential for provider {provider_id:?} has a non-string key")
            })?;
            resolve_config_value(key, credential.get("env"), env_override)
                .await
                .with_context(|| format!("resolve stored API key for provider {provider_id:?}"))
                .map(|value| value.filter(|value| !value.is_empty()))
        }
        "oauth" => {
            let access = credential
                .get("access")
                .and_then(Value::as_str)
                .filter(|access| !access.is_empty())
                .with_context(|| {
                    format!("OAuth credential for provider {provider_id:?} has no access token")
                })?;
            let expires = credential
                .get("expires")
                .and_then(Value::as_u64)
                .with_context(|| {
                    format!("OAuth credential for provider {provider_id:?} has invalid expiry")
                })? as u128;
            let now = now_millis()?;
            if expires <= now.saturating_add(oauth_refresh_window_ms(provider_id)) {
                // OpenRouter's OAuth exchange produces a long-lived key and the
                // refresh implementation returns that credential unchanged.
                if provider_id == "openrouter" {
                    return Ok(Some(access.to_owned()));
                }
                let refresh = credential
                    .get("refresh")
                    .and_then(Value::as_str)
                    .filter(|refresh| !refresh.is_empty())
                    .with_context(|| {
                        format!(
                            "OAuth credential for provider {provider_id:?} has no refresh token"
                        )
                    })?;
                let client_id = if provider_id == "openai" {
                    Some(
                        credential
                            .get("clientId")
                            .and_then(Value::as_str)
                            .filter(|client_id| !client_id.trim().is_empty())
                            .context(
                                "Stored OpenAI OAuth credential does not contain an issued client ID; reconnect ChatGPT",
                            )?,
                    )
                } else {
                    None
                };
                return refresh_provider_credential(
                    &path,
                    &vanora_auth_path()?,
                    provider_id,
                    refresh,
                    client_id,
                    gateway,
                )
                .await
                .map(Some);
            }
            Ok(Some(access.to_owned()))
        }
        other => bail!("unsupported credential type {other:?} for provider {provider_id:?}"),
    }
}

pub(crate) fn auth_file_path() -> Result<PathBuf> {
    vanora_auth_path()
}

pub(crate) fn stored_credentials() -> Result<BTreeMap<String, Value>> {
    stored_credentials_in(&vanora_auth_path()?, &legacy_vanora_auth_path()?)
}

/// Provider ids with a stored credential, sorted.
///
/// The list merges the current auth file with the legacy fallback the same way
/// auth resolution does, so it reports every provider that would resolve from
/// the store.
pub fn authenticated_provider_ids() -> Result<Vec<String>> {
    Ok(stored_credentials()?.into_keys().collect())
}

/// Remove one provider's credential from `path`, preserving the other entries.
///
/// Returns `Ok(false)` when the auth file or the provider entry is absent. The
/// updated file is published through the same atomic rename as credential
/// writes.
pub(crate) fn remove_provider_credential_at(path: &Path, provider_id: &str) -> Result<bool> {
    // Operate on raw JSON so logout succeeds even if the vault is locked and
    // leaves untouched provider entries exactly as they were stored on disk.
    let Some(mut data) = read_raw_auth_data(path)? else {
        return Ok(false);
    };
    let credentials = data
        .as_object_mut()
        .with_context(|| format!("credentials at {} must be a JSON object", path.display()))?;
    if credentials.remove(provider_id).is_none() {
        return Ok(false);
    }
    write_raw_auth_data_atomically(path, &data)?;
    Ok(true)
}

/// Remove one provider's stored credential from Vanora's current and legacy stores.
pub async fn remove_provider_credential(provider_id: &str) -> Result<bool> {
    let removed =
        remove_provider_credential_in(&auth_file_path()?, &legacy_vanora_auth_path()?, provider_id)
            .await?;
    if removed && provider_id == super::vanora_api::ID {
        super::vanora_api::forget_catalogs();
    }
    Ok(removed)
}

async fn remove_provider_credential_in(
    path: &Path,
    legacy_path: &Path,
    provider_id: &str,
) -> Result<bool> {
    let parent = path.parent().context("auth file has no parent directory")?;
    if !parent.try_exists()? {
        return Ok(false);
    }
    let _lock = AuthFileLock::acquire(path).await?;
    // Remove the fallback before the current entry so it cannot become active again.
    let removed_legacy = remove_provider_credential_at(legacy_path, provider_id)?;
    let removed_current = remove_provider_credential_at(path, provider_id)?;
    Ok(removed_current || removed_legacy)
}

fn stored_credentials_in(
    current_path: &Path,
    legacy_path: &Path,
) -> Result<BTreeMap<String, Value>> {
    let mut merged = BTreeMap::new();
    for path in [legacy_path, current_path] {
        let Some(data) = read_auth_data(path)? else {
            continue;
        };
        let credentials = data
            .as_object()
            .with_context(|| format!("credentials at {} must be a JSON object", path.display()))?;
        for (provider_id, credential) in credentials {
            merged.insert(provider_id.clone(), credential.clone());
        }
    }
    Ok(merged)
}

/// Credential kind stored for `provider_id`, when the store supplies one.
///
/// Provider auth prefers a stored credential over configured and environment
/// keys, so this is the kind of credential a provider uses unless the caller
/// passed an explicit API key. `None` means the credential came from another
/// source, whose kind the store does not record.
pub(crate) fn stored_credential_type(provider_id: &str) -> Result<Option<String>> {
    let kind = stored_credential_type_in(
        &vanora_auth_path()?,
        &legacy_vanora_auth_path()?,
        provider_id,
    )?;
    Ok(kind.filter(|kind| provider_id != super::vanora_api::ID || kind != "oauth"))
}

fn stored_credential_type_in(
    current_path: &Path,
    legacy_path: &Path,
    provider_id: &str,
) -> Result<Option<String>> {
    Ok(stored_credentials_in(current_path, legacy_path)?
        .get(provider_id)
        .and_then(|credential| credential.get("type"))
        .and_then(Value::as_str)
        .map(str::to_owned))
}

/// Replace one provider's credential under the auth-file lock, preserving the
/// other entries and only publishing the complete file through an atomic rename.
pub(crate) async fn store_provider_credential_at(
    path: &Path,
    provider_id: &str,
    mut credential: Value,
) -> Result<()> {
    let parent = path.parent().context("auth file has no parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create credential directory {}", parent.display()))?;
    let _lock = AuthFileLock::acquire(path).await?;
    let mut data = read_auth_data(path)?.unwrap_or_else(|| Value::Object(Map::new()));
    let credentials = data
        .as_object_mut()
        .with_context(|| format!("credentials at {} must be a JSON object", path.display()))?;
    if provider_id == super::vanora_api::ID {
        device_key::retain_for_same_account(credentials.get(provider_id), &mut credential);
    }
    credentials.insert(provider_id.to_owned(), credential);
    write_auth_data_atomically(path, &data)
}

fn vault_dir_for_auth_path(path: &Path) -> PathBuf {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if path.file_name().and_then(|name| name.to_str()) == Some("auth.json")
        && parent.file_name().and_then(|name| name.to_str()) == Some("agent")
        && let Some(root) = parent.parent().filter(|root| !root.as_os_str().is_empty())
    {
        return root.to_path_buf();
    }
    parent.to_path_buf()
}

fn transform_auth_secrets(vault_dir: &Path, data: &mut Value, encrypt: bool) -> Result<()> {
    let Some(credentials) = data.as_object_mut() else {
        return Ok(());
    };
    for (provider_id, entry) in credentials.iter_mut() {
        let Some(object) = entry.as_object_mut() else {
            continue;
        };
        for field in ["key", "access", "refresh"] {
            if let Some(raw) = object.get(field).and_then(Value::as_str).map(str::to_owned) {
                let aad = format!("vanora:auth:v1:{provider_id}:{field}");
                let transformed = if encrypt {
                    crate::secret_vault::encrypt_string_if_available(vault_dir, &aad, &raw)?
                } else {
                    crate::secret_vault::decrypt_string_if_encrypted(vault_dir, &aad, &raw)?
                };
                if transformed != raw {
                    object.insert(field.to_owned(), Value::String(transformed));
                }
            }
        }
        if let Some(device_key) = object
            .get_mut("accountDeviceKey")
            .and_then(Value::as_object_mut)
            && let Some(raw) = device_key
                .get("key")
                .and_then(Value::as_str)
                .map(str::to_owned)
        {
            let aad = format!("vanora:auth:v1:{provider_id}:accountDeviceKey:key");
            let transformed = if encrypt {
                crate::secret_vault::encrypt_string_if_available(vault_dir, &aad, &raw)?
            } else {
                crate::secret_vault::decrypt_string_if_encrypted(vault_dir, &aad, &raw)?
            };
            if transformed != raw {
                device_key.insert("key".to_owned(), Value::String(transformed));
            }
        }
    }
    Ok(())
}

fn read_raw_auth_data(path: &Path) -> Result<Option<Value>> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("read credentials at {}", path.display()));
        }
    };
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
    let data: Value = serde_json::from_str(contents)
        .with_context(|| format!("parse credentials at {}", path.display()))?;
    Ok(Some(data))
}

fn read_auth_data(path: &Path) -> Result<Option<Value>> {
    let Some(mut data) = read_raw_auth_data(path)? else {
        return Ok(None);
    };
    let vault_dir = vault_dir_for_auth_path(path);
    transform_auth_secrets(&vault_dir, &mut data, false)
        .with_context(|| format!("unlock credentials at {}", path.display()))?;
    Ok(Some(data))
}

/// Held by each refresh from its request until the answer is saved.
static REFRESHES_UNDER_WAY: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Wait until every refresh that is under way has saved its answer, and hold off new ones for as
/// long as the returned guard lives.
///
/// A provider that rotates refresh tokens has invalidated the stored one by the time it answers.
/// A process that ends in between signs the user out, so it calls this first and keeps the guard
/// until its runtime is gone.
pub async fn finish_credential_refreshes() -> tokio::sync::RwLockWriteGuard<'static, ()> {
    REFRESHES_UNDER_WAY.write().await
}

/// Refresh a stored OAuth credential in a task of its own and return the new access token.
///
/// A provider that rotates refresh tokens has already invalidated the stored one when it answers.
/// The caller can stop waiting at any moment, for example because its turn was cancelled, so the
/// task goes on holding the file lock until the answer is saved.
async fn refresh_provider_credential(
    source_path: &Path,
    target_path: &Path,
    provider_id: &str,
    observed_refresh_token: &str,
    observed_client_id: Option<&str>,
    radius_gateway: Option<&str>,
) -> Result<String> {
    let source_path = source_path.to_owned();
    let target_path = target_path.to_owned();
    let provider_id = provider_id.to_owned();
    let observed_refresh_token = observed_refresh_token.to_owned();
    let observed_client_id = observed_client_id.map(str::to_owned);
    let radius_gateway = radius_gateway.map(str::to_owned);
    tokio::spawn(async move {
        refresh_and_save_credential(
            &source_path,
            &target_path,
            &provider_id,
            &observed_refresh_token,
            observed_client_id.as_deref(),
            radius_gateway.as_deref(),
        )
        .await
    })
    .await
    .context("OAuth token refresh task failed")?
}

async fn refresh_and_save_credential(
    source_path: &Path,
    target_path: &Path,
    provider_id: &str,
    observed_refresh_token: &str,
    observed_client_id: Option<&str>,
    radius_gateway: Option<&str>,
) -> Result<String> {
    let parent = target_path
        .parent()
        .context("auth file has no parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create credential directory {}", parent.display()))?;
    let _lock = AuthFileLock::acquire(target_path).await?;

    // Another Vanora process may have refreshed into the target while this one
    // waited for the lock. Prefer that token over rotating the same credential,
    // but never overwrite a credential that changed type or lineage or return an
    // already-expired access just because its refresh token changed.
    let mut target_data = read_auth_data(target_path)?.unwrap_or_else(|| Value::Object(Map::new()));
    if let Some(existing_value) = target_data.get(provider_id) {
        let existing = existing_value.as_object().with_context(|| {
            format!("credential for provider {provider_id:?} changed during OAuth refresh")
        })?;
        if existing.get("type").and_then(Value::as_str) != Some("oauth") {
            if provider_id == super::vanora_api::ID {
                bail!("Vanora account changed during OAuth refresh");
            }
            bail!("credential for provider {provider_id:?} changed during OAuth refresh");
        }
        let existing_access = existing.get("access").and_then(Value::as_str).unwrap_or("");
        let existing_refresh = existing
            .get("refresh")
            .and_then(Value::as_str)
            .unwrap_or("");
        let existing_expires = existing
            .get("expires")
            .and_then(Value::as_u64)
            .map(u128::from);
        let existing_client_id = existing.get("clientId").and_then(Value::as_str);
        let replaced = existing_refresh != observed_refresh_token
            || observed_client_id.is_some_and(|observed| existing_client_id != Some(observed));
        let now = now_millis()?;
        if !existing_access.is_empty() {
            let not_expired = existing_expires.is_some_and(|expires| expires > now);
            let outside_window = existing_expires.is_some_and(|expires| {
                expires > now.saturating_add(oauth_refresh_window_ms(provider_id))
            });
            if (replaced && not_expired) || (!replaced && outside_window) {
                return Ok(existing_access.to_owned());
            }
        }
        if replaced {
            bail!("credential for provider {provider_id:?} changed during OAuth refresh");
        }
    }

    let source_data = read_auth_data(source_path)?
        .with_context(|| format!("credentials disappeared at {}", source_path.display()))?;
    let mut credential = source_data
        .get(provider_id)
        .and_then(Value::as_object)
        .cloned()
        .with_context(|| {
            format!("credential for provider {provider_id:?} must be a JSON object")
        })?;
    let current_access = credential
        .get("access")
        .and_then(Value::as_str)
        .filter(|access| !access.is_empty())
        .with_context(|| {
            format!("OAuth credential for provider {provider_id:?} has no access token")
        })?;
    let current_refresh = credential
        .get("refresh")
        .and_then(Value::as_str)
        .filter(|refresh| !refresh.is_empty())
        .with_context(|| {
            format!("OAuth credential for provider {provider_id:?} has no refresh token")
        })?;
    let expires = credential
        .get("expires")
        .and_then(Value::as_u64)
        .with_context(|| {
            format!("OAuth credential for provider {provider_id:?} has invalid expiry")
        })? as u128;
    let now = now_millis()?;
    let current_client_id = credential
        .get("clientId")
        .and_then(Value::as_str)
        .filter(|client_id| !client_id.trim().is_empty());
    let replaced_source = current_refresh != observed_refresh_token
        || observed_client_id.is_some_and(|observed| current_client_id != Some(observed));
    if replaced_source {
        if expires > now {
            return Ok(current_access.to_owned());
        }
        bail!("credential for provider {provider_id:?} changed during OAuth refresh");
    }
    if expires > now.saturating_add(oauth_refresh_window_ms(provider_id)) {
        return Ok(current_access.to_owned());
    }

    let _under_way = REFRESHES_UNDER_WAY.read().await;
    let refreshed = tokio::time::timeout(
        TOKEN_REQUEST_TIMEOUT,
        request_provider_refresh(provider_id, current_refresh, &credential, radius_gateway),
    )
    .await
    .context("OAuth token refresh exceeded the 15-second refresh timeout")??;
    let access = refreshed.access.clone();
    apply_refreshed_token(&mut credential, refreshed);
    let mut credential = Value::Object(credential);
    if provider_id == super::vanora_api::ID {
        device_key::retain_for_same_account(source_data.get(provider_id), &mut credential);
    }
    let credentials = target_data
        .as_object_mut()
        .context("credential store must be a JSON object")?;
    credentials.insert(provider_id.to_owned(), credential);
    write_auth_data_atomically(target_path, &target_data)?;
    Ok(access)
}

async fn request_provider_refresh(
    provider_id: &str,
    refresh_token: &str,
    credential: &Map<String, Value>,
    radius_gateway: Option<&str>,
) -> Result<RefreshedToken> {
    match provider_id {
        "anthropic" => anthropic::request_refresh(refresh_token).await,
        "github-copilot" => github_copilot::request_refresh(refresh_token, credential).await,
        "kimi-coding" => kimi_coding::request_refresh(refresh_token).await,
        "meta" => meta::request_refresh(refresh_token).await,
        "openai" => {
            let client_id = credential
                .get("clientId")
                .and_then(Value::as_str)
                .filter(|client_id| !client_id.trim().is_empty())
                .context("OpenAI OAuth credential has no issued client ID")?;
            let refreshed = openai_chatgpt::request_refresh(refresh_token, client_id).await?;
            let mut token =
                RefreshedToken::new(refreshed.access, refreshed.refresh, refreshed.expires);
            token
                .fields
                .insert("clientId".to_owned(), Value::String(client_id.to_owned()));
            token.fields.insert(
                "scopes".to_owned(),
                Value::Array(refreshed.scopes.into_iter().map(Value::String).collect()),
            );
            Ok(token)
        }
        "openai-codex" => {
            let refreshed = request_codex_token_refresh(refresh_token).await?;
            let account_id = super::openai_codex::extract_account_id(&refreshed.access)?;
            // A refresh response that omits a new refresh token keeps the one used for the request.
            let mut token = RefreshedToken::new(
                refreshed.access,
                refreshed
                    .refresh
                    .unwrap_or_else(|| refresh_token.to_owned()),
                refreshed.expires,
            );
            token
                .fields
                .insert("accountId".to_owned(), Value::String(account_id));
            Ok(token)
        }
        "radius" => radius::request_refresh(refresh_token, radius_gateway).await,
        super::vanora_api::ID => refresh_vanora_token(refresh_token).await,
        "xai" => xai::request_refresh(refresh_token).await,
        other => bail!("OAuth credential for provider {other:?} has no refresh adapter"),
    }
}

async fn refresh_vanora_token(refresh_token: &str) -> Result<RefreshedToken> {
    use super::vanora_api::TokenResponse;

    let token_url = super::vanora_api::token_url();
    let client_id = super::vanora_api::client_id();
    let response = super::http_client::shared_provider_client()?
        .post(token_url)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id.as_str()),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .context("refresh Vanora OAuth token")?;
    let status = response.status();
    if !status.is_success() {
        bail!("Vanora OAuth refresh failed ({status}); sign in again with /login vanora");
    }
    let token: TokenResponse = response.json().await.context("decode Vanora OAuth token")?;
    let expires = token.expiry_ms()?;
    Ok(match token.refresh_token {
        Some(refresh) => RefreshedToken::new(token.access_token, refresh, expires),
        None => RefreshedToken::retaining_refresh(token.access_token, expires),
    })
}

pub(super) async fn live_vanora_token(session_id: &str) -> Result<Option<String>> {
    use super::vanora_api::{ID, oauth_session_id};

    let Some(location) = auth_location_for(ID)? else {
        return Ok(None);
    };
    let same_session = location
        .data
        .get(ID)
        .and_then(|credential| credential.get("access"))
        .and_then(Value::as_str)
        .and_then(oauth_session_id)
        .is_some_and(|current| current == session_id);
    if !same_session {
        return Ok(None);
    }
    // The credential may have changed while the refresh lock was held.
    Ok(resolve_pi_credential_token(ID)
        .await?
        .filter(|token| oauth_session_id(token).is_some_and(|current| current == session_id)))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_anthropic_federation_token(
    client: &Client,
    base_url: &str,
    federation_rule_id: &str,
    organization_id: &str,
    service_account_id: Option<&str>,
    workspace_id: Option<&str>,
    identity_token_file: &str,
    user_agent: &str,
    transport: Option<Arc<dyn crate::runtime::ProviderTransport>>,
    timeout: Duration,
    signal: Option<&crate::runtime::CancellationToken>,
) -> Result<(String, String)> {
    anthropic::resolve_federated_token(
        client,
        base_url,
        federation_rule_id,
        organization_id,
        service_account_id,
        workspace_id,
        identity_token_file,
        user_agent,
        transport,
        timeout,
        signal,
    )
    .await
}

pub(super) async fn invalidate_anthropic_federation_token(key: &str) {
    anthropic::invalidate_federated_token(key).await;
}

fn apply_refreshed_token(credential: &mut Map<String, Value>, refreshed: RefreshedToken) {
    let refresh = refreshed.refresh.or_else(|| {
        credential
            .get("refresh")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    credential.clear();
    credential.insert("type".to_owned(), Value::String("oauth".to_owned()));
    credential.insert("access".to_owned(), Value::String(refreshed.access));
    if let Some(refresh) = refresh {
        credential.insert("refresh".to_owned(), Value::String(refresh));
    }
    credential.insert("expires".to_owned(), Value::from(refreshed.expires));
    credential.extend(refreshed.fields);
    for field in refreshed.remove_fields {
        credential.remove(&field);
    }
}

fn write_auth_data_atomically(path: &Path, data: &Value) -> Result<()> {
    let mut disk_data = data.clone();
    let vault_dir = vault_dir_for_auth_path(path);
    transform_auth_secrets(&vault_dir, &mut disk_data, true)
        .with_context(|| format!("encrypt credentials for {}", path.display()))?;
    write_raw_auth_data_atomically(path, &disk_data)
}

fn write_raw_auth_data_atomically(path: &Path, data: &Value) -> Result<()> {
    let serialized = serde_json::to_vec_pretty(data).context("serialize refreshed credentials")?;
    let parent = path.parent().context("auth file has no parent directory")?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("auth file has an invalid file name")?;
    let mut file = None;
    let mut temporary_path = PathBuf::new();
    for _ in 0..16 {
        let sequence = AUTH_TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        temporary_path = parent.join(format!(
            ".{file_name}.vanora-{}-{sequence}.tmp",
            std::process::id()
        ));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temporary_path) {
            Ok(created) => {
                file = Some(created);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "create temporary credentials at {}",
                        temporary_path.display()
                    )
                });
            }
        }
    }
    let mut file = file.context("could not allocate a temporary credentials file")?;
    let write_result = file
        .write_all(&serialized)
        .and_then(|()| file.sync_all())
        .with_context(|| {
            format!(
                "write refreshed credentials at {}",
                temporary_path.display()
            )
        });
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary_path);
        return Err(error);
    }
    if let Err(error) = crate::file_replace::rename(&temporary_path, path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error).with_context(|| format!("replace credentials at {}", path.display()));
    }
    #[cfg(unix)]
    fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("sync credentials directory {}", parent.display()))?;
    Ok(())
}

pub(super) struct RefreshedToken {
    pub(super) access: String,
    pub(super) refresh: Option<String>,
    pub(super) expires: u64,
    pub(super) fields: Map<String, Value>,
    /// Provider-specific credential fields that the provider would omit after refresh.
    pub(super) remove_fields: Vec<String>,
}

impl RefreshedToken {
    pub(super) fn new(access: String, refresh: impl Into<Option<String>>, expires: u64) -> Self {
        Self {
            access,
            refresh: refresh.into(),
            expires,
            fields: Map::new(),
            remove_fields: Vec::new(),
        }
    }

    pub(super) fn retaining_refresh(access: String, expires: u64) -> Self {
        Self {
            access,
            refresh: None,
            expires,
            fields: Map::new(),
            remove_fields: Vec::new(),
        }
    }
}

/// The new refresh token in a provider's answer. An answer may leave it out, and then the token
/// used for the request stays valid. A value that is present but unusable is an error, because
/// the provider may have replaced the old token.
fn rotated_refresh_token(payload: &Value) -> Result<Option<String>> {
    match payload.get("refresh_token") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .filter(|token| !token.trim().is_empty())
            .map(|token| Some(token.to_owned()))
            .context("OAuth refresh response has an invalid refresh token"),
    }
}

async fn request_codex_token_refresh(refresh_token: &str) -> Result<RefreshedToken> {
    let token_url = endpoints::openai_codex_oauth_token_url();
    let client_id = endpoints::openai_codex_client_id();
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(TOKEN_REQUEST_TIMEOUT)
        .build()
        .context("create HTTP client for Codex token refresh")?;
    let response = client
        .post(token_url)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id.as_str()),
        ])
        .send()
        .await
        .context("request Codex OAuth token refresh")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let detail = if body.is_empty() {
            status
                .canonical_reason()
                .unwrap_or(status.as_str())
                .to_owned()
        } else {
            body
        };
        bail!("OpenAI Codex token refresh failed ({status}): {detail}");
    }
    let payload: Value = response
        .json()
        .await
        .context("parse Codex OAuth token refresh response")?;
    let access = payload
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("Codex OAuth refresh response has no access token")?;
    let refresh = rotated_refresh_token(&payload)?;
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("Codex OAuth refresh response has invalid expiry")?;
    let expires = now_millis()?
        .saturating_add((expires_in * 1000.0).round() as u128)
        .try_into()
        .context("Codex OAuth refresh expiry is out of range")?;
    Ok(RefreshedToken::new(access.to_owned(), refresh, expires))
}

pub(super) fn now_millis() -> Result<u128> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("read system clock for OAuth credential")?
        .as_millis())
}

struct AuthFileLock {
    path: PathBuf,
}

impl AuthFileLock {
    async fn acquire(auth_path: &Path) -> Result<Self> {
        let mut lock_name = auth_path.as_os_str().to_owned();
        lock_name.push(".lock");
        let path = PathBuf::from(lock_name);
        let deadline = Instant::now() + AUTH_LOCK_WAIT_LIMIT;

        loop {
            let denied = match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if lock_is_stale(&path) {
                        match fs::remove_dir_all(&path) {
                            Ok(()) => continue,
                            Err(remove_error)
                                if remove_error.kind() == std::io::ErrorKind::NotFound =>
                            {
                                continue;
                            }
                            Err(remove_error) if may_be_a_lock_in_removal(&remove_error) => {
                                Some(remove_error)
                            }
                            Err(remove_error) => {
                                return Err(remove_error).with_context(|| {
                                    format!("remove stale credential lock at {}", path.display())
                                });
                            }
                        }
                    } else {
                        None
                    }
                }
                Err(error) if may_be_a_lock_in_removal(&error) => Some(error),
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("acquire credential lock at {}", path.display()));
                }
            };
            if Instant::now() >= deadline {
                // Access that is still denied after the whole wait is a real permission problem.
                if let Some(error) = denied {
                    return Err(error)
                        .with_context(|| format!("acquire credential lock at {}", path.display()));
                }
                bail!(
                    "timed out waiting for credential lock at {}",
                    path.display()
                );
            }
            sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Windows denies access to the name of a lock folder that another process has just removed,
/// until the last handle to it is closed.
fn may_be_a_lock_in_removal(error: &std::io::Error) -> bool {
    cfg!(windows) && error.kind() == std::io::ErrorKind::PermissionDenied
}

impl Drop for AuthFileLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.path);
    }
}

fn lock_is_stale(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    metadata
        .modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age > AUTH_LOCK_STALE_AFTER)
}

fn vanora_auth_path() -> Result<PathBuf> {
    if let Some(agent_dir) = crate::runtime::explicit_agent_dir() {
        return Ok(agent_dir.join("auth.json"));
    }
    Ok(vanora_auth_path_for(&auth_home()?))
}

fn legacy_vanora_auth_path() -> Result<PathBuf> {
    if let Some(agent_dir) = crate::runtime::explicit_agent_dir() {
        return Ok(agent_dir.join("agent").join("auth.json"));
    }
    Ok(legacy_vanora_auth_path_for(&auth_home()?))
}

fn vanora_auth_path_for(home: &Path) -> PathBuf {
    home.join(".vanora").join("auth.json")
}

fn legacy_vanora_auth_path_for(home: &Path) -> PathBuf {
    home.join(".vanora").join("agent").join("auth.json")
}

fn auth_home() -> Result<PathBuf> {
    home_directory()
        .map(PathBuf::from)
        .context("cannot locate the home directory for Vanora credentials")
}

fn expand_home(path: PathBuf) -> PathBuf {
    let Some(path_text) = path.to_str() else {
        return path;
    };
    if path_text == "~" {
        return home_directory().map_or(path.clone(), PathBuf::from);
    }
    if let Some(suffix) = path_text.strip_prefix("~/") {
        return home_directory().map_or(path.clone(), |home| PathBuf::from(home).join(suffix));
    }
    path
}

fn home_directory() -> Option<String> {
    env::var("HOME")
        .ok()
        .or_else(|| env::var("USERPROFILE").ok())
}

async fn resolve_config_value(
    key: &str,
    scoped_env: Option<&Value>,
    env_override: Option<&ProviderEnv>,
) -> Result<Option<String>> {
    if let Some(command) = key.strip_prefix('!') {
        return Ok(execute_default_shell_command(command).await.ok().flatten());
    }
    let scoped_env = scoped_env.and_then(Value::as_object);
    let mut result = String::with_capacity(key.len());
    let bytes = key.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'$' {
            let next = key[index..]
                .chars()
                .next()
                .expect("index is on a UTF-8 boundary");
            result.push(next);
            index += next.len_utf8();
            continue;
        }

        let Some(next) = bytes.get(index + 1).copied() else {
            result.push('$');
            break;
        };
        if matches!(next, b'$' | b'!') {
            result.push(next as char);
            index += 2;
            continue;
        }

        let (name_start, name_end, end_index) = if next == b'{' {
            let relative_end = key[index + 2..].find('}');
            let Some(relative_end) = relative_end else {
                result.push('$');
                index += 1;
                continue;
            };
            let name_start = index + 2;
            let name_end = name_start + relative_end;
            (name_start, name_end, name_end + 1)
        } else if is_env_name_start(next) {
            let mut end = index + 1;
            while bytes.get(end).copied().is_some_and(is_env_name_continue) {
                end += 1;
            }
            (index + 1, end, end)
        } else {
            result.push('$');
            index += 1;
            continue;
        };

        let name = &key[name_start..name_end];
        if !valid_env_name(name) {
            result.push_str(&key[index..end_index]);
            index = end_index;
            continue;
        }
        let value = env_override
            .and_then(|values| values.get(name))
            .cloned()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                scoped_env
                    .and_then(|values| values.get(name))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .filter(|value| !value.is_empty())
            })
            .or_else(|| env::var(name).ok().filter(|value| !value.is_empty()));
        let Some(value) = value else {
            return Ok(None);
        };
        result.push_str(&value);
        index = end_index;
    }
    Ok(Some(result))
}

/// How a shell for a `!command` value gets the command text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CommandInput {
    /// As its last argument.
    #[cfg_attr(windows, allow(dead_code))]
    Argument,
    /// On standard input.
    #[cfg_attr(not(windows), allow(dead_code))]
    StandardInput,
    /// Already in the arguments or environment the shell was built with.
    #[cfg_attr(not(windows), allow(dead_code))]
    Prepared,
}

async fn execute_default_shell_command(command: &str) -> std::io::Result<Option<String>> {
    #[cfg(windows)]
    {
        if let Some((mut shell, input)) = configured_windows_bash(command) {
            match execute_shell_command(&mut shell, command, input).await {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                result => return result,
            }
        }

        let mut shell = default_windows_shell(command);
        execute_shell_command(&mut shell, command, CommandInput::Prepared).await
    }
    #[cfg(not(windows))]
    {
        // Termux installs sh under its package prefix, which is already on PATH.
        let mut shell = Command::new(if cfg!(target_os = "android") {
            "sh"
        } else {
            "/bin/sh"
        });
        shell.arg("-c");
        execute_shell_command(&mut shell, command, CommandInput::Argument).await
    }
}

async fn execute_shell_command(
    shell: &mut Command,
    command: &str,
    input: CommandInput,
) -> std::io::Result<Option<String>> {
    shell
        .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match input {
        CommandInput::Argument => {
            shell.arg(command);
        }
        CommandInput::StandardInput => {
            shell.stdin(Stdio::piped());
        }
        CommandInput::Prepared => {}
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        shell.as_std_mut().creation_flags(0x0800_0000);
    }

    let output = timeout(Duration::from_secs(10), async {
        let mut child = shell.spawn()?;
        if input == CommandInput::StandardInput
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin.write_all(command.as_bytes()).await?;
        }
        child.wait_with_output().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "shell command timed out"))??;
    if !output.status.success() {
        return Ok(None);
    }
    if output.stdout.len() > COMMAND_CONFIG_VALUE_MAX_OUTPUT_BYTES {
        return Ok(None);
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((!value.is_empty()).then_some(value))
}

/// The Windows bash that runs `command` for a `!command` value, found by the
/// same lookup as the tools' shell (`crate::runtime::tool_shell`), and how it gets the
/// command.
///
/// Git Bash rereads its command line with rules that halve backslash pairs,
/// so it gets the command in its environment, as the tools do. Unlike the
/// tools, these values also accept WSL's launchers, the legacy one and the
/// `WindowsApps` alias; Windows environment variables do not reach Linux, so
/// those get the command on standard input.
#[cfg(windows)]
fn configured_windows_bash(command: &str) -> Option<(Command, CommandInput)> {
    use crate::runtime::tool_shell::{
        is_wsl_bash_launcher, windows_bash_candidates, windows_bash_command,
    };

    let shell_path = windows_bash_candidates(|name| env::var_os(name))
        .into_iter()
        .find(|path| path.exists())?;
    if is_wsl_bash_launcher(&shell_path, env::var_os("SystemRoot").as_deref()) {
        let mut shell = Command::new(&shell_path);
        shell.arg("-s");
        return Some((shell, CommandInput::StandardInput));
    }
    Some((
        windows_bash_command(&shell_path, command),
        CommandInput::Prepared,
    ))
}

/// `cmd.exe` running `command`. cmd does not read the C runtime's escapes:
/// with `/s /c` it drops the first and last quote of the rest of its command
/// line and runs what is between them verbatim, so the command goes between
/// one pair of quotes as it is, where Rust's quoting would have turned each
/// `"` into `\"`.
#[cfg(windows)]
fn default_windows_shell(command: &str) -> Command {
    let shell = env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
    let mut shell = Command::new(shell);
    shell.raw_arg(format!("/d /s /c \"{command}\""));
    shell
}

fn is_env_name_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_env_name_continue(byte: u8) -> bool {
    is_env_name_start(byte) || byte.is_ascii_digit()
}

fn valid_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.first().copied().is_some_and(is_env_name_start)
        && bytes.iter().copied().all(is_env_name_continue)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
    };

    #[cfg(unix)]
    #[tokio::test]
    async fn configured_headers_follow_command_recovery_and_rotation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let key = dir.path().join("key");
        let path = dir.path().join("models.json");
        std::fs::write(&path, json!({"providers": {"local": {
            "api": "openai-completions", "baseUrl": "http://localhost",
            "models": [{"id": "test", "headers": {"X-Local": format!("!cat '{}'",key.display())}}]
        }}}).to_string())?;
        let provider = crate::runtime::ModelConfig::load(Some(path))?
            .provider_kind("local")?
            .unwrap();
        let resolve = || apply_configured_model_auth(&provider, "test", Default::default());
        assert!(resolve().await.is_err());
        for value in ["first", "rotated"] {
            std::fs::write(&key, value)?;
            let headers = resolve().await?.request_options.headers.unwrap();
            assert_eq!(headers["X-Local"].as_deref(), Some(value));
        }
        Ok(())
    }

    /// Git Bash gets `!command` values with their backslashes and quotes.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_bash_command_values_keep_backslashes_and_quotes() {
        if !matches!(
            configured_windows_bash(""),
            Some((_, CommandInput::Prepared))
        ) {
            return;
        }
        assert_eq!(
            execute_default_shell_command(r#"printf '%s' 'a\\b' "x\"y""#)
                .await
                .expect("run the Git Bash credential command")
                .as_deref(),
            Some(r#"a\\bx"y"#)
        );
    }

    /// cmd gets a `!command` value's quotes as they are, so a quoted path
    /// with a space names one file.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_cmd_command_values_keep_their_quotes() {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().join("with space");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("key.txt"), "secret-value").unwrap();
        let command = format!(r#"type "{}""#, folder.join("key.txt").display());
        let mut shell = default_windows_shell(&command);
        assert_eq!(
            execute_shell_command(&mut shell, &command, CommandInput::Prepared)
                .await
                .unwrap()
                .as_deref(),
            Some("secret-value")
        );
    }

    fn write(path: &Path, value: Value) {
        fs::create_dir_all(path.parent().expect("path parent")).unwrap();
        fs::write(path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    }

    #[test]
    fn auth_paths_are_under_the_vanora_home() {
        let home = Path::new("/home/example");
        assert_eq!(
            vanora_auth_path_for(home),
            home.join(".vanora").join("auth.json")
        );
        assert_eq!(
            legacy_vanora_auth_path_for(home),
            home.join(".vanora").join("agent").join("auth.json")
        );
    }

    #[test]
    fn current_credentials_win_and_legacy_is_a_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("auth.json");
        let legacy = directory.path().join("agent").join("auth.json");
        write(
            &legacy,
            json!({
                "alpha": {"type": "api_key", "key": "legacy"},
                "beta": {"type": "api_key", "key": "legacy"}
            }),
        );
        write(
            &current,
            json!({"alpha": {"type": "api_key", "key": "current"}}),
        );

        let alpha = auth_location_for_paths(&current, &legacy, "alpha")
            .unwrap()
            .expect("current credential");
        assert_eq!(alpha.path, current);
        assert_eq!(alpha.data["alpha"]["key"], json!("current"));

        let beta = auth_location_for_paths(&current, &legacy, "beta")
            .unwrap()
            .expect("legacy fallback");
        assert_eq!(beta.path, legacy);
        assert!(
            auth_location_for_paths(&current, &legacy, "gamma")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn remove_provider_credential_at_removes_only_the_named_entry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        write(
            &path,
            json!({
                "alpha": {"type": "api_key", "key": "alpha-key"},
                "beta": {"type": "oauth", "access": "beta-token", "expires": 1}
            }),
        );

        assert!(remove_provider_credential_at(&path, "alpha").unwrap());

        let remaining: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(remaining["beta"]["access"], json!("beta-token"));
        assert!(remaining.get("alpha").is_none());
    }

    #[tokio::test]
    async fn logout_removes_legacy_and_current_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("auth.json");
        let legacy = directory.path().join("agent").join("auth.json");
        write(
            &current,
            json!({"alpha": {"type": "api_key", "key": "current"}}),
        );
        write(
            &legacy,
            json!({
                "alpha": {"type": "api_key", "key": "legacy"},
                "beta": {"type": "api_key", "key": "other"}
            }),
        );
        assert!(
            remove_provider_credential_in(&current, &legacy, "alpha")
                .await
                .unwrap()
        );
        let merged = stored_credentials_in(&current, &legacy).unwrap();
        assert!(!merged.contains_key("alpha"));
        assert_eq!(merged["beta"]["key"], json!("other"));
        assert!(
            !remove_provider_credential_in(&current, &legacy, "alpha")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn check_provider_auth_accepts_expired_oauth_without_network_refresh() {
        let directory = tempfile::tempdir().unwrap();
        let current = directory.path().join("auth.json");
        let legacy = directory.path().join("agent").join("auth.json");
        let copilot_catalog = crate::runtime::model_catalog::chat_models("github-copilot");
        let expected_copilot_model = copilot_catalog[0].id.clone();
        write(
            &current,
            json!({
                "anthropic": {
                    "type": "oauth",
                    "access": "sk-ant-oat01-expired",
                    "refresh": "ant-refresh-1",
                    "expires": 1
                },
                "github-copilot": {
                    "type": "oauth",
                    "access": "tid=1;proxy-ep=proxy.business.githubcopilot.com",
                    "refresh": "ghu-refresh-1",
                    "expires": 1,
                    "availableModelIds": [expected_copilot_model]
                }
            }),
        );

        let snapshot = StoredAuthSnapshot::from_paths(&current, &legacy).unwrap();
        let anthropic = "anthropic".parse::<ProviderKind>().unwrap();
        let anthropic_auth =
            check_provider_auth_with_snapshot(anthropic, None, None, false, &snapshot)
                .await
                .expect("expired Anthropic OAuth checks locally without network refresh");
        assert!(anthropic_auth.configured);
        assert_eq!(anthropic_auth.api_key, "sk-ant-oat01-expired");
        assert_eq!(anthropic_auth.credential_type.as_deref(), Some("oauth"));

        let copilot = "github-copilot".parse::<ProviderKind>().unwrap();
        let copilot_auth =
            check_provider_auth_with_snapshot(copilot.clone(), None, None, false, &snapshot)
                .await
                .expect("expired Copilot OAuth checks locally without network refresh");
        assert!(copilot_auth.configured);
        assert_eq!(
            copilot_auth.base_url.as_deref(),
            Some("https://api.business.githubcopilot.com")
        );
        let copilot_models =
            super::super::configured_chat_models_for_provider(&copilot, &copilot_auth, None);
        assert!(
            !copilot_models.is_empty()
                && copilot_models
                    .iter()
                    .all(|model| model.id == expected_copilot_model),
            "availableModelIds filtering should be preserved during local check: {copilot_models:?}"
        );
    }

    const REFRESH_SUCCESS: &str = r#"{"access_token":"refreshed-access","refresh_token":"rotated-refresh","expires_in":3600}"#;

    /// Serves one token request unless shutdown wins, so a test can prove the
    /// refresh endpoint was never contacted after the credential was replaced.
    async fn serve_token_once(
        listener: TcpListener,
        status: u16,
        body: &'static str,
        shutdown: oneshot::Receiver<()>,
    ) -> Option<String> {
        tokio::select! {
            _ = shutdown => None,
            accepted = listener.accept() => {
                let (mut stream, _) = accepted.ok()?;
                let mut buffer = Vec::new();
                let mut chunk = [0_u8; 4096];
                let header_end = loop {
                    let count = stream.read(&mut chunk).await.ok()?;
                    if count == 0 {
                        return None;
                    }
                    buffer.extend_from_slice(&chunk[..count]);
                    if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                        break position;
                    }
                };
                let headers = String::from_utf8_lossy(&buffer[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let body_start = header_end + 4;
                while buffer.len() < body_start + content_length {
                    let count = stream.read(&mut chunk).await.ok()?;
                    if count == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..count]);
                }
                let request_body = buffer
                    .get(body_start..body_start + content_length)
                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                    .unwrap_or_default();
                let response = format!(
                    "HTTP/1.1 {status} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    if (200..300).contains(&status) { "OK" } else { "Error" },
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.ok()?;
                stream.shutdown().await.ok()?;
                Some(request_body)
            }
        }
    }

    #[tokio::test]
    async fn refresh_failure_leaves_stored_credential_untouched() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("auth.json");
        let original = json!({
            "radius": {
                "type": "oauth",
                "access": "old-access",
                "refresh": "old-refresh",
                "expires": 1
            }
        });
        write(&path, original.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let gateway = format!("http://{}", listener.local_addr()?);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = tokio::spawn(serve_token_once(
            listener,
            400,
            r#"{"error":"invalid_grant"}"#,
            shutdown_rx,
        ));

        let result = refresh_provider_credential(
            &path,
            &path,
            "radius",
            "old-refresh",
            None,
            Some(&gateway),
        )
        .await;
        let _ = shutdown_tx.send(());
        let request = server.await?;

        let error = result.expect_err("failed refresh must not return a token");
        assert!(error.to_string().contains("invalid_grant"), "{error:#}");
        assert!(request.is_some(), "the refresh endpoint must be called");
        assert_eq!(read_auth_data(&path)?.unwrap(), original);
        Ok(())
    }

    // Cancelling a turn drops its request, and the process can end at any time. The provider may
    // have replaced the refresh token by then, so its answer has to reach the file, and the next
    // caller must not refresh again.
    #[tokio::test]
    async fn a_refresh_is_saved_after_its_caller_stopped_waiting() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("auth.json");
        write(
            &path,
            json!({"radius": {
                "type": "oauth", "access": "old-access", "refresh": "old-refresh", "expires": 1
            }}),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let gateway = format!("http://{}", listener.local_addr()?);
        let refresh = || {
            refresh_provider_credential(&path, &path, "radius", "old-refresh", None, Some(&gateway))
        };

        let (mut stream, _) = tokio::select! {
            result = refresh() => panic!("the provider has not answered yet: {result:?}"),
            accepted = listener.accept() => accepted?,
        };
        let mut request = Vec::new();
        let mut chunk = [0_u8; 1024];
        while !String::from_utf8_lossy(&request).contains("refresh_token=old-refresh") {
            let count = stream.read(&mut chunk).await?;
            assert!(count > 0, "the refresh ended together with its caller");
            request.extend_from_slice(&chunk[..count]);
        }
        // A process that ends now waits for the answer.
        let mut finished = std::pin::pin!(finish_credential_refreshes());
        assert!(futures_util::poll!(&mut finished).is_pending());
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{REFRESH_SUCCESS}",
            REFRESH_SUCCESS.len()
        );
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await?;
        drop(finished.await);
        let stored = read_auth_data(&path)?.unwrap();
        assert_eq!(stored["radius"]["refresh"], "rotated-refresh");

        // Nobody answers a second request.
        assert_eq!(refresh().await?, "refreshed-access");
        Ok(())
    }

    #[tokio::test]
    async fn an_answer_without_a_refresh_token_keeps_the_stored_one() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("auth.json");
        write(
            &path,
            json!({"radius": {
                "type": "oauth", "access": "old-access", "refresh": "old-refresh", "expires": 1
            }}),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let gateway = format!("http://{}", listener.local_addr()?);
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = tokio::spawn(serve_token_once(
            listener,
            200,
            r#"{"access_token":"refreshed-access","expires_in":3600}"#,
            shutdown_rx,
        ));

        let access = refresh_provider_credential(
            &path,
            &path,
            "radius",
            "old-refresh",
            None,
            Some(&gateway),
        )
        .await?;
        server.await?;

        assert_eq!(access, "refreshed-access");
        let stored = read_auth_data(&path)?.unwrap();
        assert_eq!(stored["radius"]["access"], "refreshed-access");
        assert_eq!(stored["radius"]["refresh"], "old-refresh");
        Ok(())
    }

    #[tokio::test]
    async fn replaced_api_key_credential_is_not_overwritten_while_waiting_for_lock() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("agent/auth.json");
        let target = directory.path().join("auth.json");
        write(
            &source,
            json!({
                "radius": {
                    "type": "oauth",
                    "access": "old-access",
                    "refresh": "old-refresh",
                    "expires": 1
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let gateway = format!("http://{}", listener.local_addr()?);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = tokio::spawn(serve_token_once(
            listener,
            200,
            REFRESH_SUCCESS,
            shutdown_rx,
        ));
        let lock = AuthFileLock::acquire(&target).await?;
        let source_for_task = source.clone();
        let target_for_task = target.clone();
        let gateway_for_task = gateway.clone();
        let task = tokio::spawn(async move {
            refresh_provider_credential(
                &source_for_task,
                &target_for_task,
                "radius",
                "old-refresh",
                None,
                Some(&gateway_for_task),
            )
            .await
        });
        let replacement = json!({"radius": {"type": "api_key", "key": "replacement-key"}});
        write(&target, replacement.clone());
        drop(lock);

        let result = task.await?;
        let _ = shutdown_tx.send(());
        let request = server.await?;

        assert!(
            result.is_err(),
            "a replaced API-key credential must not be overwritten: {result:?}"
        );
        assert!(request.is_none(), "must not refresh after replacement");
        assert_eq!(read_auth_data(&target)?.unwrap(), replacement);
        Ok(())
    }

    #[tokio::test]
    async fn expired_replacement_is_not_returned_after_refresh_token_changed() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("agent/auth.json");
        let target = directory.path().join("auth.json");
        write(
            &source,
            json!({
                "radius": {
                    "type": "oauth",
                    "access": "old-access",
                    "refresh": "old-refresh",
                    "expires": 1
                }
            }),
        );
        let replacement = json!({
            "radius": {
                "type": "oauth",
                "access": "expired-replacement-access",
                "refresh": "new-refresh",
                "expires": 1
            }
        });
        write(&target, replacement.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let gateway = format!("http://{}", listener.local_addr()?);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = tokio::spawn(serve_token_once(
            listener,
            200,
            REFRESH_SUCCESS,
            shutdown_rx,
        ));

        let result = refresh_provider_credential(
            &source,
            &target,
            "radius",
            "old-refresh",
            None,
            Some(&gateway),
        )
        .await;
        let _ = shutdown_tx.send(());
        let request = server.await?;

        assert!(
            result.is_err(),
            "expired replacement access must not be returned: {result:?}"
        );
        assert!(request.is_none(), "must not refresh after replacement");
        assert_eq!(read_auth_data(&target)?.unwrap(), replacement);
        Ok(())
    }

    #[tokio::test]
    async fn envelope_encryption_upgrades_auth_secrets_on_write_and_allows_locked_logout()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("auth.json");
        let legacy = directory.path().join("agent/auth.json");

        // Legacy plaintext credentials remain readable even after a vault key becomes active.
        write(
            &legacy,
            json!({
                "openai": {"type": "api_key", "key": "sk-legacy-plain"}
            }),
        );
        let _vault = crate::secret_vault::set_test_vault_key(directory.path(), Some([0x5Au8; 32]));
        let snapshot = StoredAuthSnapshot::from_paths(&path, &legacy)?;
        assert_eq!(
            snapshot.location_for("openai").unwrap().data["openai"]["key"],
            json!("sk-legacy-plain")
        );

        // Storing a credential encrypts secret fields on disk while keeping metadata cleartext.
        use base64::Engine as _;
        let device_key = base64::engine::general_purpose::STANDARD.encode([0x33u8; 32]);
        store_provider_credential_at(
            &path,
            "vanora",
            json!({
                "type": "oauth",
                "access": "vanora-access-secret",
                "refresh": "vanora-refresh-secret",
                "expires": 99_999_999_999_u64,
                "accountDeviceKey": {
                    "subject": "user-42",
                    "key": device_key
                }
            }),
        )
        .await?;
        store_provider_credential_at(
            &path,
            "anthropic",
            json!({"type": "api_key", "key": "sk-ant-secret"}),
        )
        .await?;

        let raw_text = fs::read_to_string(&path)?;
        assert!(!raw_text.contains("vanora-access-secret"));
        assert!(!raw_text.contains("vanora-refresh-secret"));
        assert!(!raw_text.contains("sk-ant-secret"));
        assert!(!raw_text.contains(&device_key));
        let on_disk: Value = serde_json::from_str(&raw_text)?;
        assert_eq!(on_disk["vanora"]["type"], json!("oauth"));
        assert_eq!(on_disk["vanora"]["expires"], json!(99_999_999_999_u64));
        assert_eq!(
            on_disk["vanora"]["accountDeviceKey"]["subject"],
            json!("user-42")
        );
        assert!(crate::secret_vault::is_encrypted(
            on_disk["vanora"]["access"].as_str().unwrap()
        ));
        assert!(crate::secret_vault::is_encrypted(
            on_disk["vanora"]["refresh"].as_str().unwrap()
        ));
        assert!(crate::secret_vault::is_encrypted(
            on_disk["vanora"]["accountDeviceKey"]["key"]
                .as_str()
                .unwrap()
        ));
        assert!(crate::secret_vault::is_encrypted(
            on_disk["anthropic"]["key"].as_str().unwrap()
        ));

        // Reading back through auth resolution transparently decrypts every secret field.
        let decrypted = read_auth_data(&path)?.unwrap();
        assert_eq!(decrypted["vanora"]["access"], json!("vanora-access-secret"));
        assert_eq!(
            decrypted["vanora"]["refresh"],
            json!("vanora-refresh-secret")
        );
        assert_eq!(
            decrypted["vanora"]["accountDeviceKey"]["key"],
            json!(device_key)
        );
        assert_eq!(decrypted["anthropic"]["key"], json!("sk-ant-secret"));

        // Swapping ciphertext between providers fails AAD verification.
        let mut tampered = on_disk.clone();
        tampered["anthropic"]["key"] = on_disk["vanora"]["access"].clone();
        let tampered_path = directory.path().join("tampered-auth.json");
        write(&tampered_path, tampered);
        assert!(read_auth_data(&tampered_path).is_err());

        // Logout still removes an entry even when the vault is locked.
        let _locked = crate::secret_vault::set_test_vault_key(directory.path(), None);
        assert!(read_auth_data(&path).is_err());
        assert!(remove_provider_credential_at(&path, "anthropic")?);
        let remaining_raw: Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
        assert!(remaining_raw.get("anthropic").is_none());
        assert!(remaining_raw.get("vanora").is_some());
        Ok(())
    }
}
