//! Interactive provider login compatible with Pi's `auth.json`.
//!
//! API-key and OAuth credentials are written to the same file, with the same
//! lock, as Pi's own login flow. OAuth support covers Pi's browser-PKCE,
//! manual-code, and device-code methods for every built-in provider that
//! declares one.

mod anthropic;
mod github_copilot;
mod kimi_coding;
mod meta;
mod openai_chatgpt;
mod openai_codex;
mod openrouter;
mod radius;
mod support;
mod vanora_api;
mod xai;

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::runtime::{CancellationToken, ModelConfig, ModelRecord, ProviderKind, all_providers};

use super::credentials;
pub(crate) use super::credentials::device_key::device_login;

// `/logout` reads and removes the same auth.json entries this module writes.
pub use super::credentials::{
    authenticated_provider_ids,
    device_key::{account_device_key, ensure_account_device_key},
    remove_provider_credential,
};

type PromptFuture = Pin<Box<dyn Future<Output = Result<String>> + Send>>;
type PromptHandler = Arc<dyn Fn(LoginPrompt) -> PromptFuture + Send + Sync>;
type NoticeHandler = Arc<dyn Fn(LoginNotice) + Send + Sync>;

const OAUTH_PROVIDERS: &[(&str, bool, Option<&str>)] = &[
    ("anthropic", true, None),
    ("github-copilot", true, None),
    ("kimi-coding", true, Some("Sign in with Kimi Code")),
    ("meta", true, Some("Sign in with Meta")),
    ("openai", true, Some("Sign in with ChatGPT")),
    ("openai-codex", true, None),
    ("openrouter", false, Some("Sign in with OpenRouter")),
    ("radius", false, None),
    (super::vanora_api::ID, false, Some("Sign in with Vanora")),
    ("xai", true, Some("Sign in with SuperGrok or X Premium")),
];

pub use crate::protocol::provider_auth::{
    LoginAuthType, LoginCredentialStatus, LoginInfoLink, LoginNotice, LoginOutcome, LoginPrompt,
    LoginPromptOption, LoginProviderInfo,
};

/// Prompt/notify bridge between a login flow and its frontend.
pub struct LoginInteraction {
    cancel: CancellationToken,
    prompt: PromptHandler,
    notify: NoticeHandler,
}

impl LoginInteraction {
    pub fn new<P, PF, N>(cancel: CancellationToken, prompt: P, notify: N) -> Self
    where
        P: Fn(LoginPrompt) -> PF + Send + Sync + 'static,
        PF: Future<Output = Result<String>> + Send + 'static,
        N: Fn(LoginNotice) + Send + Sync + 'static,
    {
        Self {
            cancel,
            prompt: Arc::new(move |request| Box::pin(prompt(request))),
            notify: Arc::new(notify),
        }
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }

    pub async fn prompt(&self, prompt: LoginPrompt) -> Result<String> {
        if self.cancel.is_cancelled() {
            bail!("Login cancelled");
        }
        let future = (self.prompt)(prompt);
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => bail!("Login cancelled"),
            value = future => {
                let value = value?;
                if self.cancel.is_cancelled() {
                    bail!("Login cancelled");
                }
                Ok(value)
            }
        }
    }

    pub fn notify(&self, notice: LoginNotice) {
        (self.notify)(notice);
    }
}

#[derive(Clone, Debug, Default)]
pub struct LoginOptions {
    /// Stable installation UUID used by Sign in with ChatGPT.
    pub device_id: Option<String>,
    /// Radius gateway override; otherwise `PI_RADIUS_GATEWAY` or the built-in default.
    pub radius_gateway: Option<String>,
    /// Open the authorization URL with the platform URL handler.
    pub open_browser: bool,
    /// Callback bind host; otherwise `PI_OAUTH_CALLBACK_HOST` or 127.0.0.1.
    pub callback_host: Option<String>,
    /// Test-only auth file override. Production uses Vanora's `~/.vanora/auth.json`.
    pub auth_path: Option<PathBuf>,
}

impl LoginOptions {
    pub(crate) fn callback_host(&self) -> String {
        support::callback_host(self.callback_host.as_deref())
    }

    fn auth_path(&self) -> Result<PathBuf> {
        match self.auth_path.as_ref() {
            Some(path) => Ok(path.clone()),
            None => credentials::auth_file_path(),
        }
    }
}

/// Get or create the installation UUID used by Sign in with ChatGPT.
pub fn login_device_id() -> Result<String> {
    login_device_id_at(&crate::runtime::user_settings_path()?)
}

/// Resolve the UUID against an explicit settings file.
pub fn login_device_id_at(path: &Path) -> Result<String> {
    crate::runtime::edit_settings_value_at(path, "deviceId", |current| {
        if let Some(device_id) = current.as_ref().and_then(Value::as_str)
            && uuid::Uuid::parse_str(device_id).is_ok()
        {
            return Ok(device_id.to_owned());
        }
        let device_id = uuid::Uuid::new_v4().to_string();
        *current = Some(Value::String(device_id.clone()));
        Ok(device_id)
    })
}

/// Login options for every provider that can authenticate interactively.
///
/// `auth_type` filters the result to one method when the frontend already
/// selected account or API-key sign-in.
pub fn login_providers(auth_type: Option<LoginAuthType>) -> Result<Vec<LoginProviderInfo>> {
    let stored = credentials::stored_credentials()?;
    let mut providers = Vec::new();
    for spec in all_providers() {
        let status = provider_status(spec.id, spec.api_key_env, stored.get(spec.id));
        if let Some((_, subscription, login_label)) =
            OAUTH_PROVIDERS.iter().find(|(id, _, _)| *id == spec.id)
            && auth_type != Some(LoginAuthType::ApiKey)
        {
            providers.push(LoginProviderInfo {
                id: spec.id.to_owned(),
                name: spec.name.to_owned(),
                auth_type: LoginAuthType::OAuth,
                status: status.clone(),
                subscription: *subscription,
                login_label: login_label.map(str::to_owned),
            });
        }
        if spec.id != "openai-codex" && auth_type != Some(LoginAuthType::OAuth) {
            providers.push(LoginProviderInfo {
                id: spec.id.to_owned(),
                name: spec.name.to_owned(),
                auth_type: LoginAuthType::ApiKey,
                status,
                subscription: false,
                login_label: None,
            });
        }
    }
    Ok(providers)
}

/// Provider auth types that expose interactive login.
pub fn login_auth_types(provider_id: &str) -> Result<Vec<LoginAuthType>> {
    let providers = login_providers(None)?;
    let mut types = Vec::new();
    if providers
        .iter()
        .any(|provider| provider.id == provider_id && provider.auth_type == LoginAuthType::OAuth)
    {
        types.push(LoginAuthType::OAuth);
    }
    if providers
        .iter()
        .any(|provider| provider.id == provider_id && provider.auth_type == LoginAuthType::ApiKey)
    {
        types.push(LoginAuthType::ApiKey);
    }
    if types.is_empty() {
        bail!("provider {provider_id:?} does not support interactive login");
    }
    Ok(types)
}

pub fn login_provider_name(provider_id: &str) -> Option<&'static str> {
    all_providers()
        .iter()
        .find(|spec| spec.id == provider_id)
        .map(|spec| spec.name)
}

/// Resolve a provider reference the way `/login <provider>` does: exact id,
/// exact name, unique id prefix, then unique name prefix. Matching is
/// case-insensitive.
pub fn match_login_provider(reference: &str) -> Vec<&'static str> {
    let reference = reference.trim().to_ascii_lowercase();
    if reference.is_empty() {
        return Vec::new();
    }
    let all = all_providers();
    if let Some(spec) = all.iter().find(|spec| spec.id == reference) {
        return vec![spec.id];
    }
    if let Some(spec) = all
        .iter()
        .find(|spec| spec.name.to_ascii_lowercase() == reference)
    {
        return vec![spec.id];
    }
    let prefix_matches = all
        .iter()
        .filter(|spec| spec.id.starts_with(&reference))
        .map(|spec| spec.id)
        .collect::<Vec<_>>();
    if !prefix_matches.is_empty() {
        return prefix_matches;
    }
    all.iter()
        .filter(|spec| spec.name.to_ascii_lowercase().starts_with(&reference))
        .map(|spec| spec.id)
        .collect()
}

fn provider_status(
    provider_id: &str,
    api_key_env: &'static [&'static str],
    stored: Option<&Value>,
) -> Option<LoginCredentialStatus> {
    if let Some(credential) = stored {
        let Some(credential) = credential.as_object() else {
            return None;
        };
        let auth_type = match credential.get("type").and_then(Value::as_str) {
            Some("oauth") => LoginAuthType::OAuth,
            Some("api_key") => LoginAuthType::ApiKey,
            _ => return None,
        };
        let (expired, expires_at_ms) = match auth_type {
            LoginAuthType::OAuth => stored_oauth_expiry(provider_id, credential),
            LoginAuthType::ApiKey => (None, None),
        };
        return Some(LoginCredentialStatus {
            auth_type,
            source: "stored credential".to_owned(),
            expired,
            expires_at_ms,
        });
    }
    if provider_id == super::llama_cpp::ID {
        return std::env::var("LLAMA_BASE_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
            .map(|_| LoginCredentialStatus {
                auth_type: LoginAuthType::ApiKey,
                source: "LLAMA_BASE_URL".into(),
                expired: None,
                expires_at_ms: None,
            });
    }
    if let Some(source) = api_key_env.iter().find(|name| {
        std::env::var(name)
            .ok()
            .is_some_and(|value| !value.is_empty())
    }) {
        return Some(LoginCredentialStatus {
            auth_type: LoginAuthType::ApiKey,
            source: (*source).to_owned(),
            expired: None,
            expires_at_ms: None,
        });
    }
    ambient_status(provider_id).map(|source| LoginCredentialStatus {
        auth_type: LoginAuthType::ApiKey,
        source,
        expired: None,
        expires_at_ms: None,
    })
}

/// Report stored OAuth expiry using the resolver's refresh window.
///
/// A credential inside the window will be refreshed before use, so it gets the
/// same warning as an already-expired one. Missing access or expiry fields
/// cannot be resolved and are reported as expired so the credential remains
/// visible for removal instead of looking configured.
fn stored_oauth_expiry(
    provider_id: &str,
    credential: &Map<String, Value>,
) -> (Option<bool>, Option<u64>) {
    let expires_at_ms = credential.get("expires").and_then(Value::as_u64);
    let has_access = credential
        .get("access")
        .and_then(Value::as_str)
        .is_some_and(|access| !access.is_empty());
    let expired = if !has_access {
        true
    } else {
        match (expires_at_ms, credentials::now_millis()) {
            (Some(expires), Ok(now)) => {
                u128::from(expires)
                    <= now.saturating_add(credentials::oauth_refresh_window_ms(provider_id))
            }
            _ => true,
        }
    };
    (Some(expired), expires_at_ms)
}

fn ambient_status(provider_id: &str) -> Option<String> {
    match provider_id {
        "amazon-bedrock" => {
            if std::env::var("AWS_PROFILE")
                .ok()
                .is_some_and(|value| !value.is_empty())
            {
                return Some("AWS_PROFILE".to_owned());
            }
            if std::env::var("AWS_ACCESS_KEY_ID")
                .ok()
                .is_some_and(|value| !value.is_empty())
                && std::env::var("AWS_SECRET_ACCESS_KEY")
                    .ok()
                    .is_some_and(|value| !value.is_empty())
            {
                return Some("AWS access keys".to_owned());
            }
            if std::env::var("AWS_WEB_IDENTITY_TOKEN_FILE")
                .ok()
                .is_some_and(|value| !value.is_empty())
            {
                return Some("web identity token".to_owned());
            }
            None
        }
        "google-vertex" => {
            let credentials = std::env::var("GOOGLE_APPLICATION_CREDENTIALS")
                .ok()
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME").map(|home| {
                        PathBuf::from(home)
                            .join(".config/gcloud/application_default_credentials.json")
                    })
                });
            let configured = credentials.is_some_and(|path| path.is_file())
                && std::env::var("GOOGLE_CLOUD_PROJECT")
                    .ok()
                    .is_some_and(|value| !value.is_empty())
                && std::env::var("GOOGLE_CLOUD_LOCATION")
                    .ok()
                    .is_some_and(|value| !value.is_empty());
            configured.then(|| "gcloud application default credentials".to_owned())
        }
        _ => None,
    }
}

/// Persist a validated login before attempting the optional Vanora device key request.
pub async fn perform_login(
    provider_id: &str,
    auth_type: LoginAuthType,
    interaction: &LoginInteraction,
    options: &LoginOptions,
) -> Result<LoginOutcome> {
    let provider_name = login_provider_name(provider_id)
        .with_context(|| format!("unknown login provider {provider_id:?}"))?;
    let credential = match auth_type {
        LoginAuthType::ApiKey => api_key_credential(provider_id, interaction).await?,
        LoginAuthType::OAuth => oauth_credential(provider_id, interaction, options).await?,
    };
    let catalog = if provider_id == super::vanora_api::ID {
        let key = match auth_type {
            LoginAuthType::ApiKey => credential.get("key"),
            LoginAuthType::OAuth => credential.get("access"),
        }
        .and_then(Value::as_str)
        .context("Vanora API login returned no credential")?;
        let validate = async {
            let models = super::vanora_api::models(key).await?;
            if auth_type == LoginAuthType::ApiKey
                && let Ok(summary) = super::vanora_api::api_key_summary(key).await
                && !summary.is_empty()
            {
                interaction.notify(LoginNotice::info(summary));
            }
            Ok::<_, anyhow::Error>(models)
        };
        let models = tokio::select! {
            biased;
            _ = interaction.cancellation().cancelled() => bail!("Login cancelled"),
            result = validate => result?,
        };
        Some((key.to_owned(), models))
    } else {
        None
    };
    if credential.get("type").and_then(Value::as_str) != Some(auth_type.as_str()) {
        bail!("provider {provider_id:?} returned a credential with the wrong type");
    }
    if interaction.cancellation().is_cancelled() {
        bail!("Login cancelled");
    }
    let auth_path = options.auth_path()?;
    credentials::store_provider_credential_at(&auth_path, provider_id, credential).await?;
    if let Some((key, models)) = catalog {
        super::vanora_api::remember_catalog(&key, models);
        if auth_type == LoginAuthType::OAuth {
            tokio::select! {
                biased;
                _ = interaction.cancellation().cancelled() => {}
                _ = credentials::device_key::refresh_after_login(&auth_path, &key) => {}
            }
        }
    }
    Ok(LoginOutcome {
        provider_id: provider_id.to_owned(),
        provider_name: provider_name.to_owned(),
        auth_type,
    })
}

async fn api_key_credential(provider_id: &str, interaction: &LoginInteraction) -> Result<Value> {
    match provider_id {
        "amazon-bedrock" => bedrock_api_key(interaction).await,
        "cloudflare-ai-gateway" => cloudflare_api_key(interaction, true).await,
        "cloudflare-workers-ai" => cloudflare_api_key(interaction, false).await,
        "google-vertex" => vertex_api_key(interaction).await,
        super::llama_cpp::ID => {
            use super::llama_cpp::{Router, default_server, server_url};
            let default = default_server();
            let url = interaction
                .prompt(LoginPrompt::text_with_placeholder(
                    "llama.cpp server URL",
                    &default,
                ))
                .await?;
            let url = server_url(if url.trim().is_empty() {
                &default
            } else {
                &url
            })?;
            let key = interaction
                .prompt(LoginPrompt::secret("API key (optional)"))
                .await?;
            let mut credential = json!({"type": "api_key", "env": {"LLAMA_BASE_URL": url}});
            let key = key.trim();
            if !key.is_empty() {
                credential["key"] = json!(key);
            }
            let router = Router::new(&url, Some(key))?;
            tokio::select! {
                biased;
                _ = interaction.cancellation().cancelled() => bail!("Login cancelled"),
                result = router.validate() => result?,
            }
            Ok(credential)
        }
        "openai-codex" => bail!("OpenAI Codex does not support API-key login"),
        other => {
            let message = format!("Enter {}", api_key_label(other));
            let key = interaction.prompt(LoginPrompt::secret(message)).await?;
            let key = non_empty_input(key)?;
            Ok(json!({"type": "api_key", "key": key}))
        }
    }
}

fn non_empty_input(value: String) -> Result<String> {
    if value.trim().is_empty() {
        bail!("Login cancelled");
    }
    Ok(value)
}

fn api_key_label(provider_id: &str) -> String {
    match provider_id {
        "anthropic" => "Anthropic API key".to_owned(),
        "github-copilot" => "GitHub Copilot token".to_owned(),
        "google" => "Gemini API key".to_owned(),
        "huggingface" => "Hugging Face token".to_owned(),
        "openrouter" => "OpenRouter API key".to_owned(),
        "vercel-ai-gateway" => "Vercel AI Gateway API key".to_owned(),
        other => login_provider_name(other)
            .map(|name| format!("{name} API key"))
            .unwrap_or_else(|| format!("{other} API key")),
    }
}

async fn bedrock_api_key(interaction: &LoginInteraction) -> Result<Value> {
    let method = interaction
        .prompt(LoginPrompt::select(
            "Select Amazon Bedrock authentication method:",
            &[
                ("bearer-token", "Bearer token"),
                ("aws-profile", "AWS profile"),
                ("credential-chain", "Existing AWS credential chain"),
            ],
        ))
        .await?;
    match method.as_str() {
        "bearer-token" => {
            let key = interaction
                .prompt(LoginPrompt::secret("Enter Amazon Bedrock bearer token"))
                .await?;
            Ok(json!({"type": "api_key", "key": non_empty_input(key)?}))
        }
        "aws-profile" => {
            let profile = interaction
                .prompt(LoginPrompt::text("Enter AWS profile name"))
                .await?;
            Ok(json!({"type": "api_key", "env": {"AWS_PROFILE": non_empty_input(profile)?}}))
        }
        "credential-chain" => {
            interaction
                .notify(LoginNotice::Info {
                    message: "Configure AWS credentials, then press Enter to continue".to_owned(),
                    links: vec![LoginInfoLink {
                        label: Some("AWS credential provider chain".to_owned()),
                        url: "https://docs.aws.amazon.com/sdkref/latest/guide/standardized-credentials.html"
                            .to_owned(),
                    }],
                });
            interaction
                .prompt(LoginPrompt::text(
                    "Configure AWS credentials, then press Enter to continue",
                ))
                .await?;
            Ok(json!({"type": "api_key"}))
        }
        other => bail!("unknown Amazon Bedrock authentication method {other:?}"),
    }
}

async fn cloudflare_api_key(interaction: &LoginInteraction, gateway: bool) -> Result<Value> {
    let key = interaction
        .prompt(LoginPrompt::secret("Enter Cloudflare API key"))
        .await?;
    let key = non_empty_input(key)?;
    let account = interaction
        .prompt(LoginPrompt::text("Enter Cloudflare account ID"))
        .await?;
    let account = non_empty_input(account)?;
    let mut env = Map::new();
    env.insert("CLOUDFLARE_ACCOUNT_ID".to_owned(), Value::String(account));
    if gateway {
        let gateway_id = interaction
            .prompt(LoginPrompt::text("Enter Cloudflare AI Gateway ID"))
            .await?;
        env.insert(
            "CLOUDFLARE_GATEWAY_ID".to_owned(),
            Value::String(non_empty_input(gateway_id)?),
        );
    }
    Ok(json!({"type": "api_key", "key": key, "env": env}))
}

async fn vertex_api_key(interaction: &LoginInteraction) -> Result<Value> {
    let method = interaction
        .prompt(LoginPrompt::select(
            "Select Google Vertex AI authentication method:",
            &[
                ("api-key", "Google Cloud API key"),
                ("adc", "Application Default Credentials"),
                ("service-account", "Service account credentials file"),
            ],
        ))
        .await?;
    match method.as_str() {
        "api-key" => {
            let key = interaction
                .prompt(LoginPrompt::secret("Enter Google Cloud API key"))
                .await?;
            Ok(json!({"type": "api_key", "key": non_empty_input(key)?}))
        }
        "adc" | "service-account" => {
            interaction.notify(LoginNotice::Info {
                message: if method == "adc" {
                    "Run `gcloud auth application-default login`, then provide the project and location."
                        .to_owned()
                } else {
                    "Provide a service account credentials file, project, and location.".to_owned()
                },
                links: vec![LoginInfoLink {
                    label: Some("Application Default Credentials".to_owned()),
                    url: "https://cloud.google.com/docs/authentication/provide-credentials-adc"
                        .to_owned(),
                }],
            });
            let project = interaction
                .prompt(LoginPrompt::text("Enter Google Cloud project ID"))
                .await?;
            let location = interaction
                .prompt(LoginPrompt::text("Enter Google Cloud location"))
                .await?;
            let mut env = Map::new();
            env.insert(
                "GOOGLE_CLOUD_PROJECT".to_owned(),
                Value::String(non_empty_input(project)?),
            );
            env.insert(
                "GOOGLE_CLOUD_LOCATION".to_owned(),
                Value::String(non_empty_input(location)?),
            );
            if method == "service-account" {
                let path = interaction
                    .prompt(LoginPrompt::text(
                        "Enter service account credentials file path",
                    ))
                    .await?;
                env.insert(
                    "GOOGLE_APPLICATION_CREDENTIALS".to_owned(),
                    Value::String(non_empty_input(path)?),
                );
            }
            Ok(json!({"type": "api_key", "env": env}))
        }
        other => bail!("unknown Google Vertex AI authentication method {other:?}"),
    }
}

async fn oauth_credential(
    provider_id: &str,
    interaction: &LoginInteraction,
    options: &LoginOptions,
) -> Result<Value> {
    match provider_id {
        "anthropic" => anthropic::login(interaction, options).await,
        "github-copilot" => github_copilot::login(interaction).await,
        "kimi-coding" => kimi_coding::login(interaction).await,
        "meta" => meta::login(interaction).await,
        "openai" => openai_chatgpt::login(interaction, options).await,
        "openai-codex" => openai_codex::login(interaction, options).await,
        "openrouter" => openrouter::login(interaction, options).await,
        "radius" => radius::login(interaction, options).await,
        super::vanora_api::ID => vanora_api::login(interaction, options).await,
        "xai" => xai::login(interaction).await,
        other => bail!("provider {other:?} does not support account login"),
    }
}

/// Reload the authenticated model catalog for one provider after login.
pub async fn login_provider_models(provider_id: &str) -> Result<Vec<ModelRecord>> {
    let model_config = ModelConfig::load_default_shared()?;
    let provider = model_config
        .provider_kind(provider_id)?
        .or_else(|| provider_id.parse::<ProviderKind>().ok());
    let Some(provider) = provider else {
        return Ok(Vec::new());
    };
    let configured = crate::runtime::provider::configured_chat_models_with_config(
        Some(provider),
        None,
        None,
        None,
        Some(model_config.as_ref()),
    )
    .await?;
    Ok(configured
        .into_iter()
        .flat_map(|provider| provider.models)
        .collect())
}

pub(crate) fn oauth_json(access: String, refresh: String, expires: u64) -> Value {
    json!({
        "type": "oauth",
        "access": access,
        "refresh": refresh,
        "expires": expires,
    })
}

#[cfg(test)]
mod tests;
