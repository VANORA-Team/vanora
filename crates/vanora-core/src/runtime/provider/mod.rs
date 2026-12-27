//! Native streaming API adapters and the built-in provider registry.

mod anthropic;
mod azure_responses;
mod bedrock;
mod cache_trace;
pub(crate) mod callbacks;
mod catalog;
pub(crate) mod codex_tiers;
mod completions;
mod credentials;
mod default_model;
pub(crate) mod estimate;
mod google_genai;
mod google_interactions;
mod google_vertex;
pub(crate) mod http_client;
pub(crate) mod llama_cpp;
pub mod login;
mod mistral;
mod openai;
mod openai_codex;
mod openai_parameters;
mod pi_messages;
mod radius_config;
pub mod request;
mod responses_common;
mod responses_stream;
mod responses_tools;
mod responses_websocket;
pub(crate) mod retry;
mod sse;
mod strict_tool_limits;
mod transport;
mod vanora_api;

use std::{
    collections::BTreeMap,
    str::FromStr,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::{Client, ClientBuilder, header::HeaderMap};
use serde_json::Value;

use crate::runtime::{
    AssistantStreamEvent, ConstrainedSampling, ProviderUsage, ProviderUsageCost, StrictSampling,
    model::{Completion, Message, ToolSpec},
    model_catalog::{ModelCost, ModelRecord, find_model},
    provider::{
        anthropic::AnthropicProvider,
        azure_responses::{
            AzureOpenAiResponsesProvider, azure_api_version, azure_deployment_name,
            resolve_azure_base_url,
        },
        bedrock::BedrockProvider,
        callbacks::{StreamEventCallback, TextCallback},
        catalog::{ChatApi, get_provider},
        completions::OpenAiCompletionsProvider,
        google_genai::GoogleGenAiProvider,
        google_interactions::GoogleInteractionsProvider,
        google_vertex::{GoogleVertexProvider, GoogleVertexProviderParams},
        mistral::MistralProvider,
        openai::OpenAiProvider,
        openai_codex::OpenAiCodexResponsesProvider,
        pi_messages::PiMessagesProvider,
    },
    settings::DEFAULT_HTTP_IDLE_TIMEOUT_MS,
};

pub(crate) use catalog::ConfiguredProviderRuntime;
pub use catalog::{ChatApi as ProviderApi, ProviderSpec};
pub(crate) use credentials::legacy_radius_catalog_at;
pub use credentials::{
    PiCredentialAuth, ResolvedProviderAuth, apply_configured_model_auth, check_provider_auth,
    finish_credential_refreshes, load_legacy_radius_gateway_config,
    resolve_pi_credential_auth_for_gateway, resolve_pi_credential_token,
    resolve_pi_credential_token_for_gateway, resolve_provider_auth, resolve_vanora_relay_token,
};
pub(crate) use credentials::{
    resolve_pi_credential_token_with_env, resolve_vanora_search_credential, stored_credential_type,
};
pub(crate) use default_model::configured_chat_models_with_auth_policy;
pub use default_model::{
    ConfiguredProviderModels, configured_chat_models, configured_chat_models_for_provider,
    configured_chat_models_with_config, configured_chat_models_with_diagnostics,
    select_configured_chat_model,
};
pub(crate) use pi_messages::pi_tool_definition;
pub use radius_config::{
    RadiusGatewayConfig, RadiusGatewayModel, fetch_radius_gateway_config,
    radius_gateway_classifier_models, radius_gateway_image_models, radius_gateway_models,
    radius_models_store_entry, radius_typed_models_store_entry,
};
pub use request::{
    AnthropicThinkingDisplay, BedrockThinkingDisplay, CacheRetention, ClientAttribution,
    ClientIdentity, DeferredFetchOptions, DeferredOptions, DeferredWindow, GoogleThinkingLevel,
    GoogleThinkingOptions, MidConvoUpdate, MistralPromptMode, MistralReasoningEffort,
    OnPayloadHook, OnPayloadHookFuture, OnProviderStreamEventHook, OnResponseHook,
    PreferredTransport, ProviderBodySender, ProviderCallContext, ProviderEnv, ProviderHeaders,
    ProviderHookFuture, ProviderHttpMethod, ProviderHttpRequest, ProviderHttpResponse,
    ProviderRequestOptions, ProviderResponse, ProviderResponseBody, ProviderTransport,
    ProviderTransportError, ResponsesCompactionMode, SamplingParams, SecretString,
    SimpleStreamOptions, StandardUserAgent, StreamOptions, ThinkingBudgets, ThinkingLevel,
    ToolChoice, UserAgentMode,
};
pub(crate) use responses_websocket::ResponseInterrupt;
pub(crate) use vanora_api::oauth_session_id as vanora_oauth_session_id;
pub(crate) use vanora_api::refresh_catalog as refresh_vanora_catalog;
pub(crate) use vanora_api::{
    ID as VANORA_PROVIDER_ID, account_model as vanora_account_model,
    image_models as vanora_image_models,
};

static HTTP_IDLE_TIMEOUT_MS: AtomicU64 = AtomicU64::new(DEFAULT_HTTP_IDLE_TIMEOUT_MS);

/// Set the process-wide HTTP header or body idle timeout. Zero disables it.
pub fn configure_http_idle_timeout(timeout_ms: u64) {
    HTTP_IDLE_TIMEOUT_MS.store(timeout_ms, Ordering::Relaxed);
}

/// The process-wide HTTP header or body idle timeout in milliseconds.
pub fn http_idle_timeout_ms() -> u64 {
    HTTP_IDLE_TIMEOUT_MS.load(Ordering::Relaxed)
}

/// Build a client that enforces the configured HTTP idle timeout while
/// waiting for response headers or body chunks.
pub fn http_client_builder() -> ClientBuilder {
    let builder = Client::builder();
    match http_idle_timeout_ms() {
        0 => builder,
        timeout_ms => builder.read_timeout(Duration::from_millis(timeout_ms)),
    }
}

/// Read a non-empty endpoint override from the environment.
///
/// Provider API base URLs belong in `models.json`. OAuth and token endpoints
/// have no provider configuration field, so their modules use this helper with
/// clearly named variables and keep the public endpoint as the default.
pub(crate) fn endpoint_env(variable: &str) -> Option<String> {
    std::env::var(variable)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub fn all_providers() -> &'static [ProviderSpec] {
    catalog::providers()
}

pub(crate) fn provider_spec(id: &str) -> Option<&'static ProviderSpec> {
    get_provider(id)
}

/// A built-in provider selected from the Pi provider registry.
#[derive(Clone, Debug)]
pub struct ProviderKind {
    spec: Option<&'static ProviderSpec>,
    configured: Option<std::sync::Arc<ConfiguredProviderRuntime>>,
}

impl ProviderKind {
    pub fn id(&self) -> &str {
        self.configured
            .as_ref()
            .map(|config| config.id.as_str())
            .or_else(|| self.spec.map(|spec| spec.id))
            .expect("provider kind has a built-in or configured identity")
    }

    pub fn name(&self) -> &str {
        self.configured
            .as_ref()
            .and_then(|config| config.name.as_deref())
            .or_else(|| self.spec.map(|spec| spec.name))
            .unwrap_or_else(|| self.id())
    }

    pub fn api_key_env(&self) -> &'static [&'static str] {
        self.spec.map_or(&[], |spec| spec.api_key_env)
    }

    pub fn is_builtin(&self) -> bool {
        self.spec.is_some()
    }

    pub fn chat_apis(&self) -> Vec<ChatApi> {
        let mut apis = self
            .spec
            .map(|spec| spec.chat_apis.to_vec())
            .unwrap_or_default();
        if let Some(config) = &self.configured {
            if let Some(api) = config.api
                && !apis.contains(&api)
            {
                apis.push(api);
            }
            for model in &config.models {
                if let Ok(api) = ChatApi::from_str(&model.api)
                    && !apis.contains(&api)
                {
                    apis.push(api);
                }
            }
        }
        apis
    }

    /// Google accepts Interactions by explicit selection. Older sessions and
    /// uncatalogued Gemini models still use GenerateContent by default.
    pub(crate) fn implicit_chat_api(&self) -> Option<ChatApi> {
        match self.chat_apis().as_slice() {
            [api] => Some(*api),
            [ChatApi::GoogleGenerativeAi, ChatApi::GoogleInteractions] if self.id() == "google" => {
                Some(ChatApi::GoogleGenerativeAi)
            }
            _ => None,
        }
    }

    fn supports_chat_api(&self, api: ChatApi) -> bool {
        self.chat_apis().contains(&api)
    }

    fn base_url(&self) -> Option<&str> {
        self.configured
            .as_ref()
            .and_then(|config| config.base_url.as_deref())
            .or_else(|| self.spec.and_then(|spec| spec.base_url))
    }

    fn with_discovered_models(mut self, models: Vec<crate::runtime::ModelRecord>) -> Self {
        let mut runtime =
            self.configured_runtime()
                .cloned()
                .unwrap_or_else(|| ConfiguredProviderRuntime {
                    id: self.id().to_owned(),
                    name: None,
                    base_url: None,
                    api_key: None,
                    api: None,
                    headers: BTreeMap::new(),
                    auth_header: false,
                    models: Vec::new(),
                });
        runtime.models = models;
        self.configured = Some(runtime.shared());
        self
    }

    pub(crate) fn configured_runtime(&self) -> Option<&ConfiguredProviderRuntime> {
        self.configured.as_deref()
    }

    pub(crate) fn with_runtime(
        spec: Option<&'static ProviderSpec>,
        runtime: ConfiguredProviderRuntime,
    ) -> Self {
        Self {
            spec,
            configured: Some(runtime.shared()),
        }
    }
}

impl FromStr for ProviderKind {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let id = value.to_ascii_lowercase();
        if let Some(spec) = get_provider(&id) {
            let kind = Self {
                spec: Some(spec),
                configured: None,
            };
            return Ok(
                if spec.id == vanora_api::ID
                    && let Some(models) = vanora_api::current_catalog()
                {
                    kind.with_discovered_models(models)
                } else {
                    kind
                },
            );
        }
        if let Some(plugins) = crate::runtime::plugins::global_plugins()
            && plugins
                .provider_adapter(&id, "", std::path::PathBuf::new())
                .is_some()
        {
            return Ok(Self::with_runtime(
                None,
                ConfiguredProviderRuntime {
                    id,
                    name: None,
                    base_url: None,
                    api_key: None,
                    api: Some(ChatApi::PluginSeam),
                    headers: BTreeMap::new(),
                    auth_header: false,
                    models: Vec::new(),
                },
            ));
        }
        Err(anyhow::anyhow!("unknown Vanora provider {value:?}"))
    }
}

#[derive(Clone, Debug)]
enum DynamicOAuthSource {
    Vanora { session_id: String },
    Stored { gateway: Option<String> },
}

/// A client for the session's model. Clones share one adapter, so a request made on the side of
/// the conversation (a `/btw` question) uses the same connection pool and credentials as the turn
/// it runs beside.
#[derive(Clone)]
pub(crate) struct ProviderClient {
    adapter: std::sync::Arc<ProviderAdapter>,
    model_cost: Option<ModelCost>,
    dynamic_oauth: Option<DynamicOAuthSource>,
    vanora_plan_auth: Option<vanora_api::PlanAuth>,
    pub(crate) vanora_account: Option<[u8; 32]>,
    /// The request model resolved with this client's configuration and credential.
    model_record: Option<std::sync::Arc<ModelRecord>>,
    model_sampling_params: Option<SamplingParams>,
    model_sampling_params_by_thinking_level: Option<BTreeMap<String, SamplingParams>>,
    /// Whether the resolved model accepts mid-conversation system messages.
    supports_mid_convo_system_messages: bool,
    provider_id: String,
    api: ChatApi,
    model: String,
}

fn supports_dynamic_oauth_refresh(provider_id: &str) -> bool {
    matches!(
        provider_id,
        "anthropic"
            | "github-copilot"
            | "kimi-coding"
            | "meta"
            | "openai"
            | "openai-codex"
            | "radius"
            | "xai"
    )
}

fn matches_stored_oauth_credential(provider_id: &str, api_key: &str) -> bool {
    if api_key.is_empty() || !supports_dynamic_oauth_refresh(provider_id) {
        return false;
    }
    let Ok(stored) = credentials::stored_credentials() else {
        return false;
    };
    let Some(credential) = stored.get(provider_id).and_then(Value::as_object) else {
        return false;
    };
    if credential.get("type").and_then(Value::as_str) != Some("oauth") {
        return false;
    }
    if credential
        .get("access")
        .and_then(Value::as_str)
        .is_some_and(|access| access == api_key)
    {
        return true;
    }
    // OpenAI Codex only supports OAuth; if another process rotated the stored
    // access token between auth resolution and client construction, match the
    // stable ChatGPT account ID carried in the JWT.
    if provider_id == "openai-codex"
        && let Ok(account_id) = openai_codex::extract_account_id(api_key)
        && credential.get("accountId").and_then(Value::as_str) == Some(account_id.as_str())
    {
        return true;
    }
    false
}

enum ProviderAdapter {
    OpenAiResponses(OpenAiProvider),
    OpenAiCompletions(OpenAiCompletionsProvider),
    OpenAiCodexResponses(OpenAiCodexResponsesProvider),
    AzureResponses(AzureOpenAiResponsesProvider),
    Bedrock(BedrockProvider),
    Anthropic(AnthropicProvider),
    GoogleGenAi(GoogleGenAiProvider),
    GoogleInteractions(GoogleInteractionsProvider),
    GoogleVertex(GoogleVertexProvider),
    Mistral(MistralProvider),
    PiMessages(PiMessagesProvider),
    VanoraMessage(crate::runtime::vanora_message::VanoraMessageClient),
    PluginSeam(crate::runtime::plugins::PluginProviderAdapter),
}

pub(crate) struct ServerCompaction {
    pub(crate) compaction_item: Value,
    pub(crate) response_id: String,
    pub(crate) usage: Option<ProviderUsage>,
}

fn sampling_params_from_value(value: Option<&Value>) -> Option<SamplingParams> {
    value.and_then(Value::as_object).map(|params| {
        params
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    })
}

pub(crate) fn vanora_model_record(credential: &str, model: &str) -> Option<ModelRecord> {
    vanora_api::catalog_for_credential(credential)
        .and_then(|models| models.iter().find(|record| record.id == model).cloned())
}

impl ProviderClient {
    /// Constructs a [`ProviderClient`] directly from an active [`crate::runtime::plugins::PluginProviderAdapter`].
    #[cfg(test)]
    pub(crate) fn from_plugin_adapter(
        adapter: crate::runtime::plugins::PluginProviderAdapter,
        model_record: Option<ModelRecord>,
    ) -> Self {
        let provider_id = adapter.provider_id().to_owned();
        let model = adapter.model().to_owned();
        let model_cost = model_record.as_ref().map(|r| r.cost.clone());
        Self {
            adapter: std::sync::Arc::new(ProviderAdapter::PluginSeam(adapter)),
            model_cost,
            dynamic_oauth: None,
            vanora_plan_auth: None,
            vanora_account: None,
            model_record: model_record.map(std::sync::Arc::new),
            model_sampling_params: None,
            model_sampling_params_by_thinking_level: None,
            supports_mid_convo_system_messages: false,
            provider_id,
            api: ChatApi::PluginSeam,
            model,
        }
    }

    pub(crate) fn new(
        kind: ProviderKind,
        requested_api: Option<ChatApi>,
        model: &str,
        api_key: String,
        base_url: Option<String>,
        google_cloud_project: Option<String>,
        google_cloud_location: Option<String>,
    ) -> Result<Self> {
        let mut model_record = if kind.id() == vanora_api::ID {
            vanora_model_record(&api_key, model)
        } else {
            kind.configured_runtime()
                .and_then(|runtime| {
                    runtime
                        .models
                        .iter()
                        .find(|record| record.id == model)
                        .cloned()
                })
                .or_else(|| find_model(kind.id(), model))
        };
        if kind.id() == "openai-codex"
            && let Some(record) = model_record.as_mut()
        {
            codex_tiers::apply(
                std::slice::from_mut(record),
                Some(&api_key),
                base_url.as_deref(),
            );
        }
        Self::new_with_model_record(
            kind,
            requested_api,
            (model, model_record),
            api_key,
            base_url,
            google_cloud_project,
            google_cloud_location,
        )
    }

    pub(crate) fn new_with_model_record(
        kind: ProviderKind,
        requested_api: Option<ChatApi>,
        request_model: (&str, Option<ModelRecord>),
        api_key: String,
        base_url: Option<String>,
        google_cloud_project: Option<String>,
        google_cloud_location: Option<String>,
    ) -> Result<Self> {
        let (model, mut model_record) = request_model;
        let model_api = model_record
            .as_ref()
            .map(|record| {
                ChatApi::from_str(&record.api)
                    .with_context(|| format!("model catalog has unknown API {:?}", record.api))
            })
            .transpose()?;
        let api = match requested_api
            .or(model_api)
            .or_else(|| kind.implicit_chat_api())
        {
            Some(api) if kind.supports_chat_api(api) => api,
            Some(api) => bail!("provider {} does not use chat API {api}", kind.id()),
            None if kind.chat_apis().is_empty() => {
                bail!("provider {} does not expose a chat API", kind.id())
            }
            None => bail!(
                "provider {} exposes multiple chat APIs; select one with --api",
                kind.id()
            ),
        };
        let mut model_headers = HeaderMap::new();
        if let Some(model_record) = model_record.as_ref() {
            for (name, value) in &model_record.headers {
                let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                    .with_context(|| format!("invalid model header name {name:?}"))?;
                let value = reqwest::header::HeaderValue::from_str(value)
                    .with_context(|| format!("invalid value for model header {name}"))?;
                model_headers.insert(name, value);
            }
        }
        // Every adapter shares the runtime's provider client so subagents and
        // later requests reuse warm connections. Model headers therefore travel
        // with each request instead of as client default headers.
        let client = http_client::shared_provider_client().context("create HTTP client")?;
        let model_base_url = model_record
            .as_ref()
            .and_then(|record| record.base_url.clone());
        let default_url = model_base_url
            .clone()
            .or_else(|| kind.base_url().map(str::to_owned))
            .or_else(|| default_base_url(api).map(str::to_owned));
        let base_url = match api {
            ChatApi::OpenAiCompletions if kind.id() == llama_cpp::ID => {
                let root = base_url
                    .or(default_url)
                    .context("missing llama.cpp server URL")?;
                Some(format!("{}/v1", llama_cpp::server_url(&root)?))
            }
            ChatApi::AzureOpenAiResponses => {
                Some(resolve_azure_base_url(base_url, model_base_url)?)
            }
            ChatApi::GoogleVertex | ChatApi::BedrockConverseStream | ChatApi::PluginSeam => {
                base_url.or(default_url)
            }
            _ => Some(normalize_base_url(base_url.or(default_url), api)?),
        };
        if let Some(record) = model_record.as_mut() {
            record.restrict_persistent(Some(api), base_url.as_deref());
        }
        let dynamic_oauth = if kind.id() == vanora_api::ID {
            vanora_api::oauth_session_id(&api_key)
                .map(|session_id| DynamicOAuthSource::Vanora { session_id })
        } else if matches_stored_oauth_credential(kind.id(), &api_key) {
            Some(DynamicOAuthSource::Stored {
                gateway: (kind.id() == "radius").then(|| base_url.clone()).flatten(),
            })
        } else {
            None
        };
        let vanora_account =
            (kind.id() == vanora_api::ID).then(|| vanora_api::credential_fingerprint(&api_key));
        let vanora_plan_auth = (kind.id() == vanora_api::ID)
            .then(|| vanora_api::plan_auth(&api_key, base_url.as_deref()))
            .flatten();
        let model_cost = model_record.as_ref().and_then(|record| {
            let cost = &record.cost;
            // The gateway omits pricing for models that use billing rules
            // that the client cannot estimate.
            let has_rates = cost.input.is_some()
                || cost.output.is_some()
                || cost.cache_read.is_some()
                || cost.cache_write.is_some()
                || !cost.tiers.is_empty();
            (kind.id() != vanora_api::ID || has_rates).then(|| cost.clone())
        });
        let model_sampling_params = model_record
            .as_ref()
            .and_then(|record| sampling_params_from_value(record.extra.get("samplingParams")));
        let model_sampling_params_by_thinking_level = model_record.as_ref().and_then(|record| {
            record
                .extra
                .get("samplingParamsByThinkingLevel")
                .and_then(Value::as_object)
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(|(level, value)| {
                            sampling_params_from_value(Some(value))
                                .map(|params| (level.clone(), params))
                        })
                        .collect()
                })
        });
        let supports_mid_convo_system_messages = model_record
            .as_ref()
            .and_then(|record| record.compat.as_ref())
            .and_then(|compat| compat.get("supportsMidConvoSystemMessages"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let provider: ProviderAdapter = match api {
            ChatApi::OpenAiResponses => {
                let compat = model_record
                    .as_ref()
                    .and_then(|record| record.compat.as_ref());
                let supports_max_output_tokens = compat
                    .and_then(|compat| compat.get("supportsMaxOutputTokens"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true);
                let base_url = base_url.expect("OpenAI Responses has a registered endpoint");
                ProviderAdapter::OpenAiResponses(OpenAiProvider {
                    websockets: Default::default(),
                    client,
                    provider: kind.id().to_owned(),
                    model: model.to_owned(),
                    base_url,
                    api_key,
                    model_headers,
                    compat: model_record
                        .as_ref()
                        .and_then(|record| record.compat.clone()),
                    thinking_level_map: model_record
                        .as_ref()
                        .and_then(|record| record.thinking_level_map.clone()),
                    model_record: model_record.clone(),
                    supports_reasoning: model_record
                        .as_ref()
                        .is_some_and(|record| record.capabilities.reasoning),
                    supports_max_output_tokens,
                    inline_compaction_rejected: AtomicBool::new(false),
                })
            }
            ChatApi::OpenAiCompletions => {
                // This adapter applies model and per-request headers explicitly so caller
                // `None` entries can remove defaults before the request is sent.
                ProviderAdapter::OpenAiCompletions(OpenAiCompletionsProvider {
                    client,
                    provider: kind.id().to_owned(),
                    model: model.to_owned(),
                    base_url: base_url.expect("OpenAI Completions has a registered endpoint"),
                    api_key,
                    model_headers,
                    compat: model_record
                        .as_ref()
                        .and_then(|record| record.compat.clone()),
                    model_record: model_record.clone(),
                })
            }
            ChatApi::OpenAiCodexResponses => {
                ProviderAdapter::OpenAiCodexResponses(OpenAiCodexResponsesProvider {
                    websockets: Default::default(),
                    client,
                    model: model.to_owned(),
                    base_url,
                    api_key,
                    model_headers,
                    supports_reasoning: model_record
                        .as_ref()
                        .is_some_and(|record| record.capabilities.reasoning),
                    thinking_level_map: model_record
                        .as_ref()
                        .and_then(|record| record.thinking_level_map.clone()),
                    model_record: model_record.clone(),
                })
            }
            ChatApi::AzureOpenAiResponses => {
                ProviderAdapter::AzureResponses(AzureOpenAiResponsesProvider {
                    client,
                    model_headers,
                    model: model.to_owned(),
                    deployment_name: azure_deployment_name(model),
                    base_url: base_url.expect("Azure Responses requires an endpoint"),
                    api_version: azure_api_version(),
                    api_key,
                    supports_reasoning: model_record
                        .as_ref()
                        .is_some_and(|record| record.capabilities.reasoning),
                    thinking_level_map: model_record
                        .as_ref()
                        .and_then(|record| record.thinking_level_map.clone()),
                    model_record: model_record.clone(),
                })
            }
            ChatApi::BedrockConverseStream => ProviderAdapter::Bedrock(BedrockProvider::new(
                model,
                base_url,
                if api_key.is_empty() {
                    None
                } else {
                    Some(api_key)
                },
                None,
                None,
            )),
            ChatApi::AnthropicMessages => {
                // Anthropic merges request headers after model headers, including
                // nullable removals, so keep the model defaults in the adapter.
                ProviderAdapter::Anthropic(AnthropicProvider {
                    client,
                    provider: kind.id().to_owned(),
                    model: model.to_owned(),
                    base_url: base_url.expect("Anthropic has a registered endpoint"),
                    api_key,
                    model_headers,
                    max_output_tokens: model_record.as_ref().map(|record| record.max_output_tokens),
                    thinking_level_map: model_record
                        .as_ref()
                        .and_then(|record| record.thinking_level_map.clone()),
                    compat: model_record
                        .as_ref()
                        .and_then(|record| record.compat.clone()),
                    model_record: model_record.clone(),
                })
            }
            ChatApi::GoogleGenerativeAi => {
                // Per-request headers can remove model defaults, so Google
                // adapters merge model headers explicitly instead of relying on
                // reqwest's immutable client defaults.
                ProviderAdapter::GoogleGenAi(GoogleGenAiProvider {
                    client,
                    provider: kind.id().to_owned(),
                    model: model.to_owned(),
                    base_url: base_url.expect("Google Generative AI has a default endpoint"),
                    api_key,
                    model_headers,
                })
            }
            ChatApi::GoogleInteractions => {
                ProviderAdapter::GoogleInteractions(GoogleInteractionsProvider {
                    client,
                    context: ProviderCallContext {
                        provider: kind.id().to_owned(),
                        model: model.to_owned(),
                        api: api.as_str().to_owned(),
                    },
                    base_url: base_url.expect("Google Interactions has a default endpoint"),
                    api_key,
                    model_headers,
                    model_record: model_record.clone(),
                })
            }
            ChatApi::GoogleVertex => ProviderAdapter::GoogleVertex(GoogleVertexProvider::new(
                GoogleVertexProviderParams {
                    client,
                    model_headers,
                    provider: kind.id().to_owned(),
                    model: model.to_owned(),
                    api_key,
                    base_url,
                    project: google_cloud_project,
                    location: google_cloud_location,
                },
            )?),
            ChatApi::MistralConversations => {
                // The Mistral adapter merges model and request headers itself so a
                // caller can explicitly remove a default header with `None`.
                ProviderAdapter::Mistral(MistralProvider {
                    client,
                    model: model.to_owned(),
                    base_url: base_url.expect("Mistral has a registered endpoint"),
                    api_key,
                    compat: model_record
                        .as_ref()
                        .and_then(|record| record.compat.clone()),
                })
            }
            ChatApi::PiMessages => ProviderAdapter::PiMessages(PiMessagesProvider {
                client,
                provider: kind.id().to_owned(),
                model: model.to_owned(),
                base_url: base_url.expect("Pi Messages has a registered endpoint"),
                api_key,
            }),
            ChatApi::VanoraMessage => ProviderAdapter::VanoraMessage(
                crate::runtime::vanora_message::VanoraMessageClient {
                    client,
                    provider: kind.id().to_owned(),
                    model: model.to_owned(),
                    base_url: base_url.expect("Vanora Message has a registered endpoint"),
                    api_key,
                    inline_compaction_rejected: AtomicBool::new(false),
                },
            ),
            ChatApi::PluginSeam => {
                let cwd = std::env::current_dir().unwrap_or_default();
                let adapter = crate::runtime::plugins::global_plugins()
                    .and_then(|plugins| plugins.provider_adapter(kind.id(), model, cwd))
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "no active model_provider seam plugin found for provider {:?}",
                            kind.id()
                        )
                    })?;
                ProviderAdapter::PluginSeam(adapter)
            }
        };
        Ok(Self {
            adapter: std::sync::Arc::new(provider),
            model_cost,
            dynamic_oauth,
            vanora_plan_auth,
            vanora_account,
            model_record: model_record.map(std::sync::Arc::new),
            model_sampling_params,
            model_sampling_params_by_thinking_level,
            supports_mid_convo_system_messages,
            provider_id: kind.id().to_owned(),
            api,
            model: model.to_owned(),
        })
    }

    fn effective_sampling_thinking_level(&self, requested: Option<ThinkingLevel>) -> &'static str {
        const LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
        if requested == Some(ThinkingLevel::Persistent) {
            if self
                .model_record()
                .is_some_and(ModelRecord::supports_persistent)
            {
                return "persistent";
            }
            let fallback = self.model_record().map_or(
                Some(ThinkingLevel::Medium),
                ModelRecord::default_non_persistent_thinking_level,
            );
            return self.effective_sampling_thinking_level(fallback);
        }
        let requested = match requested {
            None => "off",
            Some(ThinkingLevel::Minimal) => "minimal",
            Some(ThinkingLevel::Low) => "low",
            Some(ThinkingLevel::Medium) => "medium",
            Some(ThinkingLevel::High) => "high",
            Some(ThinkingLevel::Xhigh) => "xhigh",
            Some(ThinkingLevel::Max) => "max",
            Some(ThinkingLevel::Persistent) => unreachable!(),
        };
        let available = LEVELS
            .into_iter()
            .filter(|level| {
                if *level != "off"
                    && !self
                        .model_record()
                        .is_some_and(|m| m.capabilities.reasoning)
                {
                    return false;
                }
                let mapped = self
                    .model_record()
                    .and_then(|record| record.thinking_level_map.as_ref())
                    .and_then(|mapping| mapping.get(*level));
                if mapped.is_some_and(Option::is_none) {
                    return false;
                }
                if matches!(*level, "xhigh" | "max") {
                    return mapped.is_some_and(Option::is_some);
                }
                true
            })
            .collect::<Vec<_>>();
        let Some(requested_index) = LEVELS.iter().position(|level| *level == requested) else {
            return "off";
        };
        available
            .iter()
            .copied()
            .find(|level| {
                LEVELS
                    .iter()
                    .position(|candidate| candidate == level)
                    .is_some_and(|index| index >= requested_index)
            })
            .or_else(|| {
                available.iter().copied().rev().find(|level| {
                    LEVELS
                        .iter()
                        .position(|candidate| candidate == level)
                        .is_some_and(|index| index < requested_index)
                })
            })
            .unwrap_or("off")
    }

    /// Request option names accepted by this adapter. Fields that Pi accepts but
    /// an adapter does not consume are listed here so configuration shared by
    /// every provider cannot make an otherwise valid request fail.
    fn supported_request_option_names(&self) -> &'static [&'static str] {
        match self.adapter.as_ref() {
            ProviderAdapter::OpenAiResponses(_) => &[
                "api_key",
                "text_verbosity",
                "env",
                "headers",
                "identity",
                "timeout_ms",
                "signal",
                "http_transport",
                "max_retries",
                "max_retry_delay_ms",
                "on_payload",
                "on_response",
                "on_provider_stream_event",
                "temperature",
                "max_tokens",
                "sampling_params",
                "tool_choice",
                "mid_convo",
                "reasoning",
                "service_tier",
                "websocket_connect_timeout_ms",
                "transport",
                "reasoning_summary",
                "cache_retention",
                "disable_continuation",
                "session_id",
            ],
            ProviderAdapter::OpenAiCompletions(_) => &[
                "api_key",
                "env",
                "headers",
                "identity",
                "timeout_ms",
                "signal",
                "http_transport",
                "max_retries",
                "max_retry_delay_ms",
                "on_payload",
                "on_response",
                "on_provider_stream_event",
                "temperature",
                "max_tokens",
                "sampling_params",
                "tool_choice",
                "mid_convo",
                "reasoning",
                "thinking_budgets",
                "cache_retention",
                "session_id",
            ],
            ProviderAdapter::Anthropic(_) => &[
                "api_key",
                "env",
                "headers",
                "identity",
                "timeout_ms",
                "signal",
                "on_payload",
                "on_response",
                "on_provider_stream_event",
                "http_transport",
                "max_retries",
                "max_retry_delay_ms",
                "temperature",
                "max_tokens",
                "tool_choice",
                "mid_convo",
                "reasoning",
                "thinking_budgets",
                "thinking_display",
                "interleaved_thinking",
                "cache_retention",
                "session_id",
                "disable_continuation",
                "metadata",
            ],
            ProviderAdapter::GoogleGenAi(_) | ProviderAdapter::GoogleInteractions(_) => &[
                "api_key",
                "env",
                "headers",
                "identity",
                "timeout_ms",
                "signal",
                "http_transport",
                "max_retries",
                "max_retry_delay_ms",
                "on_payload",
                "on_response",
                "on_provider_stream_event",
                "temperature",
                "max_tokens",
                "tool_choice",
                "reasoning",
                "thinking_budgets",
                "google_thinking",
                "cache_retention",
                "session_id",
            ],
            ProviderAdapter::GoogleVertex(_) => &[
                "api_key",
                "env",
                "headers",
                "identity",
                "timeout_ms",
                "signal",
                "http_transport",
                "max_retries",
                "max_retry_delay_ms",
                "on_payload",
                "on_response",
                "on_provider_stream_event",
                "temperature",
                "max_tokens",
                "tool_choice",
                "reasoning",
                "thinking_budgets",
                "google_thinking",
                "project",
                "location",
                "cache_retention",
                "session_id",
            ],
            ProviderAdapter::PiMessages(_) => &[
                "api_key",
                "env",
                "headers",
                "identity",
                "timeout_ms",
                "signal",
                "http_transport",
                "max_retries",
                "max_retry_delay_ms",
                "on_payload",
                "on_response",
                "on_provider_stream_event",
                "temperature",
                "max_tokens",
                "tool_choice",
                "mid_convo",
                "reasoning",
                "cache_retention",
                "session_id",
                "debug",
            ],
            ProviderAdapter::VanoraMessage(_) => &[
                "api_key",
                "env",
                "headers",
                "identity",
                "timeout_ms",
                "signal",
                "http_transport",
                "max_retries",
                "max_retry_delay_ms",
                "on_payload",
                "on_response",
                "on_provider_stream_event",
                "temperature",
                "max_tokens",
                "tool_choice",
                "mid_convo",
                "reasoning",
                "cache_retention",
                "session_id",
                "prompt_cache_key",
                "disable_continuation",
                "model_speed",
                "service_tier",
                "responses_compaction",
                "transport",
            ],
            ProviderAdapter::OpenAiCodexResponses(_) => &[
                "api_key",
                "env",
                "headers",
                "identity",
                "timeout_ms",
                "signal",
                "max_retries",
                "max_retry_delay_ms",
                "websocket_connect_timeout_ms",
                "http_transport",
                "on_payload",
                "on_response",
                "on_provider_stream_event",
                "temperature",
                "max_tokens",
                "tool_choice",
                "mid_convo",
                "reasoning",
                "service_tier",
                "reasoning_summary",
                "text_verbosity",
                "transport",
                "cache_retention",
                "disable_continuation",
                "session_id",
            ],
            ProviderAdapter::AzureResponses(_) => &[
                "api_key",
                "env",
                "headers",
                "identity",
                "timeout_ms",
                "signal",
                "http_transport",
                "max_retries",
                "max_retry_delay_ms",
                "on_payload",
                "on_response",
                "on_provider_stream_event",
                "temperature",
                "max_tokens",
                "tool_choice",
                "mid_convo",
                "reasoning",
                "reasoning_summary",
                "sampling_params",
                "cache_retention",
                "session_id",
                "azure_api_version",
                "azure_resource_name",
                "azure_base_url",
                "azure_deployment_name",
            ],
            ProviderAdapter::Bedrock(_) => &[
                "api_key",
                "env",
                "headers",
                "identity",
                "timeout_ms",
                "max_retries",
                "max_retry_delay_ms",
                "signal",
                "on_payload",
                "on_response",
                "on_provider_stream_event",
                "request_metadata",
                "bearer_token",
                "region",
                "profile",
                "temperature",
                "max_tokens",
                "tool_choice",
                "reasoning",
                "thinking_budgets",
                "thinking_display",
                "interleaved_thinking",
                "cache_retention",
                "session_id",
            ],
            ProviderAdapter::Mistral(_) => &[
                "api_key",
                "signal",
                "headers",
                "identity",
                "timeout_ms",
                "max_retries",
                "max_retry_delay_ms",
                "http_transport",
                "on_payload",
                "on_response",
                "on_provider_stream_event",
                "temperature",
                "max_tokens",
                "tool_choice",
                "reasoning",
                "mistral_prompt_mode",
                "mistral_reasoning_effort",
                "cache_retention",
                "session_id",
            ],
            ProviderAdapter::PluginSeam(_) => &[
                "api_key",
                "env",
                "headers",
                "identity",
                "timeout_ms",
                "signal",
                "http_transport",
                "max_retries",
                "max_retry_delay_ms",
                "on_payload",
                "on_response",
                "on_provider_stream_event",
                "temperature",
                "max_tokens",
                "sampling_params",
                "tool_choice",
                "mid_convo",
                "reasoning",
                "cache_retention",
                "session_id",
            ],
        }
    }

    /// Request options that carry a user preference instead of a per-API
    /// capability. An adapter that cannot honor one keeps its default behavior;
    /// rejecting the request would break every provider except the one that
    /// implements the preference.
    const PREFERENCE_REQUEST_OPTIONS: &'static [&'static str] = &["transport"];

    /// Resolve `options` for a non-root request (side question, compaction
    /// summary, auto-review, or inherited subagent baseline) so `Persistent`
    /// stays scoped to the root conversation turn and falls back to this
    /// model's own default thinking level.
    pub(crate) fn downgrade_persistent_to_model_default(
        &self,
        options: &mut ProviderRequestOptions,
    ) {
        if options.reasoning == Some(ThinkingLevel::Persistent) {
            options.reasoning = self.model_record().map_or(
                Some(ThinkingLevel::Medium),
                ModelRecord::default_non_persistent_thinking_level,
            );
        }
    }

    fn is_active_persistent(&self, options: &ProviderRequestOptions) -> bool {
        if options.reasoning != Some(ThinkingLevel::Persistent) {
            return false;
        }
        match self.api {
            ChatApi::OpenAiResponses => self
                .model_record()
                .is_some_and(ModelRecord::supports_persistent),
            ChatApi::OpenAiCodexResponses => {
                super::agent::persistent::codex_budget(self, options).is_some()
            }
            _ => false,
        }
    }

    /// The options for a request made on the side of the conversation, from the conversation's
    /// own: no tool may be called, and no provider-side continuation state is read or written,
    /// so the side request neither joins the conversation nor disturbs the turn it runs beside.
    /// The session ID stays, so the request shares the conversation's prompt cache.
    pub(crate) fn side_request_options(
        &self,
        conversation: &ProviderRequestOptions,
    ) -> ProviderRequestOptions {
        let mut options = self.request_options_without_continuation(conversation);
        self.downgrade_persistent_to_model_default(&mut options);
        options.tool_choice = Some(ToolChoice::None);
        options.mid_convo = None;
        options.deferred = None;
        options
    }

    /// Send the complete request without adding its contents to a provider continuation.
    pub(crate) fn request_options_without_continuation(
        &self,
        options: &ProviderRequestOptions,
    ) -> ProviderRequestOptions {
        let mut options = options.clone();
        // A WebSocket keeps one conversation's continuation; plain SSE is stateless. Adapters
        // without a transport choice ignore the preference.
        options.transport = Some(PreferredTransport::Sse);
        if self
            .supported_request_option_names()
            .contains(&"disable_continuation")
        {
            options.disable_continuation = Some(true);
        }
        options
    }

    fn ensure_supported_request_options(&self, options: &ProviderRequestOptions) -> Result<()> {
        let supported = self.supported_request_option_names();
        let unsupported = options
            .non_default_option_names()
            .into_iter()
            .filter(|name| {
                !supported.contains(name) && !Self::PREFERENCE_REQUEST_OPTIONS.contains(name)
            })
            .collect::<Vec<_>>();
        if !unsupported.is_empty() {
            bail!(
                "provider API {} does not support request options: {}",
                self.api_name(),
                unsupported.join(", ")
            );
        }
        Ok(())
    }

    /// Provider-native effort the next request will carry in
    /// `providerThinkingLevel`, when the provider exposes one.
    pub(crate) fn provider_thinking_level(
        &self,
        options: &ProviderRequestOptions,
    ) -> Option<String> {
        match self.adapter.as_ref() {
            ProviderAdapter::OpenAiCodexResponses(provider) => {
                provider.configuration_update_effort(options)
            }
            ProviderAdapter::OpenAiResponses(provider) => {
                provider.configuration_update_effort(options)
            }
            _ => None,
        }
    }

    /// Starts fetching the account's plan quota when the provider reads one from an endpoint of
    /// its own and the last fetch has gone stale; the fetch runs in the background.
    pub(crate) fn refresh_plan_quota(&self) {
        if let Some(auth) = self.vanora_plan_auth.as_ref() {
            vanora_api::refresh_plan_quota(auth);
        }
        if let ProviderAdapter::OpenAiCodexResponses(provider) = self.adapter.as_ref() {
            provider.refresh_plan_quota();
        }
    }

    /// A future that reads the account's plan quota without a request, when the provider reads
    /// it from an endpoint of its own; `None` for providers that report it only with responses or
    /// not at all.
    pub(crate) fn plan_quota_fetch(
        &self,
    ) -> Option<futures_util::future::BoxFuture<'static, Option<crate::runtime::PlanQuota>>> {
        if let Some(auth) = self.vanora_plan_auth.as_ref() {
            return Some(vanora_api::plan_quota_fetch(auth));
        }
        match self.adapter.as_ref() {
            ProviderAdapter::OpenAiCodexResponses(provider) => provider.plan_quota_fetch(),
            _ => None,
        }
    }

    /// The account's plan quota as the provider last read it from its own endpoint, when it can
    /// read one. Providers that report the quota in their response headers are read by the
    /// agent from those instead.
    pub(crate) fn plan_quota(&self) -> Option<crate::runtime::PlanQuota> {
        if let Some(auth) = self.vanora_plan_auth.as_ref() {
            return vanora_api::plan_quota(auth);
        }
        match self.adapter.as_ref() {
            ProviderAdapter::OpenAiCodexResponses(provider) => provider.plan_quota(),
            _ => None,
        }
    }

    /// Identity of the request model used to decide which provider-specific
    /// signatures and replay metadata can be sent back on a later turn.
    pub(crate) fn history_identity(&self) -> (&str, &str, &str) {
        (&self.provider_id, self.api.as_str(), &self.model)
    }

    pub(crate) fn compat_flag(&self, name: &str) -> bool {
        self.model_record()
            .and_then(|record| record.compat.as_ref())
            .is_some_and(|c| c[name] == true)
    }

    pub(crate) fn supports_inline_instructions(&self) -> bool {
        self.supports_mid_convo_system_messages
            && matches!(
                self.api,
                ChatApi::OpenAiResponses
                    | ChatApi::AzureOpenAiResponses
                    | ChatApi::OpenAiCodexResponses
            )
    }

    /// Gemini's deferred bridge carries its argument object as a JSON string.
    pub(crate) fn tool_call_uses_json_string(&self) -> bool {
        matches!(
            self.api,
            ChatApi::GoogleGenerativeAi | ChatApi::GoogleInteractions | ChatApi::GoogleVertex
        )
    }

    pub(crate) fn supports_responses_search(&self) -> bool {
        matches!(
            self.api,
            ChatApi::OpenAiResponses
                | ChatApi::AzureOpenAiResponses
                | ChatApi::OpenAiCodexResponses
        ) && openai::responses_tool_support(
            self.model_record().and_then(|model| model.compat.as_ref()),
        ) != openai::ResponsesToolSupport::None
    }

    pub(crate) fn model_record(&self) -> Option<&ModelRecord> {
        self.model_record.as_deref()
    }

    pub(crate) fn shared_model_record(&self) -> Option<std::sync::Arc<ModelRecord>> {
        self.model_record.clone()
    }

    pub(crate) fn refresh_vanora_model(
        &mut self,
        kind: &ProviderKind,
        requested_api: Option<ChatApi>,
        api_key: &str,
        base_url: Option<&str>,
    ) -> Result<bool> {
        if kind.id() == vanora_api::ID
            && let Some(record) = vanora_model_record(api_key, &self.model)
            && Some(&record) != self.model_record()
        {
            *self = Self::new_with_model_record(
                kind.clone(),
                requested_api,
                (&self.model, Some(record)),
                api_key.to_owned(),
                base_url.map(str::to_owned),
                None,
                None,
            )?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Catalog context window of the request model; 0 when it is unknown.
    pub(crate) fn context_window(&self) -> u64 {
        self.model_record()
            .map_or(0, |record| record.context_window)
    }

    /// Catalog output ceiling of the request model; 0 when it is unknown.
    pub(crate) fn max_output_tokens(&self) -> u64 {
        self.model_record()
            .map_or(0, |record| record.max_output_tokens)
    }

    pub(crate) fn model_image_resize(
        &self,
    ) -> Option<&crate::runtime::model_catalog::ModelImageResizeOptions> {
        self.model_record()?
            .input_limits
            .as_ref()?
            .images
            .as_ref()?
            .resize
            .as_ref()
    }

    async fn resolve_dynamic_oauth_token(&self) -> Result<Option<String>> {
        let Some(source) = self.dynamic_oauth.as_ref() else {
            return Ok(None);
        };
        match source {
            DynamicOAuthSource::Vanora { session_id } => {
                credentials::live_vanora_token(session_id).await
            }
            DynamicOAuthSource::Stored { gateway } => {
                if credentials::stored_credential_type(&self.provider_id)?.as_deref()
                    != Some("oauth")
                {
                    return Ok(None);
                }
                credentials::resolve_pi_credential_token_for_gateway(
                    &self.provider_id,
                    gateway.as_deref(),
                )
                .await
            }
        }
    }

    fn supports_server_compaction(&self, options: &ProviderRequestOptions) -> bool {
        match self.adapter.as_ref() {
            ProviderAdapter::OpenAiCodexResponses(_) => self.provider_id == "openai-codex",
            ProviderAdapter::OpenAiResponses(provider) => {
                provider.supports_server_compaction(options)
            }
            ProviderAdapter::VanoraMessage(provider) => provider.supports_server_compaction(),
            _ => false,
        }
    }

    pub(crate) fn supports_inline_compaction(&self, options: &ProviderRequestOptions) -> bool {
        match self.adapter.as_ref() {
            ProviderAdapter::OpenAiResponses(provider) => {
                provider.supports_inline_compaction(options)
            }
            ProviderAdapter::VanoraMessage(provider) => provider.supports_inline_compaction(),
            _ => false,
        }
    }

    /// Run the provider's native server-side context compaction, if it has one.
    pub(crate) async fn compact_context(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
    ) -> Result<Option<ServerCompaction>> {
        let mut effective_options = options.clone();
        if options.api_key.is_none()
            && let Some(token) = self.resolve_dynamic_oauth_token().await?
        {
            effective_options.api_key = Some(SecretString::from(token));
        }
        if !self.supports_server_compaction(&effective_options) {
            return Ok(None);
        }
        match self.adapter.as_ref() {
            ProviderAdapter::OpenAiResponses(provider) => provider
                .compact_context(messages, system, tools, &effective_options)
                .await
                .map(Some),
            ProviderAdapter::OpenAiCodexResponses(provider) => {
                let mut on_text = |_text: &str| Ok(());
                provider
                    .compact_context(messages, system, tools, &effective_options, &mut on_text)
                    .await
                    .map(Some)
            }
            ProviderAdapter::VanoraMessage(provider) => provider
                .compact_context(messages, system, tools, &effective_options)
                .await
                .map(Some),
            _ => Ok(None),
        }
    }

    pub(crate) async fn complete<F>(
        &self,
        model: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut F,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()> + Send,
    {
        self.complete_with_stream_events(model, system, tools, options, on_text, &mut |_| Ok(()))
            .await
    }

    pub(crate) async fn complete_with_stream_events<F, E>(
        &self,
        model: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut F,
        on_stream_event: &mut E,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()> + Send,
        E: FnMut(AssistantStreamEvent) -> Result<()> + Send,
    {
        // Erase the caller's closure types here so the adapters are compiled
        // once instead of once per caller.
        // Compaction runs inside the active prompt. Keep the nested provider
        // future on the heap to bound stack usage on the same worker.
        Box::pin(self.complete_turn(
            model,
            system,
            tools,
            options,
            &ResponseInterrupt::default(),
            on_text,
            on_stream_event,
        ))
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn complete_turn(
        &self,
        model: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        interrupt: &ResponseInterrupt,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        let stream_started = AtomicBool::new(false);
        let stream_terminal = AtomicBool::new(false);
        let stream_callback_error = Mutex::new(None::<anyhow::Error>);
        let mut emit_stream_event = |event| {
            if stream_callback_error
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some()
            {
                return Err(anyhow::anyhow!(
                    "assistant stream event callback already failed"
                ));
            }
            match &event {
                AssistantStreamEvent::Start => stream_started.store(true, Ordering::Relaxed),
                AssistantStreamEvent::Done { .. } | AssistantStreamEvent::Error { .. } => {
                    stream_terminal.store(true, Ordering::Relaxed)
                }
                _ => {}
            }
            if let Err(error) = on_stream_event(event) {
                *stream_callback_error
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(error);
                return Err(anyhow::anyhow!("assistant stream event callback failed"));
            }
            Ok(())
        };
        let mut effective_options = options.clone();
        if options.api_key.is_none()
            && let Some(token) = self.resolve_dynamic_oauth_token().await?
        {
            effective_options.api_key = Some(SecretString::from(token));
        }
        if matches!(
            self.api,
            ChatApi::OpenAiCompletions | ChatApi::OpenAiResponses | ChatApi::AzureOpenAiResponses
        ) && (self.model_sampling_params.is_some()
            || self.model_sampling_params_by_thinking_level.is_some())
        {
            let mut sampling_params = self.model_sampling_params.clone().unwrap_or_default();
            let thinking_level = self.effective_sampling_thinking_level(options.reasoning);
            if let Some(level_params) = self
                .model_sampling_params_by_thinking_level
                .as_ref()
                .and_then(|levels| levels.get(thinking_level))
            {
                sampling_params.extend(level_params.clone());
            }
            if let Some(request_params) = &options.sampling_params {
                sampling_params.extend(request_params.clone());
            }
            effective_options.sampling_params =
                (!sampling_params.is_empty()).then_some(sampling_params);
        }
        // Pi's `buildBaseOptions` defaults `maxTokens` to the model's ceiling and
        // fits it into the context window. Pi Messages and Bedrock ConverseStream
        // handle caller-omitted max_tokens themselves (non-Claude Converse schemas
        // reject a maxTokens value the caller never requested).
        let context_window = self.context_window();
        let max_output_tokens = self.max_output_tokens();
        if !matches!(
            self.api,
            ChatApi::PiMessages | ChatApi::VanoraMessage | ChatApi::BedrockConverseStream
        ) && (effective_options.max_tokens.is_some() || max_output_tokens > 0)
        {
            let context_tokens = if context_window > 0 {
                estimate::estimate_context_tokens(model, system, tools)
            } else {
                0
            };
            if let Some(max_tokens) = estimate::resolve_base_max_tokens(
                context_window,
                context_tokens,
                max_output_tokens,
                effective_options.max_tokens.map(u64::from),
            ) {
                effective_options.max_tokens = Some(u32::try_from(max_tokens).unwrap_or(u32::MAX));
            }
        }
        // Adapters that cannot carry mid-conversation system messages receive the
        // updates folded into the leading prompt, so no instruction is dropped.
        // Chat Completions renders these inline for models that accept mid-conversation
        // system messages; every other request folds them into the leading prompt, which is
        // what pi-ai's collapseSystemMessages does for the rest.
        let keeps_mid_convo = matches!(
            self.api,
            ChatApi::OpenAiCompletions
                | ChatApi::AnthropicMessages
                | ChatApi::OpenAiResponses
                | ChatApi::AzureOpenAiResponses
                | ChatApi::OpenAiCodexResponses
                | ChatApi::PiMessages
                | ChatApi::VanoraMessage
        ) && self.supports_mid_convo_system_messages;
        let folded_system;
        let system = if !keeps_mid_convo
            && effective_options
                .mid_convo
                .as_ref()
                .is_some_and(|updates| !updates.is_empty())
        {
            let mut updates = effective_options.mid_convo.take().unwrap_or_default();
            folded_system = fold_mid_convo(system, &updates);
            // Client tool search uses a result item, independent of developer messages.
            if self.supports_responses_search()
                && updates.iter().all(|update| update.tools_removed.is_empty())
            {
                updates.retain(|update| !update.tools_added.is_empty());
                for update in &mut updates {
                    update.text.clear();
                    update.sections.clear();
                }
                effective_options.mid_convo = (!updates.is_empty()).then_some(updates);
            }
            folded_system.as_str()
        } else {
            system
        };
        let options = &effective_options;
        self.ensure_supported_request_options(options)?;
        let persistent_prompt;
        let system = if self.is_active_persistent(options) {
            persistent_prompt = format!("{system}\n\n{}", super::agent::PERSISTENT_INSTRUCTIONS);
            &persistent_prompt
        } else {
            system
        };

        let completion = match self.adapter.as_ref() {
            ProviderAdapter::OpenAiResponses(provider) => {
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        interrupt,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
            ProviderAdapter::OpenAiCompletions(provider) => {
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
            ProviderAdapter::OpenAiCodexResponses(provider) => {
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        interrupt,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
            ProviderAdapter::AzureResponses(provider) => {
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
            ProviderAdapter::Bedrock(provider) => {
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
            ProviderAdapter::Anthropic(provider) => {
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
            ProviderAdapter::GoogleGenAi(provider) => {
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
            ProviderAdapter::GoogleInteractions(provider) => {
                let projected;
                let tools = if tools.iter().any(|tool| tool.name == "tool_call") {
                    projected = tools
                        .iter()
                        .cloned()
                        .map(|mut tool| {
                            if tool.name == "tool_call" {
                                tool.description =
                                    google_genai::google_tool_description(&tool).to_owned();
                            }
                            tool
                        })
                        .collect::<Vec<_>>();
                    &projected
                } else {
                    tools
                };
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
            ProviderAdapter::GoogleVertex(provider) => {
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
            ProviderAdapter::Mistral(provider) => {
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
            ProviderAdapter::PiMessages(provider) => {
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
            ProviderAdapter::VanoraMessage(provider) => {
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
            ProviderAdapter::PluginSeam(provider) => {
                provider
                    .complete_with_stream_events(
                        model,
                        system,
                        tools,
                        options,
                        on_text,
                        &mut emit_stream_event,
                    )
                    .await
            }
        };
        drop(emit_stream_event);
        if let Some(error) = stream_callback_error
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return Err(error.context("assistant stream event callback"));
        }
        let mut completion = match completion {
            Ok(completion) => completion,
            Err(error) => {
                if stream_started.load(Ordering::Relaxed)
                    && !stream_terminal.load(Ordering::Relaxed)
                {
                    on_stream_event(AssistantStreamEvent::Error {
                        reason: "error".to_owned(),
                        message: format!("{error:#}"),
                    })?;
                }
                return Err(error);
            }
        };
        if let Some(usage) = &completion.usage {
            cache_trace::usage(options, usage);
        }
        let fallback_cost = match self.adapter.as_ref() {
            ProviderAdapter::Anthropic(provider) => completion
                .response_model
                .as_deref()
                .and_then(|response_model| provider.fallback_cost(response_model)),
            _ => None,
        };
        let cost_model = fallback_cost.as_ref().or(self.model_cost.as_ref());
        if let (Some(cost), Some(usage)) = (cost_model, completion.usage.as_mut()) {
            let reported_total = usage
                .cost
                .as_ref()
                .filter(|cost| cost.total_from_provider == Some(true))
                .map(|cost| cost.total);
            // Vanora publishes its own rates. Priority transport alone does not
            // establish that the gateway charges OpenAI's priority multiplier.
            let multiplier =
                if self.provider_id == vanora_api::ID && self.api == ChatApi::VanoraMessage {
                    1.0
                } else {
                    completion.cost_multiplier.unwrap_or(1.0)
                };
            let mut calculated = calculate_usage_cost(cost, usage, multiplier);
            if let Some(total) = reported_total {
                calculated.total = total;
                calculated.total_from_provider = Some(true);
            }
            usage.cost = Some(calculated);
        }
        if stream_started.load(Ordering::Relaxed) && !stream_terminal.load(Ordering::Relaxed) {
            if completion.error_message.is_some()
                || matches!(completion.stop_reason.as_deref(), Some("error" | "aborted"))
            {
                on_stream_event(AssistantStreamEvent::Error {
                    reason: completion
                        .stop_reason
                        .clone()
                        .unwrap_or_else(|| "error".to_owned()),
                    message: completion
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "Provider response failed".to_owned()),
                })?;
            } else {
                on_stream_event(AssistantStreamEvent::Done {
                    stop_reason: completion.stop_reason.clone(),
                    usage: completion.usage.clone(),
                })?;
            }
        }
        Ok(completion)
    }

    fn api_name(&self) -> &'static str {
        match self.adapter.as_ref() {
            ProviderAdapter::OpenAiResponses(_) => "openai-responses",
            ProviderAdapter::OpenAiCompletions(_) => "openai-completions",
            ProviderAdapter::OpenAiCodexResponses(_) => "openai-codex-responses",
            ProviderAdapter::AzureResponses(_) => "azure-openai-responses",
            ProviderAdapter::Bedrock(_) => "bedrock-converse-stream",
            ProviderAdapter::Anthropic(_) => "anthropic-messages",
            ProviderAdapter::GoogleGenAi(_) => "google-generative-ai",
            ProviderAdapter::GoogleInteractions(_) => "google-interactions",
            ProviderAdapter::GoogleVertex(_) => "google-vertex",
            ProviderAdapter::Mistral(_) => "mistral-conversations",
            ProviderAdapter::PiMessages(_) => "pi-messages",
            ProviderAdapter::VanoraMessage(_) => "vanora-message",
            ProviderAdapter::PluginSeam(_) => "plugin-seam",
        }
    }
}

fn calculate_usage_cost(
    model: &ModelCost,
    usage: &ProviderUsage,
    multiplier: f64,
) -> ProviderUsageCost {
    let input_tokens = usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
    let tier = model
        .tiers
        .iter()
        .filter(|tier| input_tokens > tier.input_tokens_above)
        .max_by_key(|tier| tier.input_tokens_above);
    // Pi replaces the complete rate object with the matching tier; it does not
    // mix individual tier fields with base rates. Catalog tiers are complete,
    // so a missing field in a custom tier means a zero rate, not a base fallback.
    let (input_rate, output_rate, cache_read_rate, cache_write_rate) = match tier {
        Some(tier) => (
            tier.input.unwrap_or_default(),
            tier.output.unwrap_or_default(),
            tier.cache_read.unwrap_or_default(),
            tier.cache_write.unwrap_or_default(),
        ),
        None => (
            model.input.unwrap_or_default(),
            model.output.unwrap_or_default(),
            model.cache_read.unwrap_or_default(),
            model.cache_write.unwrap_or_default(),
        ),
    };
    let cache_write_1h_tokens = usage.cache_write_1h_tokens.unwrap_or_default();
    let short_cache_write_tokens = usage
        .cache_write_tokens
        .saturating_sub(cache_write_1h_tokens);
    let input = input_rate * usage.input_tokens as f64 / 1_000_000.0 * multiplier;
    let output = output_rate * usage.output_tokens as f64 / 1_000_000.0 * multiplier;
    let cache_read = cache_read_rate * usage.cache_read_tokens as f64 / 1_000_000.0 * multiplier;
    let cache_write = (cache_write_rate * short_cache_write_tokens as f64
        + input_rate * 2.0 * cache_write_1h_tokens as f64)
        / 1_000_000.0
        * multiplier;
    ProviderUsageCost {
        input,
        output,
        cache_read,
        cache_write,
        total: input + output + cache_read + cache_write,
        total_from_provider: Some(false),
    }
}

pub(crate) fn apply_openrouter_reported_cost(usage: &mut ProviderUsage, raw: &serde_json::Value) {
    let is_valid_cost = |value: &serde_json::Value| {
        value
            .as_f64()
            .is_some_and(|cost| cost.is_finite() && cost >= 0.0)
    };
    let Some(cost) = raw.get("cost").filter(|cost| is_valid_cost(cost)) else {
        return;
    };
    let Some(cost) = cost.as_f64() else {
        return;
    };
    let Some(is_byok) = raw.get("is_byok").and_then(serde_json::Value::as_bool) else {
        return;
    };

    let total = if !is_byok {
        cost
    } else {
        let Some(details) = raw.get("cost_details") else {
            return;
        };
        let upstream = match details.get("upstream_inference_cost") {
            Some(value) if !value.is_null() => {
                if !is_valid_cost(value) {
                    return;
                }
                value.as_f64().unwrap_or_default()
            }
            Some(_) => {
                let Some(prompt) = details.get("upstream_inference_prompt_cost") else {
                    return;
                };
                let Some(completion) = details.get("upstream_inference_completions_cost") else {
                    return;
                };
                if !is_valid_cost(prompt) || !is_valid_cost(completion) {
                    return;
                }
                let upstream =
                    prompt.as_f64().unwrap_or_default() + completion.as_f64().unwrap_or_default();
                if !upstream.is_finite() {
                    return;
                }
                upstream
            }
            None => return,
        };
        let total = cost + upstream;
        if !total.is_finite() {
            return;
        }
        total
    };

    usage.cost = Some(ProviderUsageCost {
        total,
        total_from_provider: Some(true),
        ..ProviderUsageCost::default()
    });
}

/// Last-resort API endpoint when neither the model record nor the provider
/// configuration supplies a `baseUrl`. `models.json` overrides are resolved by
/// `ProviderKind::base_url` before this fallback.
fn default_base_url(api: ChatApi) -> Option<&'static str> {
    match api {
        ChatApi::OpenAiCompletions | ChatApi::OpenAiResponses => Some("https://api.openai.com/v1"),
        ChatApi::AnthropicMessages => Some("https://api.anthropic.com"),
        ChatApi::GoogleGenerativeAi | ChatApi::GoogleInteractions => {
            Some("https://generativelanguage.googleapis.com/v1beta")
        }
        ChatApi::MistralConversations => Some("https://api.mistral.ai"),
        ChatApi::PiMessages => Some("https://radius.pi.dev"),
        ChatApi::VanoraMessage => Some(vanora_api::BASE_URL),
        ChatApi::AzureOpenAiResponses
        | ChatApi::OpenAiCodexResponses
        | ChatApi::GoogleVertex
        | ChatApi::BedrockConverseStream
        | ChatApi::PluginSeam => None,
    }
}

/// Render one mid-conversation update the way pi-ai frames later system messages
/// (`renderSystemMessageUpdate` in `utils/text.ts`).
pub(crate) fn render_mid_convo_update(update: &request::MidConvoUpdate) -> String {
    let mut parts = Vec::new();
    if !update.text.is_empty() {
        parts.push(update.text.clone());
    }
    for (name, value) in &update.sections {
        parts.push(match value {
            None => format!("Removed system prompt section \"{name}\"."),
            Some(value) => format!("Updated system prompt section \"{name}\":\n\n{value}"),
        });
    }
    parts.join("\n\n")
}

/// Reconstruct the tool loadout declared at the start of the conversation from
/// the current loadout and this turn's mid-conversation changes. pi-ai's
/// transcript keeps every historical system message, while Vanora carries only
/// the current turn's delta; tools first introduced by a delta are therefore
/// not part of the initial loadout. A same-name addition/removal pair is a
/// redefinition and keeps the current declaration because the old definition is
/// no longer available in the request options.
fn initial_tool_loadout(
    tools: &[ToolSpec],
    updates: Option<&[request::MidConvoUpdate]>,
) -> Vec<ToolSpec> {
    let Some(updates) = updates else {
        return tools.to_vec();
    };
    let mut initial_names = tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect::<std::collections::HashSet<_>>();
    let mut removed_before_addition = std::collections::HashSet::new();
    for update in updates {
        let added_names = update
            .tools_added
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect::<std::collections::HashSet<_>>();
        for removed in &update.tools_removed {
            if !added_names.contains(removed.as_str()) {
                removed_before_addition.insert(removed.as_str());
            }
        }
        let redefined_here = update
            .tools_removed
            .iter()
            .map(String::as_str)
            .collect::<std::collections::HashSet<_>>();
        for added in &added_names {
            // A same-name addition/removal pair redefines an existing tool. Keep
            // the current declaration as the initial one because the previous
            // definition is no longer available in the request options.
            if !removed_before_addition.contains(added) && !redefined_here.contains(added) {
                initial_names.remove(*added);
            }
        }
    }
    tools
        .iter()
        .filter(|tool| initial_names.contains(&tool.name))
        .cloned()
        .collect()
}

/// Convert a Pi-style tool declaration carried by a mid-conversation update
/// back into the adapter-side tool shape.
pub(super) fn tool_spec_from_declaration(declaration: &Value) -> Result<ToolSpec> {
    let name = declaration
        .get("name")
        .and_then(Value::as_str)
        .context("tool declaration is missing a string name")?
        .to_owned();
    let description = declaration
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let input_schema = declaration
        .get("parameters")
        .cloned()
        .with_context(|| format!("tool declaration {name:?} is missing parameters"))?;
    let constrained_sampling = declaration
        .get("constrainedSampling")
        .and_then(Value::as_object)
        .and_then(
            |sampling| match sampling.get("type").and_then(Value::as_str) {
                Some("json_schema") => {
                    let strict = match sampling.get("strict").and_then(Value::as_str) {
                        Some("require") => StrictSampling::Require,
                        Some("prefer") | None => StrictSampling::Prefer,
                        Some(_) => return None,
                    };
                    Some(ConstrainedSampling::JsonSchema { strict })
                }
                Some("grammar") => {
                    let variants = sampling.get("variants").and_then(Value::as_object)?;
                    Some(ConstrainedSampling::Grammar {
                        openai_lark: variants
                            .get("openai_lark")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        openai_regex: variants
                            .get("openai_regex")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    })
                }
                _ => None,
            },
        );
    Ok(ToolSpec {
        name,
        description,
        input_schema,
        constrained_sampling,
        execution_mode: None,
    })
}

/// Fold mid-conversation updates into the leading prompt for APIs that cannot
/// express them inline, matching pi-ai's `collapseSystemMessages`.
fn fold_mid_convo(system: &str, updates: &[request::MidConvoUpdate]) -> String {
    let mut folded = system.to_owned();
    for update in updates {
        let text = render_mid_convo_update(update);
        if text.is_empty() {
            continue;
        }
        if !folded.is_empty() {
            folded.push_str("\n\n");
        }
        folded.push_str(&text);
    }
    folded
}

/// Materialize Cloudflare account/gateway placeholders from the resolved provider env.
///
/// Pi's `cloudflareStreams` wrapper rewrites the model base URL with
/// `resolveCloudflareModel` before dispatch and leaves a placeholder intact when
/// the corresponding env value is absent (`providers/cloudflare-stream.ts:9-17`).
fn resolve_cloudflare_placeholders(base_url: &str, env: Option<&ProviderEnv>) -> String {
    let Some(env) = env else {
        return base_url.to_owned();
    };
    let mut resolved = base_url.to_owned();
    for name in ["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_GATEWAY_ID"] {
        if let Some(value) = env.get(name) {
            resolved = resolved.replace(&format!("{{{name}}}"), value);
        }
    }
    resolved
}

fn normalize_base_url(base_url: Option<String>, api: ChatApi) -> Result<String> {
    let value = base_url.ok_or_else(|| {
        anyhow::anyhow!("API {api} requires a model endpoint; provide it with --base-url")
    })?;
    let parsed =
        reqwest::Url::parse(&value).with_context(|| format!("invalid base URL: {value}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        bail!("base URL must use http or https");
    }
    Ok(value.trim_end_matches('/').to_owned())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        future::Future,
        pin::Pin,
        sync::{Arc, Mutex},
    };

    use serde_json::{Value, json};

    use super::*;
    use crate::runtime::{
        AssistantStreamEvent, ImageContent, ProviderHttpRequest, ProviderHttpResponse,
        ProviderResponse, ProviderResponseBody, ProviderTransport, ThinkingLevel,
        model::Message,
        model_catalog::{ModelCapabilities, ModelCost, ModelRecord},
    };

    #[derive(Default)]
    struct CaptureTransport {
        requests: Mutex<Vec<ProviderHttpRequest>>,
    }

    impl ProviderTransport for CaptureTransport {
        fn send<'a>(
            &'a self,
            request: ProviderHttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>> {
            self.requests.lock().unwrap().push(request);
            Box::pin(async move {
                let (sender, body) = ProviderResponseBody::channel(1);
                drop(sender);
                Ok(ProviderHttpResponse {
                    metadata: ProviderResponse {
                        status: 200,
                        status_text: None,
                        headers: BTreeMap::new(),
                    },
                    body,
                })
            })
        }
    }

    fn configured_model(api: ChatApi) -> ModelRecord {
        let mut thinking_level_map = BTreeMap::new();
        thinking_level_map.insert("high".to_owned(), Some("custom-high".to_owned()));
        ModelRecord {
            provider: "custom".to_owned(),
            id: "custom-model".to_owned(),
            name: "Custom Model".to_owned(),
            api: api.as_str().to_owned(),
            base_url: Some("https://example.test/v1".to_owned()),
            context_window: 128_000,
            max_output_tokens: 16_384,
            capabilities: ModelCapabilities {
                input_modalities: vec!["text".to_owned(), "image".to_owned()],
                output_modalities: vec!["text".to_owned()],
                reasoning: true,
                tools: Some(true),
                structured_output: Some(true),
            },
            cost: ModelCost::default(),
            thinking_level_map: Some(thinking_level_map),
            prompt_cache: None,
            input_limits: None,
            headers: BTreeMap::new(),
            compat: Some(json!({
                "supportsReasoningEffort": true,
                "thinkingFormat": "openai",
                "supportsMidConvoSystemMessages": true
            })),
            extra: BTreeMap::new(),
        }
    }

    fn configured_client(api: ChatApi) -> (ProviderClient, Arc<CaptureTransport>) {
        configured_client_with_compat(api, configured_model(api).compat.unwrap_or_default())
    }

    fn configured_client_with_compat(
        api: ChatApi,
        compat: Value,
    ) -> (ProviderClient, Arc<CaptureTransport>) {
        configured_client_at(api, "https://example.test/v1", compat)
    }

    /// A custom provider from models.json, as a user points one at any endpoint.
    fn configured_client_at(
        api: ChatApi,
        base_url: &str,
        compat: Value,
    ) -> (ProviderClient, Arc<CaptureTransport>) {
        let transport = Arc::new(CaptureTransport::default());
        let mut model = configured_model(api);
        model.base_url = Some(base_url.to_owned());
        model.compat = Some(compat);
        let kind = ProviderKind::with_runtime(
            None,
            ConfiguredProviderRuntime {
                id: "custom".to_owned(),
                name: Some("Custom".to_owned()),
                base_url: Some(base_url.to_owned()),
                api_key: None,
                api: None,
                headers: BTreeMap::new(),
                auth_header: false,
                models: vec![model],
            },
        );
        let client = ProviderClient::new(
            kind,
            None,
            "custom-model",
            "test-key".to_owned(),
            None,
            None,
            None,
        )
        .expect("configured provider client");
        (client, transport)
    }

    fn tool(name: &str, description: &str) -> crate::runtime::model::ToolSpec {
        crate::runtime::model::ToolSpec {
            name: name.to_owned(),
            description: description.to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            }),
            constrained_sampling: None,
            execution_mode: None,
        }
    }

    async fn capture_request(
        api: ChatApi,
        compat: Value,
        tools: &[crate::runtime::model::ToolSpec],
        options: ProviderRequestOptions,
    ) -> (Value, BTreeMap<String, String>) {
        capture_history(api, compat, tools, options, &[Message::User("go".into())]).await
    }

    async fn capture_history(
        api: ChatApi,
        compat: Value,
        tools: &[crate::runtime::model::ToolSpec],
        options: ProviderRequestOptions,
        history: &[Message],
    ) -> (Value, BTreeMap<String, String>) {
        let (client, transport) = configured_client_with_compat(api, compat);
        capture_client_history(&client, transport, tools, options, history).await
    }

    async fn capture_client_history(
        client: &ProviderClient,
        transport: Arc<CaptureTransport>,
        tools: &[crate::runtime::model::ToolSpec],
        options: ProviderRequestOptions,
        history: &[Message],
    ) -> (Value, BTreeMap<String, String>) {
        let options = ProviderRequestOptions {
            http_transport: Some(transport.clone()),
            ..options
        };
        let mut on_text = |_: &str| Ok(());
        let mut on_event = |_: AssistantStreamEvent| Ok(());
        let _ = client
            .complete_with_stream_events(
                history,
                "base system",
                tools,
                &options,
                &mut on_text,
                &mut on_event,
            )
            .await;
        let requests = transport.requests.lock().unwrap();
        let request = requests.first().expect("captured provider request");
        let raw_body = request.body.as_deref().expect("request body");
        let body = if request.headers.get("content-encoding").map(String::as_str) == Some("zstd") {
            let decoded = zstd::bulk::decompress(raw_body, 10 * 1024 * 1024)
                .expect("decompress provider request");
            serde_json::from_slice(&decoded)
        } else {
            serde_json::from_slice(raw_body)
        }
        .expect("request JSON");
        (body, request.headers.clone())
    }

    fn image_message() -> Vec<Message> {
        vec![Message::UserWithImages {
            text: "inspect this".to_owned(),
            images: vec![ImageContent {
                kind: "image".to_owned(),
                data: "aGVsbG8=".to_owned(),
                mime_type: "image/png".to_owned(),
            }],
            timestamp: 0,
            author: None,
            room_class: None,
        }]
    }

    async fn captured_body(api: ChatApi) -> Value {
        let mut compat = configured_model(api).compat.unwrap();
        let responses = api == ChatApi::OpenAiResponses;
        if responses {
            compat["supportsMidConvoEffort"] = json!(true);
        }
        let (client, transport) = configured_client_with_compat(api, compat);
        let options = ProviderRequestOptions {
            http_transport: Some(transport.clone()),
            reasoning: Some(ThinkingLevel::High),
            text_verbosity: responses.then(|| "low".to_owned()),
            sampling_params: responses.then(|| {
                BTreeMap::from([("text".into(), json!({"format":{"type":"json_object"}}))])
            }),
            model_speed: responses.then_some(crate::runtime::ModelSpeed::Fast),
            mid_convo: Some(vec![MidConvoUpdate {
                text: "late instruction".to_owned(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let mut on_text = |_: &str| Ok(());
        let mut on_event = |_: AssistantStreamEvent| Ok(());
        let _ = client
            .complete_with_stream_events(
                &image_message(),
                "base system",
                &[],
                &options,
                &mut on_text,
                &mut on_event,
            )
            .await;
        let requests = transport.requests.lock().unwrap();
        let request = requests.first().expect("captured provider request");
        serde_json::from_slice(request.body.as_deref().expect("request body"))
            .expect("request JSON")
    }

    #[tokio::test]
    async fn configured_model_capabilities_reach_completions_request() {
        let body = captured_body(ChatApi::OpenAiCompletions).await;
        assert_eq!(body["reasoning_effort"], "custom-high");

        let messages = body["messages"].as_array().expect("messages");
        let user = messages
            .iter()
            .find(|message| message["role"] == "user")
            .expect("user message");
        let parts = user["content"].as_array().expect("user content parts");
        assert!(parts.iter().any(|part| {
            part["type"] == "image_url"
                && part["image_url"]["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("data:image/png;base64,"))
        }));
        assert_eq!(messages[0]["content"], "base system");
        assert!(messages.iter().skip(1).any(|message| {
            matches!(message["role"].as_str(), Some("developer" | "system"))
                && message["content"] == "late instruction"
        }));
    }

    #[tokio::test]
    async fn configured_model_capabilities_reach_responses_request() {
        let body = captured_body(ChatApi::OpenAiResponses).await;
        assert_eq!(body["reasoning"]["effort"], "custom-high");
        assert_eq!(body["text"]["verbosity"], "low");
        assert_eq!(body["text"]["format"]["type"], "json_object");
        assert_eq!(body["service_tier"], "priority");

        let input = body["input"].as_array().expect("input");
        assert!(
            !input
                .iter()
                .any(|item| item["type"] == "configuration_update")
        );
        assert!(input.iter().any(|item| {
            item["content"].as_array().is_some_and(|parts| {
                parts.iter().any(|part| {
                    part["type"] == "input_image"
                        && part["image_url"]
                            .as_str()
                            .is_some_and(|url| url.starts_with("data:image/png;base64,"))
                })
            })
        }));
        assert_eq!(input[0]["content"], "base system");
        assert!(input.iter().skip(1).any(|item| {
            matches!(item["role"].as_str(), Some("developer" | "system"))
                && item["content"] == "late instruction"
        }));
    }

    fn all_chat_apis() -> [ChatApi; 12] {
        [
            ChatApi::OpenAiCompletions,
            ChatApi::OpenAiResponses,
            ChatApi::AzureOpenAiResponses,
            ChatApi::OpenAiCodexResponses,
            ChatApi::AnthropicMessages,
            ChatApi::BedrockConverseStream,
            ChatApi::GoogleGenerativeAi,
            ChatApi::GoogleInteractions,
            ChatApi::GoogleVertex,
            ChatApi::MistralConversations,
            ChatApi::PiMessages,
            ChatApi::VanoraMessage,
        ]
    }

    #[test]
    fn compaction_summary_and_provider_retry_options_are_accepted_by_every_api() {
        let options = ProviderRequestOptions {
            transport: Some(PreferredTransport::WebsocketCached),
            cache_retention: Some(CacheRetention::None),
            session_id: Some("compaction-routing-id".to_owned()),
            max_retries: Some(2),
            max_retry_delay_ms: Some(5_000),
            timeout_ms: Some(30_000),
            ..Default::default()
        };
        for api in all_chat_apis() {
            let (client, _) = configured_client(api);
            client
                .ensure_supported_request_options(&options)
                .unwrap_or_else(|error| panic!("{api:?} rejected shared options: {error:#}"));
        }
    }

    /// Never answers, or answers at once and then streams for longer than the request timeout.
    struct SlowTransport {
        answers: bool,
        delivered: Arc<AtomicBool>,
    }

    impl ProviderTransport for SlowTransport {
        fn send<'a>(
            &'a self,
            _request: ProviderHttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>> {
            Box::pin(async move {
                if !self.answers {
                    std::future::pending::<()>().await;
                }
                let (sender, body) = ProviderResponseBody::channel(1);
                let delivered = self.delivered.clone();
                tokio::spawn(async move {
                    for _ in 0..3 {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        if sender
                            .send(Ok(b": still working\n\n".to_vec()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    delivered.store(true, Ordering::Relaxed);
                });
                Ok(ProviderHttpResponse {
                    metadata: ProviderResponse {
                        status: 200,
                        status_text: None,
                        headers: BTreeMap::new(),
                    },
                    body,
                })
            })
        }
    }

    // A long answer streams for longer than the request timeout. Cutting it off discards what
    // arrived, and the retry starts from the beginning and is cut off again.
    #[tokio::test(start_paused = true)]
    async fn the_request_timeout_ends_when_the_answer_starts() {
        for api in all_chat_apis() {
            // Bedrock requests go through the AWS SDK instead of the injected transport.
            if api == ChatApi::BedrockConverseStream {
                continue;
            }
            for answers in [false, true] {
                let (client, _) = configured_client(api);
                let delivered = Arc::new(AtomicBool::new(false));
                let options = ProviderRequestOptions {
                    api_key: (api == ChatApi::OpenAiCodexResponses)
                        .then(|| SecretString::from(codex_jwt("acct-1", "timeout"))),
                    http_transport: Some(Arc::new(SlowTransport {
                        answers,
                        delivered: delivered.clone(),
                    })),
                    transport: Some(PreferredTransport::Sse),
                    timeout_ms: Some(500),
                    max_retries: Some(0),
                    ..Default::default()
                };
                let mut on_text = |_: &str| Ok(());
                let result = client
                    .complete(
                        &[Message::User("go".into())],
                        "",
                        &[],
                        &options,
                        &mut on_text,
                    )
                    .await;
                let failure = match result {
                    Ok(completion) => completion.error_message.unwrap_or_default(),
                    Err(error) => format!("{error:#}"),
                };
                assert_eq!(
                    delivered.load(Ordering::Relaxed),
                    answers,
                    "{api:?} cut off an answer that was still arriving: {failure}"
                );
                assert_eq!(
                    failure.contains("timed out"),
                    !answers,
                    "{api:?}: {failure}"
                );
            }
        }
    }

    #[test]
    fn a_request_without_continuation_keeps_the_conversation_options() {
        let conversation = ProviderRequestOptions {
            transport: Some(PreferredTransport::WebsocketCached),
            max_retries: Some(2),
            session_id: Some("test-session".to_owned()),
            ..Default::default()
        };
        for api in [
            ChatApi::OpenAiResponses,
            ChatApi::OpenAiCodexResponses,
            ChatApi::AnthropicMessages,
        ] {
            let (client, _) = configured_client(api);
            let request = client.request_options_without_continuation(&conversation);
            assert_eq!(request.transport, Some(PreferredTransport::Sse));
            assert_eq!(request.max_retries, conversation.max_retries);
            assert_eq!(request.session_id, conversation.session_id);
            assert_eq!(request.disable_continuation, Some(true));
            client.ensure_supported_request_options(&request).unwrap();
        }
        assert_eq!(
            conversation.transport,
            Some(PreferredTransport::WebsocketCached)
        );
        assert_eq!(conversation.disable_continuation, None);
    }

    #[test]
    fn unsupported_capability_options_still_fail() {
        let (client, _) = configured_client(ChatApi::MistralConversations);
        let options = ProviderRequestOptions {
            service_tier: Some("priority".to_owned()),
            ..Default::default()
        };
        let error = client
            .ensure_supported_request_options(&options)
            .expect_err("Mistral cannot use service tiers");
        assert!(error.to_string().contains("service_tier"), "{error:#}");
    }

    #[tokio::test]
    async fn codex_responses_uses_model_and_explicit_output_limits() {
        for max_tokens in [None, Some(32)] {
            let (body, _) = capture_request(
                ChatApi::OpenAiCodexResponses,
                json!({}),
                &[],
                ProviderRequestOptions {
                    api_key: Some(SecretString::from(codex_jwt("acct-1", "output-limit"))),
                    max_tokens,
                    transport: Some(PreferredTransport::Sse),
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(body["max_output_tokens"], max_tokens.unwrap_or(16_384));
        }
    }

    #[tokio::test]
    async fn session_id_reaches_completions_responses_anthropic_and_mistral() {
        let session_id = "session-routing-id";
        let compat = json!({
            "promptCacheKeyMode": "enabled",
            "supportsLongCacheRetention": true,
            "sendSessionAffinityHeaders": true,
            "sessionAffinityFormat": "openai"
        });

        let (completions, completions_headers) = capture_request(
            ChatApi::OpenAiCompletions,
            compat.clone(),
            &[],
            ProviderRequestOptions {
                session_id: Some(session_id.to_owned()),
                cache_retention: Some(CacheRetention::Short),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(completions["prompt_cache_key"], session_id);
        assert_eq!(completions_headers["x-client-request-id"], session_id);

        let (responses, responses_headers) = capture_request(
            ChatApi::OpenAiResponses,
            compat.clone(),
            &[],
            ProviderRequestOptions {
                session_id: Some(session_id.to_owned()),
                cache_retention: Some(CacheRetention::Short),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(responses["prompt_cache_key"], session_id);
        assert_eq!(responses_headers["session-id"], session_id);
        assert_eq!(responses_headers["x-client-request-id"], session_id);

        for api in [
            ChatApi::OpenAiCompletions,
            ChatApi::OpenAiResponses,
            ChatApi::AzureOpenAiResponses,
            ChatApi::MistralConversations,
        ] {
            for retention in [CacheRetention::Short, CacheRetention::None] {
                let (body, headers) = capture_request(
                    api,
                    compat.clone(),
                    &[],
                    ProviderRequestOptions {
                        session_id: Some(session_id.into()),
                        prompt_cache_key: Some("shared-prefix".into()),
                        cache_retention: Some(retention),
                        ..Default::default()
                    },
                )
                .await;
                let expected = (retention == CacheRetention::Short).then_some("shared-prefix");
                assert_eq!(body["prompt_cache_key"].as_str(), expected, "{api:?}");
                if api == ChatApi::OpenAiResponses && expected.is_some() {
                    assert_eq!(headers["session-id"], session_id);
                }
            }
        }

        let (anthropic, anthropic_headers) = capture_request(
            ChatApi::AnthropicMessages,
            json!({
                "sendSessionAffinityHeaders": true,
                "sessionAffinityFormat": "openai"
            }),
            &[],
            ProviderRequestOptions {
                session_id: Some(session_id.to_owned()),
                cache_retention: Some(CacheRetention::Short),
                ..Default::default()
            },
        )
        .await;
        assert!(anthropic.get("messages").is_some());
        assert_eq!(anthropic_headers["x-session-affinity"], session_id);

        let (mistral, mistral_headers) = capture_request(
            ChatApi::MistralConversations,
            json!({}),
            &[],
            ProviderRequestOptions {
                session_id: Some(session_id.to_owned()),
                cache_retention: Some(CacheRetention::Short),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(mistral["prompt_cache_key"], session_id);
        assert_eq!(mistral_headers["x-affinity"], session_id);
        for api in [
            ChatApi::OpenAiResponses,
            ChatApi::OpenAiCompletions,
            ChatApi::AzureOpenAiResponses,
            ChatApi::MistralConversations,
        ] {
            let (body, _) = capture_request(
                api,
                json!({"promptCacheKeyMode":"disabled"}),
                &[],
                ProviderRequestOptions {
                    session_id: Some(session_id.into()),
                    prompt_cache_key: Some("shared-prefix".into()),
                    ..Default::default()
                },
            )
            .await;
            assert!(body.get("prompt_cache_key").is_none(), "{api:?}");
        }
    }

    // A replay made from a saved session has no in-memory tool delta. The request
    // must still start with exactly the same system prompt and declarations.
    #[tokio::test]
    async fn search_guidance_preserves_the_request_prefix_across_resume_and_fork() -> Result<()> {
        use crate::runtime::{
            AgentSession, SessionForkPosition, SessionStore,
            classifier::test_support::{MockResponse, MockTransport},
            session_tree::branch_navigation_tests::run_config,
        };
        let dir = tempfile::tempdir()?;
        let store = SessionStore::project(dir.path());
        let mut config = run_config(dir.path());
        let mut model = configured_model(ChatApi::OpenAiResponses);
        model.id = config.model.clone();
        model.provider = config.provider.id().into();
        model.compat = Some(
            json!({"supportsMidConvoSystemMessages":true,"supportsNativeToolSearch":true,"supportsForkPromptCache":true}),
        );
        config.provider = config.provider.with_discovered_models(vec![model]);
        let response = |item: Value| {
            MockResponse::new(
                200,
                format!(
                    "data: {}\n\ndata: {}\n\n",
                    json!({"type":"response.output_item.done","output_index":0,"item":item}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[item]}})
                ),
            )
        };
        let answer = || {
            response(
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}),
            )
        };
        let transport = MockTransport::with_responses(vec![
            response(
                json!({"type":"tool_search_call","execution":"client","call_id":"search","arguments":{"query":"agent"}}),
            ),
            answer(),
            answer(),
            answer(),
            answer(),
        ]);
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::create(config.clone(), store.clone())?;
        let id = session.session_id().unwrap();
        session.prompt("find agent".into(), &mut |_| Ok(())).await?;
        drop(session);
        let mut session = AgentSession::resume(config.clone(), store, id)?;
        session.prompt("continue".into(), &mut |_| Ok(())).await?;
        let fork = session.fork_session(None, SessionForkPosition::At).await?;
        session.prompt("branch".into(), &mut |_| Ok(())).await?;
        session.new_session(Some(&fork.session_id.to_string()))?;
        session.prompt("fresh".into(), &mut |_| Ok(())).await?;
        let first = transport.request_body(0);
        assert_eq!(first["prompt_cache_key"], id.to_string());
        let mut previous = first["input"].as_array().unwrap().clone();
        for turn in 1..=3 {
            let body = transport.request_body(turn);
            let input = body["input"].as_array().unwrap();
            assert!(
                input.starts_with(&previous),
                "prefix changed on turn {turn}"
            );
            assert_eq!(body["tools"], first["tools"]);
            assert_eq!(body.to_string().matches("<available_subagents>").count(), 1);
            assert_eq!(body["prompt_cache_key"], id.to_string());
            previous = input.clone();
        }
        assert_ne!(fork.session_id, id);
        assert_eq!(
            transport.request_body(4)["prompt_cache_key"],
            session.session_id().unwrap().to_string()
        );
        Ok(())
    }

    fn search_history(name: &str) -> [Message; 4] {
        let call = crate::runtime::model::ToolCall {
            id: "call_lookup".into(),
            name: "tool_search".into(),
            input: json!({"query":name}),
            arguments_error: None,
        };
        [Message::User("go".into()),
            Message::Assistant { text: String::new(), tool_calls: vec![call], usage: None, stop_reason: Some("toolUse".into()), response_id: None, replay: None },
            Message::ToolResult { id:"call_lookup".into(), content:"loaded".into(), is_error:false,
                replay:Some(serde_json::from_value(json!({"toolCallId":"call_lookup","toolName":"tool_search","details":{"loaded":[name]},"content":[],"timestamp":1,"isError":false})).unwrap()) },
            Message::User("continue".into())]
    }

    #[tokio::test]
    async fn vanora_message_preserves_optional_tool_parameters() -> Result<()> {
        let update = crate::runtime::tools::definitions()
            .into_iter()
            .find(|tool| tool.name == "team_task_update")
            .unwrap();
        let history = search_history(&update.name);
        let tools = [tool("tool_search", "Find tools"), update];
        let mut model = configured_model(ChatApi::VanoraMessage);
        model.provider = VANORA_PROVIDER_ID.into();
        let client = ProviderClient::new_with_model_record(
            ProviderKind {
                spec: get_provider(VANORA_PROVIDER_ID),
                configured: None,
            },
            None,
            ("custom-model", Some(model)),
            "test-key".into(),
            None,
            None,
            None,
        )?;
        let (body, _) = capture_client_history(
            &client,
            Arc::default(),
            &tools,
            ProviderRequestOptions::default(),
            &history,
        )
        .await;
        let definition = body["context"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["name"] == "team_task_update")
            .unwrap();
        assert_eq!(definition["parameters"]["required"], json!(["id"]));
        assert!(definition.get("strict").is_none());
        Ok(())
    }

    /// Every built-in tool a session can offer, including the desktop tool that
    /// only a workspace with a configured desktop declares.
    fn builtin_tools() -> Result<Vec<crate::runtime::model::ToolSpec>> {
        let mut tools = crate::runtime::tools::definitions_for_with_plugins(None, None, true)?;
        tools.extend([
            crate::runtime::tools::host_coordination::definition(),
            crate::runtime::browser_use::definition(),
            crate::runtime::agent::persistent::clock_spec(),
        ]);
        let directory = tempfile::tempdir()?;
        let workspace = dunce::canonicalize(directory.path())?;
        let config = workspace.join("computer-use.json");
        let desktop =
            json!({"workspace": workspace, "helper": std::env::current_exe()?, "args": []});
        std::fs::write(
            &config,
            serde_json::to_vec(&json!({"testDesktops": {"fixture": desktop}}))?,
        )?;
        let control = crate::runtime::ComputerUseControl::default();
        control.install_test_config(config);
        let desktop =
            crate::runtime::computer_use::DesktopTool::for_workspace(&workspace, control)?
                .context("configured test desktop")?;
        tools.push(desktop.definition(true));
        Ok(tools)
    }

    /// Function declarations anywhere in a request body. Responses puts the name and
    /// parameters on the tool; Chat Completions nests them under `function`.
    fn declared_functions(value: &Value, declared: &mut Vec<(String, Value)>) {
        match value {
            Value::Array(items) => {
                for item in items {
                    declared_functions(item, declared);
                }
            }
            Value::Object(object) => {
                if object.get("type").and_then(Value::as_str) == Some("function") {
                    let function = object.get("function").unwrap_or(value);
                    if let (Some(name), Some(parameters)) =
                        (function["name"].as_str(), function.get("parameters"))
                    {
                        declared.push((name.to_owned(), parameters.clone()));
                        return;
                    }
                }
                for item in object.values() {
                    declared_functions(item, declared);
                }
            }
            _ => {}
        }
    }

    /// Argument names a schema accepts, including those only its top-level
    /// alternatives define.
    fn accepted_arguments(schema: &Value) -> std::collections::BTreeSet<String> {
        let mut names = schema["properties"]
            .as_object()
            .into_iter()
            .flat_map(|properties| properties.keys().cloned())
            .collect::<std::collections::BTreeSet<_>>();
        for key in ["oneOf", "anyOf", "allOf"] {
            for variant in schema[key].as_array().into_iter().flatten() {
                names.extend(accepted_arguments(variant));
            }
        }
        names
    }

    /// OpenAI's Chat Completions API rejects a function whose parameters have a
    /// combinator at the top level, strict or not ("Invalid schema for function 'edit':
    /// schema must have type 'object' and not have 'oneOf'/'anyOf'/'allOf'/'enum'/'const'/
    /// 'not' at the top level"), so one such tool fails every request that offers it.
    /// What it receives still declares every argument the tool accepts. OpenAI's
    /// Responses API and a local OpenAI-compatible server accept the combinators and
    /// receive each schema as the tool defines it.
    #[tokio::test]
    async fn openai_chat_completions_tool_parameters_have_no_top_level_combinators() -> Result<()> {
        const COMBINATORS: [&str; 6] = ["oneOf", "anyOf", "allOf", "enum", "const", "not"];
        let tools = builtin_tools()?;
        let expected_names = tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        // Chat Completions declares a later addition from its neutral declaration.
        let compat = json!({"supportsMidConvoToolAdditions": true});
        for (api, base_url, rejects_combinators) in [
            (
                ChatApi::OpenAiCompletions,
                "https://api.openai.com/v1",
                true,
            ),
            (ChatApi::OpenAiResponses, "https://api.openai.com/v1", false),
            (
                ChatApi::OpenAiCompletions,
                "http://127.0.0.1:8080/v1",
                false,
            ),
        ] {
            let (client, transport) = configured_client_at(api, base_url, compat.clone());
            let options = ProviderRequestOptions {
                mid_convo: Some(vec![MidConvoUpdate {
                    tools_added: tools.iter().map(pi_tool_definition).collect(),
                    ..Default::default()
                }]),
                ..Default::default()
            };
            let (body, _) = capture_client_history(
                &client,
                transport,
                &tools,
                options,
                &[Message::User("go".into())],
            )
            .await;
            let mut declared = Vec::new();
            declared_functions(&body, &mut declared);
            assert_eq!(
                declared
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<std::collections::BTreeSet<_>>(),
                expected_names,
                "{api} at {base_url}"
            );
            for (name, parameters) in &declared {
                let tool = tools.iter().find(|tool| tool.name == *name).unwrap();
                if !rejects_combinators {
                    assert_eq!(parameters, &tool.input_schema, "{name}");
                    continue;
                }
                assert_eq!(parameters["type"], "object", "{api} {name}: {parameters}");
                for key in COMBINATORS {
                    assert!(
                        parameters.get(key).is_none(),
                        "{api} declares {name} with a top-level {key}: {parameters}"
                    );
                }
                let missing = accepted_arguments(&tool.input_schema)
                    .difference(&accepted_arguments(parameters))
                    .cloned()
                    .collect::<Vec<_>>();
                assert!(
                    missing.is_empty(),
                    "{api} drops {name} arguments {missing:?}"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn responses_search_replays_at_discovery_after_the_delta_expires() {
        let search = tool("tool_search", "Find tools");
        let added = tool("inspect", "Inspect");
        let history = search_history("inspect");
        for compat in [
            json!({"supportsToolSearch":true}),
            json!({"supportsNativeToolSearch":true}),
            json!({"supportsAdditionalTools":true,"supportsMidConvoSystemMessages":true}),
        ] {
            let native = compat["supportsNativeToolSearch"] == true;
            let additional = compat["supportsAdditionalTools"] == true;
            let mut previous = Vec::new();
            let mut initial = None;
            let tools = [search.clone(), added.clone()];
            for n in [1, 3, 4] {
                let options = ProviderRequestOptions {
                    mid_convo: (n == 3).then(|| {
                        vec![MidConvoUpdate {
                            tools_added: vec![pi_tool_definition(&added)],
                            ..Default::default()
                        }]
                    }),
                    ..Default::default()
                };
                let (body, _) = capture_history(
                    ChatApi::OpenAiResponses,
                    compat.clone(),
                    &tools[..if n == 1 { 1 } else { 2 }],
                    options,
                    &history[..n],
                )
                .await;
                assert_eq!(
                    &body["tools"],
                    initial.get_or_insert_with(|| body["tools"].clone())
                );
                let input = body["input"].as_array().unwrap();
                assert!(input.starts_with(&previous));
                if n > 1 && additional {
                    let batch = input
                        .iter()
                        .position(|v| {
                            v["type"] == "additional_tools" && v["tools"][0]["name"] == "inspect"
                        })
                        .expect("discovery batch");
                    assert_eq!(input[batch - 1]["role"], "developer");
                    assert_eq!(
                        input
                            .iter()
                            .filter(|v| v["type"] == "additional_tools")
                            .count(),
                        2
                    );
                } else if n > 1 {
                    let outputs = input
                        .iter()
                        .filter(|v| v["type"] == "tool_search_output")
                        .collect::<Vec<_>>();
                    assert_eq!(outputs.len(), 1);
                    assert_eq!(outputs[0]["tools"][0]["name"], "inspect");
                    if native {
                        assert_eq!(body["tools"][0]["type"], "tool_search");
                        assert_eq!(outputs[0]["call_id"], "call_lookup");
                        assert_eq!(input[2]["type"], "tool_search_call");
                        assert_eq!(input[2]["arguments"], json!({"query":"inspect"}));
                    }
                }
                previous = input.clone();
            }
            // Restoring a search result cannot restore a revoked tool.
            let (body, _) = capture_history(
                ChatApi::OpenAiResponses,
                compat,
                std::slice::from_ref(&search),
                ProviderRequestOptions::default(),
                &history,
            )
            .await;
            assert!(!body.to_string().contains(r#""name":"inspect""#));
            if native {
                assert!(
                    body["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|item| item["type"] == "tool_search_output"
                            && item["call_id"] == "call_lookup"
                            && item["tools"] == json!([]))
                );
            }
        }
        // A durable run can choose local dispatch even on a native-capable connection.
        // Replacing its search output with a native batch would lose the schema text.
        let (body, _) = capture_history(
            ChatApi::OpenAiResponses,
            json!({"supportsNativeToolSearch":true}),
            &[search, tool("tool_call", "Call a discovered tool")],
            ProviderRequestOptions::default(),
            &history,
        )
        .await;
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "tool_search");
        assert!(body["input"].as_array().unwrap().iter().any(|item| {
            item["type"] == "function_call_output" && item["call_id"] == "call_lookup"
        }));
    }

    #[tokio::test]
    async fn responses_models_with_native_tool_changes_declare_initial_tools_in_place() {
        let compat = json!({
            "supportsMidConvoSystemMessages": true,
            "supportsAdditionalTools": true,
            "supportsStrictMode": true
        });
        let base = tool("base", "Base tool");
        let added = tool("added", "Added later");
        let update = MidConvoUpdate {
            tools_added: vec![pi_tool_definition(&added)],
            ..Default::default()
        };
        // Tool discovery can be supported independently of developer messages.
        let (body, _) = capture_request(
            ChatApi::OpenAiResponses,
            json!({"supportsToolSearch": true}),
            &[base.clone(), added.clone()],
            ProviderRequestOptions {
                mid_convo: Some(vec![update.clone()]),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(body["tools"][0]["name"], "base");
        let output = body["input"].as_array().unwrap().last().unwrap();
        assert_eq!(output["type"], "tool_search_output");
        assert_eq!(output["tools"][0]["name"], "added");
        assert_eq!(output["tools"][0]["defer_loading"], true);
        for api in [ChatApi::OpenAiResponses, ChatApi::AzureOpenAiResponses] {
            let (body, _) = capture_request(
                api,
                compat.clone(),
                &[base.clone(), added.clone()],
                ProviderRequestOptions {
                    mid_convo: Some(vec![update.clone()]),
                    ..Default::default()
                },
            )
            .await;
            assert!(body.get("tools").is_none(), "{api:?} sent top-level tools");
            let input = body["input"].as_array().expect("input");
            let initial = input
                .iter()
                .find(|item| item["type"] == "additional_tools")
                .expect("initial additional_tools item");
            assert_eq!(initial["role"], "developer");
            let names = initial["tools"]
                .as_array()
                .expect("initial tools")
                .iter()
                .filter_map(|tool| tool["name"].as_str())
                .collect::<Vec<_>>();
            assert_eq!(names, ["base"]);
            let batch = input
                .iter()
                .position(|item| {
                    item["type"] == "additional_tools"
                        && item["tools"]
                            .as_array()
                            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "added"))
                })
                .expect("incremental additional_tools item");
            let notice = input
                .get(batch.wrapping_sub(1))
                .expect("incremental tools notice");
            assert_eq!(notice["role"], "developer");
        }

        // A replacement must have one effective schema, even on a full replay.
        // Only a route accepting removals can receive an unavailability notice.
        for (additional, changes) in [(true, true), (true, false), (false, false)] {
            let mut replacement = tool("base", "New schema");
            replacement.input_schema =
                json!({"type":"object","properties":{"new_arg":{"type":"integer"}}});
            let (body, _) = capture_request(
                ChatApi::OpenAiResponses,
                json!({"supportsMidConvoSystemMessages":true, "supportsAdditionalTools":additional,
                    "supportsToolRemoval":changes, "supportsToolRedefinition":changes}),
                &[added.clone(), replacement.clone()],
                ProviderRequestOptions {
                    mid_convo: Some(vec![MidConvoUpdate {
                        tools_added: vec![pi_tool_definition(&replacement)],
                        tools_removed: vec!["base".into(), "revoked".into()],
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
            )
            .await;
            let input = body["input"].as_array().unwrap();
            let definitions = std::iter::once(&body)
                .chain(input)
                .filter_map(|item| item["tools"].as_array())
                .flatten()
                .collect::<Vec<_>>();
            assert_eq!(definitions.len(), 2, "{body}");
            let current = definitions.iter().find(|d| d["name"] == "base").unwrap();
            assert_eq!(
                current["parameters"]["properties"]["new_arg"]["type"],
                "integer"
            );
            assert!(!definitions.iter().any(|d| d["name"] == "revoked"));
            assert_eq!(
                input.iter().any(|item| item["content"]
                    .as_str()
                    .is_some_and(|v| v.contains("revoked"))),
                changes
            );
            assert_eq!(
                input
                    .iter()
                    .filter(|item| item["type"] == "additional_tools")
                    .count(),
                usize::from(additional) + usize::from(changes)
            );
        }
    }

    #[tokio::test]
    async fn anthropic_native_tool_changes_fix_request_tools_and_convert_additions() {
        let mut added = tool("added", "Added later");
        added.constrained_sampling = Some(ConstrainedSampling::JsonSchema {
            strict: StrictSampling::Prefer,
        });
        let base = tool("base", "Base tool");
        let (body, _) = capture_request(
            ChatApi::AnthropicMessages,
            json!({
                "supportsMidConvoSystemMessages": true,
                "supportsMidConvoToolChanges": true,
                "supportsStrictTools": true
            }),
            &[base, added.clone()],
            ProviderRequestOptions {
                mid_convo: Some(vec![MidConvoUpdate {
                    tools_added: vec![pi_tool_definition(&added)],
                    ..Default::default()
                }]),
                ..Default::default()
            },
        )
        .await;
        let tools = body["tools"].as_array().expect("request tools");
        assert_eq!(tools[0]["name"], "base");
        assert_eq!(tools[1]["name"], "__pi_deferred_placeholder__");
        let addition = body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .flat_map(|message| {
                message["content"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
            })
            .find(|block| block["type"] == "tool_addition")
            .expect("inline tool addition");
        let definition = &addition["tool"]["definition"];
        assert_eq!(definition["name"], "added");
        assert_eq!(definition["strict"], true);
        assert_eq!(definition["input_schema"]["additionalProperties"], false);
    }

    // A legacy Anthropic declaration needs usable fields after dropping root combinators.
    #[tokio::test]
    async fn discovery_anthropic_legacy_wire_exposes_union_fields_and_shape_guidance() {
        let mut inspect = tool("inspect", "Inspect a record.");
        inspect.input_schema = json!({"type":"object", "oneOf":[
            {"type":"object", "properties":{"mode":{"const":"single"}, "path":{"type":"string"}}, "required":["mode", "path"], "additionalProperties":false},
            {"type":"object", "properties":{"mode":{"const":"batch"}, "paths":{"type":"array", "items":{"type":"string"}}}, "required":["mode", "paths"], "additionalProperties":false}
        ]});
        let (body, _) = capture_request(
            ChatApi::AnthropicMessages,
            json!({}),
            &[inspect],
            ProviderRequestOptions::default(),
        )
        .await;
        let declaration = &body["tools"][0];
        let schema = &declaration["input_schema"];
        assert_eq!(schema["properties"]["path"]["type"], "string");
        assert_eq!(schema["properties"]["paths"]["items"]["type"], "string");
        assert_eq!(schema["required"], json!(["mode"]));
        assert!(schema.get("oneOf").is_none());
        let guidance = declaration["description"].as_str().unwrap();
        for form in [
            "mode: \"single\"",
            "mode: \"batch\"",
            "path: string",
            "paths: Array<string>",
        ] {
            assert!(guidance.contains(form), "missing {form} in {guidance}");
        }
    }

    #[rstest::rstest]
    #[case(ChatApi::GoogleGenerativeAi)]
    #[case(ChatApi::GoogleVertex)]
    #[case(ChatApi::GoogleInteractions)]
    #[tokio::test]
    async fn discovery_gemini_wire_describes_json_string_arguments(#[case] api: ChatApi) {
        let bridge = crate::runtime::tools::definitions()
            .into_iter()
            .find(|tool| tool.name == "tool_call")
            .unwrap();
        let (body, _) =
            capture_request(api, json!({}), &[bridge], ProviderRequestOptions::default()).await;
        let (declaration, schema) = if api == ChatApi::GoogleInteractions {
            let declaration = &body["tools"][0];
            (declaration, &declaration["parameters"])
        } else {
            let declaration = &body["tools"][0]["functionDeclarations"][0];
            (declaration, &declaration["parametersJsonSchema"])
        };
        assert_eq!(schema["properties"]["arguments"]["type"], "string");
        assert_eq!(schema["required"], json!(["name", "arguments"]));
        assert!(
            declaration["description"]
                .as_str()
                .unwrap()
                .contains("JSON string"),
            "{declaration}"
        );
        let guidance = schema["properties"]["arguments"]["description"]
            .as_str()
            .unwrap();
        assert!(guidance.contains(r#""arguments":"{}""#), "{guidance}");
    }

    #[test]
    fn provider_thinking_level_reports_configuration_update_effort() {
        let options = ProviderRequestOptions {
            reasoning: Some(ThinkingLevel::High),
            ..Default::default()
        };
        let (client, _) = configured_client_with_compat(
            ChatApi::OpenAiCompletions,
            json!({"supportsMidConvoEffort": true}),
        );
        assert_eq!(client.provider_thinking_level(&options), None);
        let (client, _) = configured_client_with_compat(
            ChatApi::OpenAiResponses,
            json!({"supportsMidConvoEffort": true}),
        );
        for (summary, expected) in [(None, "none"), (Some("auto"), "medium")] {
            let options = ProviderRequestOptions {
                reasoning_summary: summary.map(str::to_owned),
                ..Default::default()
            };
            assert_eq!(
                client.provider_thinking_level(&options).as_deref(),
                Some(expected)
            );
        }
    }

    #[tokio::test]
    async fn vanora_fast_uses_gateway_rates_for_priority_requests() -> Result<()> {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};
        let mut model = configured_model(ChatApi::VanoraMessage);
        model.provider = "vanora".into();
        model.extra.insert("supportsFast".into(), json!(true));
        model.cost.output = Some(3.0);
        let speed = crate::runtime::selected_model_speed(&model, crate::runtime::ModelSpeed::Fast)?;
        let client = ProviderClient::new_with_model_record(
            "vanora".parse()?,
            None,
            ("custom-model", Some(model)),
            "fixture".into(),
            Some("https://example.test/v1".into()),
            None,
            None,
        )?;
        let transport = MockTransport::with_handler(|_| {
            let done = json!({
                "stopReason": "stop",
                "usage": {"inputTokens": 0, "outputTokens": 1000, "totalTokens": 1000}
            });
            MockResponse::new(200, format!("event: done\ndata: {done}\n\n"))
        });
        let options = ProviderRequestOptions {
            http_transport: Some(transport.clone()),
            model_speed: speed,
            ..Default::default()
        };
        let completion = client
            .complete(&[], "system", &[], &options, &mut |_| Ok(()))
            .await?;
        let body: Value = serde_json::from_slice(transport.request(0).body.as_deref().unwrap())?;
        assert_eq!(body["options"]["speed"], "fast");
        assert_eq!(completion.usage.unwrap().cost.unwrap().total, 0.003);
        Ok(())
    }

    #[test]
    fn cost_tiers_replace_the_complete_rate_object() {
        let cost = ModelCost {
            input: Some(1.0),
            output: Some(2.0),
            cache_read: Some(0.1),
            cache_write: Some(3.0),
            tiers: vec![crate::runtime::model_catalog::ModelCostTier {
                input_tokens_above: 100,
                input: Some(10.0),
                output: Some(20.0),
                cache_read: None,
                cache_write: Some(30.0),
            }],
        };
        let usage = ProviderUsage {
            input_tokens: 200,
            output_tokens: 1_000_000,
            cache_read_tokens: 1_000_000,
            ..Default::default()
        };
        let calculated = calculate_usage_cost(&cost, &usage, 1.0);
        assert_eq!(calculated.input, 10.0 * 200.0 / 1_000_000.0);
        assert_eq!(calculated.output, 20.0);
        assert_eq!(calculated.cache_read, 0.0);
        assert_eq!(calculated.cache_write, 0.0);
    }

    struct ScopedEnv {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl ScopedEnv {
        fn set(entries: &[(&'static str, String)]) -> Self {
            let mut saved = Vec::with_capacity(entries.len());
            for (name, value) in entries {
                saved.push((*name, std::env::var_os(name)));
                // SAFETY: tests touching process environment serialize on TEST_OAUTH_ENV_LOCK.
                unsafe {
                    std::env::set_var(name, value);
                }
            }
            Self { saved }
        }
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            for (name, previous) in self.saved.drain(..).rev() {
                // SAFETY: tests touching process environment serialize on TEST_OAUTH_ENV_LOCK.
                unsafe {
                    match previous {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    // The catalog names Anthropic endpoints without a version, like Anthropic's own SDKs. The
    // Vanora gateway and custom providers can name a base that already ends in it.
    #[tokio::test]
    async fn anthropic_requests_go_to_the_versioned_endpoint() {
        for (base_url, endpoint) in [
            (
                "https://api.anthropic.com",
                "https://api.anthropic.com/v1/messages",
            ),
            (
                "https://example.test/anthropic/",
                "https://example.test/anthropic/v1/messages",
            ),
            (
                "https://example.test/gateway/v1/",
                "https://example.test/gateway/v1/messages",
            ),
        ] {
            let (client, transport) =
                configured_client_at(ChatApi::AnthropicMessages, base_url, json!({}));
            capture_client_history(
                &client,
                transport.clone(),
                &[],
                ProviderRequestOptions::default(),
                &[Message::User("go".into())],
            )
            .await;
            assert_eq!(transport.requests.lock().unwrap()[0].url, endpoint);
        }
    }

    // `models.json` is the supported place to override a built-in provider's
    // endpoint. The catalog value remains the fallback when it is absent.
    #[test]
    fn configured_provider_base_url_overrides_catalog_default() -> Result<()> {
        let models = tempfile::NamedTempFile::new()?;
        std::fs::write(
            models.path(),
            r#"{"providers":{"openai":{"baseUrl":"http://127.0.0.1:9/custom"}}}"#,
        )?;

        // `provider_kind` publishes the configured models for the process, so
        // restore the built-in provider even when an assertion fails.
        let result = (|| -> Result<()> {
            let config = crate::runtime::ModelConfig::load(Some(models.path().to_path_buf()))?;
            let configured = config.provider_kind("openai")?.expect("built-in provider");
            assert_eq!(configured.base_url(), Some("http://127.0.0.1:9/custom"));

            assert_eq!(
                "openai".parse::<ProviderKind>()?.base_url(),
                Some("https://api.openai.com/v1")
            );
            assert_eq!(
                default_base_url(ChatApi::AnthropicMessages),
                Some("https://api.anthropic.com")
            );
            Ok(())
        })();
        crate::runtime::model_catalog::replace_dynamic_provider_models("openai", Vec::new());
        result
    }

    // The Vanora gateway root serves catalog, usage, and plan-quota requests.
    // A models.json provider baseUrl must move those requests too, not only the
    // chat endpoint. Run in a child process because the override is resolved
    // from the environment-backed default models path.
    #[tokio::test]
    async fn vanora_gateway_uses_configured_base_url() -> Result<()> {
        const CHILD: &str = "VANORA_TEST_VANORA_GATEWAY_OVERRIDE";
        if std::env::var_os(CHILD).is_none() {
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command.arg("vanora_gateway_uses_configured_base_url");
            command.env_remove("VANORA_MODELS_PATH");
            let output = command.env(CHILD, "1").output()?;
            assert!(
                output.status.success(),
                "stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let mut buffer = [0_u8; 4096];
            let read = stream.read(&mut buffer).await?;
            let request = String::from_utf8_lossy(&buffer[..read]);
            assert!(
                request.starts_with("GET /v1/config HTTP/1.1"),
                "unexpected request: {request}"
            );
            let body = json!({
                "baseUrl": format!("http://{address}/v1"),
                "models": [],
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await?;
            stream.shutdown().await?;
            Ok::<_, anyhow::Error>(())
        });

        let directory = tempfile::tempdir()?;
        let models_path = directory.path().join("models.json");
        std::fs::write(
            &models_path,
            serde_json::to_vec(&json!({
                "providers": {"vanora": {"baseUrl": format!("http://{address}")}}
            }))?,
        )?;
        // SAFETY: the child test process runs only this test.
        unsafe {
            std::env::set_var("VANORA_MODELS_PATH", &models_path);
        }
        let models = super::vanora_api::models("test-key").await?;
        assert!(models.is_empty());
        server.await??;
        assert_eq!(super::vanora_api::base_url(), format!("http://{address}"));
        Ok(())
    }

    // OAuth endpoints are environment-only configuration, so run the override
    // assertions in a child test process to keep them isolated from every other
    // test that parses Vanora tokens or resolves credentials.
    #[test]
    fn auth_endpoint_overrides_honor_environment() -> Result<()> {
        const CHILD: &str = "VANORA_TEST_AUTH_ENDPOINT_OVERRIDES";
        const ENV_VARS: &[&str] = &[
            "VANORA_MODELS_PATH",
            "VANORA_AUTH_ISSUER",
            "VANORA_AUTH_CLIENT_ID",
            "VANORA_AUTH_AUTHORIZATION_URL",
            "VANORA_AUTH_DEVICE_AUTHORIZATION_URL",
            "VANORA_AUTH_TOKEN_URL",
            "ANTHROPIC_OAUTH_AUTHORIZE_URL",
            "ANTHROPIC_OAUTH_TOKEN_URL",
            "ANTHROPIC_OAUTH_CLIENT_ID",
            "OPENAI_AUTH_BASE_URL",
            "OPENAI_OAUTH_RESOURCE",
            "OPENAI_CODEX_OAUTH_CLIENT_ID",
            "XAI_AUTH_BASE_URL",
            "XAI_OAUTH_CLIENT_ID",
            "META_AUTH_BASE_URL",
            "META_API_KEY_MINT_URL",
            "META_OAUTH_CLIENT_ID",
            "OPENROUTER_AUTHORIZE_URL",
            "OPENROUTER_TOKEN_URL",
            "GITHUB_COPILOT_API_BASE_URL",
            "GITHUB_COPILOT_OAUTH_CLIENT_ID",
            "KIMI_CODE_OAUTH_HOST",
            "KIMI_OAUTH_HOST",
            "KIMI_CODE_OAUTH_CLIENT_ID",
            "PI_RADIUS_GATEWAY",
            "PI_RADIUS_OAUTH_CLIENT_ID",
        ];

        if std::env::var_os(CHILD).is_none() {
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command.arg("auth_endpoint_overrides_honor_environment");
            for name in ENV_VARS {
                command.env_remove(name);
            }
            let output = command.env(CHILD, "1").output()?;
            assert!(
                output.status.success(),
                "stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        use super::credentials::endpoints;
        use super::vanora_api;

        assert_eq!(
            endpoints::anthropic_authorize_url(),
            "https://claude.ai/oauth/authorize"
        );
        assert_eq!(
            endpoints::anthropic_token_url(),
            "https://platform.claude.com/v1/oauth/token"
        );
        assert_eq!(
            endpoints::openai_oauth_authorize_url(),
            "https://auth.openai.com/api/accounts/authorize"
        );
        assert_eq!(
            endpoints::openai_codex_oauth_token_url(),
            "https://auth.openai.com/oauth/token"
        );
        assert_eq!(
            endpoints::openai_codex_device_verification_url(),
            "https://auth.openai.com/codex/device"
        );
        assert_eq!(endpoints::xai_token_url(), "https://auth.x.ai/oauth2/token");
        assert_eq!(
            endpoints::meta_api_key_mint_url(),
            "https://api.meta.ai/muse-code/key"
        );
        assert_eq!(
            endpoints::openrouter_authorize_url(),
            "https://openrouter.ai/auth"
        );
        assert_eq!(
            endpoints::github_copilot_api_base_url(),
            "https://api.individual.githubcopilot.com"
        );
        assert_eq!(endpoints::kimi_oauth_host(), "https://auth.kimi.com");
        assert_eq!(endpoints::radius_gateway(None), "https://radius.pi.dev");
        assert_eq!(
            vanora_api::issuer(),
            "https://auth.vanora.dev/realms/vanora"
        );
        assert_eq!(
            vanora_api::token_url(),
            "https://auth.vanora.dev/realms/vanora/protocol/openid-connect/token"
        );
        assert_eq!(vanora_api::base_url(), "https://vanora.dev/v1");

        let overrides = [
            (
                "VANORA_AUTH_ISSUER",
                "https://login.example.test/realms/test/",
            ),
            ("VANORA_AUTH_CLIENT_ID", "test-client"),
            (
                "VANORA_AUTH_AUTHORIZATION_URL",
                "https://login.example.test/authorize",
            ),
            (
                "VANORA_AUTH_DEVICE_AUTHORIZATION_URL",
                "https://login.example.test/device",
            ),
            ("VANORA_AUTH_TOKEN_URL", "https://login.example.test/token"),
            (
                "ANTHROPIC_OAUTH_AUTHORIZE_URL",
                "https://proxy.example.test/anthropic/authorize",
            ),
            (
                "ANTHROPIC_OAUTH_TOKEN_URL",
                "https://proxy.example.test/anthropic/token",
            ),
            ("ANTHROPIC_OAUTH_CLIENT_ID", "anthropic-proxy"),
            ("OPENAI_AUTH_BASE_URL", "https://openai.example.test/"),
            ("OPENAI_OAUTH_RESOURCE", "https://api.example.test/v1"),
            ("OPENAI_CODEX_OAUTH_CLIENT_ID", "codex-proxy"),
            ("XAI_AUTH_BASE_URL", "https://xai.example.test"),
            ("XAI_OAUTH_CLIENT_ID", "xai-proxy"),
            ("META_AUTH_BASE_URL", "https://meta.example.test/"),
            ("META_API_KEY_MINT_URL", "https://meta.example.test/key"),
            ("META_OAUTH_CLIENT_ID", "meta-proxy"),
            (
                "OPENROUTER_AUTHORIZE_URL",
                "https://openrouter.example.test/auth",
            ),
            (
                "OPENROUTER_TOKEN_URL",
                "https://openrouter.example.test/keys",
            ),
            (
                "GITHUB_COPILOT_API_BASE_URL",
                "https://copilot.example.test/",
            ),
            ("GITHUB_COPILOT_OAUTH_CLIENT_ID", "copilot-proxy"),
            ("KIMI_CODE_OAUTH_HOST", "https://kimi.example.test/"),
            ("KIMI_CODE_OAUTH_CLIENT_ID", "kimi-proxy"),
            ("PI_RADIUS_GATEWAY", "radius.example.test"),
            ("PI_RADIUS_OAUTH_CLIENT_ID", "radius-proxy"),
        ];
        for (name, value) in overrides {
            // SAFETY: the child test process runs only this test.
            unsafe {
                std::env::set_var(name, value);
            }
        }

        assert_eq!(
            vanora_api::issuer(),
            "https://login.example.test/realms/test"
        );
        assert_eq!(vanora_api::client_id(), "test-client");
        assert_eq!(
            vanora_api::authorization_url(),
            "https://login.example.test/authorize"
        );
        assert_eq!(
            vanora_api::device_authorization_url(),
            "https://login.example.test/device"
        );
        assert_eq!(vanora_api::token_url(), "https://login.example.test/token");
        assert_eq!(
            endpoints::anthropic_authorize_url(),
            "https://proxy.example.test/anthropic/authorize"
        );
        assert_eq!(
            endpoints::anthropic_token_url(),
            "https://proxy.example.test/anthropic/token"
        );
        assert_eq!(endpoints::anthropic_client_id(), "anthropic-proxy");
        assert_eq!(
            endpoints::openai_oauth_authorize_url(),
            "https://openai.example.test/api/accounts/authorize"
        );
        assert_eq!(
            endpoints::openai_codex_oauth_token_url(),
            "https://openai.example.test/oauth/token"
        );
        assert_eq!(
            endpoints::openai_codex_device_token_url(),
            "https://openai.example.test/api/accounts/deviceauth/token"
        );
        assert_eq!(
            endpoints::openai_oauth_resource(),
            "https://api.example.test/v1"
        );
        assert_eq!(endpoints::openai_codex_client_id(), "codex-proxy");
        assert_eq!(
            endpoints::xai_device_code_url(),
            "https://xai.example.test/oauth2/device/code"
        );
        assert_eq!(endpoints::xai_client_id(), "xai-proxy");
        assert_eq!(
            endpoints::meta_device_authorization_url(),
            "https://meta.example.test/oidc/device/authorization/"
        );
        assert_eq!(endpoints::meta_client_id(), "meta-proxy");
        assert_eq!(
            endpoints::openrouter_token_url(),
            "https://openrouter.example.test/keys"
        );
        assert_eq!(
            endpoints::github_copilot_api_base_url(),
            "https://copilot.example.test"
        );
        assert_eq!(endpoints::github_copilot_client_id(), "copilot-proxy");
        assert_eq!(endpoints::kimi_oauth_host(), "https://kimi.example.test");
        assert_eq!(endpoints::kimi_client_id(), "kimi-proxy");
        assert_eq!(
            endpoints::radius_gateway(Some("https://caller.example.test")),
            "https://caller.example.test"
        );
        assert_eq!(endpoints::radius_client_id(), "radius-proxy");

        let directory = tempfile::tempdir()?;
        let models_path = directory.path().join("models.json");
        std::fs::write(
            &models_path,
            r#"{"providers":{"vanora":{"baseUrl":"http://127.0.0.1:9/gateway"}}}"#,
        )?;
        // SAFETY: the child test process runs only this test.
        unsafe {
            std::env::set_var("VANORA_MODELS_PATH", &models_path);
        }
        assert_eq!(vanora_api::base_url(), "http://127.0.0.1:9/gateway");
        assert_eq!(vanora_api::origin()?, "http://127.0.0.1:9");
        assert!(vanora_api::plan_auth("test-key", Some("http://127.0.0.1:9/v1")).is_some());
        assert!(vanora_api::plan_auth("test-key", Some("https://elsewhere.test/v1")).is_none());
        // SAFETY: the child test process runs only this test.
        unsafe {
            std::env::remove_var("VANORA_MODELS_PATH");
        }
        assert_eq!(vanora_api::base_url(), "https://vanora.dev/v1");
        Ok(())
    }

    type Socket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    async fn receive(socket: &mut Socket) -> Result<Value> {
        use futures_util::StreamExt;

        let frame = socket.next().await.context("missing client frame")??;
        Ok(serde_json::from_str(frame.to_text()?)?)
    }

    async fn send(socket: &mut Socket, event: Value) -> Result<()> {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message as Frame;

        socket.send(Frame::text(event.to_string())).await?;
        Ok(())
    }

    // Exercise steering through the agent and inspect the next Responses request
    // on the same socket. A normal reconnect cannot prove incremental reuse.
    #[tokio::test]
    async fn steering_resumes_only_the_interrupted_websocket_response() -> Result<()> {
        use crate::runtime::{
            AgentEvent, AgentSession, session_tree::branch_navigation_tests::run_config,
        };
        use tokio_tungstenite::accept_async;

        #[derive(Clone, Copy, PartialEq)]
        enum Interrupt {
            Accepted,
            Rejected,
            MissingAck,
            CompletedTool,
            WrongId,
        }
        use ChatApi::{OpenAiCodexResponses, OpenAiResponses};
        use Interrupt::*;
        for (api, outcome) in [
            (OpenAiCodexResponses, Accepted),
            (OpenAiCodexResponses, Rejected),
            (OpenAiCodexResponses, MissingAck),
            (OpenAiCodexResponses, CompletedTool),
            (OpenAiCodexResponses, WrongId),
            (OpenAiResponses, CompletedTool),
        ] {
            let directory = tempfile::tempdir()?;
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
            let mut config = run_config(directory.path());
            if api == OpenAiCodexResponses {
                config.provider = "openai-codex".parse()?;
                config.api_key = codex_jwt("account", "steer");
            } else {
                config.request_options.transport = Some(PreferredTransport::WebsocketCached);
            }
            config.api = Some(api);
            config.model = "gpt-fixture".into();
            config.api_key_override = Some(config.api_key.clone());
            config.base_url = Some(format!("http://{}/v1", listener.local_addr()?));
            let mut session = AgentSession::new(config)?;
            let queue = session.queue_handle();
            let mut text = String::new();
            let mut interrupted_tokens = None;
            let mut sink = |event| {
                assert!(!matches!(event, AgentEvent::ToolCallStart { .. }));
                if let AgentEvent::TurnEnd {
                    stop_reason,
                    usage,
                    message,
                    ..
                } = &event
                    && stop_reason.as_deref() == Some("steered")
                {
                    interrupted_tokens = usage.as_ref().map(|u| u.output_tokens);
                    if matches!(outcome, Rejected | MissingAck) {
                        assert_eq!(message.as_ref().unwrap()["content"][0]["text"], "finished");
                    }
                }
                if let AgentEvent::TextDelta { text: delta } = event {
                    text.push_str(&delta);
                    if delta == "draft" {
                        queue.steer("revise");
                    }
                }
                Ok(())
            };
            let server = async {
                let mut ws = accept_async(listener.accept().await?.0).await?;
                let first = receive(&mut ws).await?;
                assert_eq!(first["type"], "response.create");
                if api == OpenAiResponses {
                    assert!(first.get("client_metadata").is_none());
                    assert!(first["reasoning"].get("context").is_none());
                }
                send(
                    &mut ws,
                    json!({"type":"response.created","response":{"id":"old"}}),
                )
                .await?;
                if outcome == CompletedTool {
                    send(&mut ws, json!({"type":"response.output_item.done","output_index":0,
                        "item":{"type":"function_call","id":"fc_done","name":"write","call_id":"stale","arguments":"{}"}
                    })).await?;
                    send(&mut ws, json!({"type":"response.output_item.added","output_index":1,
                        "item":{"type":"function_call","id":"fc_partial","name":"write","call_id":"partial","arguments":"{"}
                    })).await?;
                }
                for event in [
                    json!({"type":"response.output_item.added","output_index":2,"item":{"type":"message","id":"draft-item"}}),
                    json!({"type":"response.output_text.delta","output_index":2,"delta":"draft"}),
                ] {
                    send(&mut ws, event).await?;
                }
                assert_eq!(
                    receive(&mut ws).await?,
                    json!({
                        "type":"response.interrupt","response_id":"old","mode":"discard_partial_items"
                    })
                );
                if outcome != MissingAck {
                    let kind = if outcome == Rejected {
                        "response.interrupt.failed"
                    } else {
                        "response.interrupt.accepted"
                    };
                    let id = if outcome == WrongId {
                        "wrong-id"
                    } else {
                        "old"
                    };
                    send(&mut ws, json!({"type":kind,"response_id":id})).await?;
                }
                if matches!(outcome, Rejected | MissingAck) {
                    send(
                        &mut ws,
                        json!({"type":"response.output_item.done","output_index":2,
                            "item":{"type":"message","id":"draft-item","role":"assistant",
                                "content":[{"type":"output_text","text":"finished"}]}
                        }),
                    )
                    .await?;
                    send(&mut ws, json!({"type":"response.completed","response":{
                        "id":"old","status":"completed","usage":{"input_tokens":10,"output_tokens":2}
                    }})).await?;
                } else if outcome != WrongId {
                    send(&mut ws, json!({"type":"response.output_text.delta","output_index":2,"delta":"stale"})).await?;
                    send(&mut ws, json!({"type":"response.output_item.interrupted","response_id":"old","item_id":"draft-item","output_index":2})).await?;
                    send(&mut ws, json!({"type":"response.incomplete","response":{
                        "id":"old","status":"incomplete","incomplete_details":{"reason":"interrupted"},
                        "output":[],"usage":{"input_tokens":10,"output_tokens":2}
                    }})).await?;
                } else {
                    ws = accept_async(listener.accept().await?.0).await?;
                }
                let next = receive(&mut ws).await?;
                assert_eq!(next["type"], "response.create");
                let input = next["input"].as_array().context("missing input")?;
                if outcome != WrongId {
                    assert_eq!(next["previous_response_id"], "old");
                    if outcome == CompletedTool {
                        assert_eq!(input.len(), 2);
                        assert_eq!(
                            input[0],
                            json!({"type":"function_call_output","call_id":"stale","output":"aborted before dispatch"})
                        );
                    } else {
                        assert_eq!(input.len(), 1);
                    }
                } else {
                    assert!(next.get("previous_response_id").is_none());
                    assert_eq!(
                        &input[..input.len() - 1],
                        first["input"].as_array().unwrap()
                    );
                }
                assert_eq!(input.last().unwrap()["content"][0]["text"], "revise");
                let item = json!({"type":"response.output_item.done","output_index":0,
                    "item":{"type":"message","role":"assistant","id":"final","content":[{"type":"output_text","text":"revised"}]}});
                let complete = json!({"type":"response.completed","response":{"id":"new","status":"completed"}});
                send(&mut ws, item).await?;
                send(&mut ws, complete).await?;
                Ok::<_, anyhow::Error>(())
            };
            let prompt = session.prompt("original".into(), &mut sink);
            tokio::try_join!(server, Box::pin(prompt))?;
            assert_eq!(interrupted_tokens, (outcome != WrongId).then_some(2));
            assert_eq!(text, "draftrevised");
        }
        Ok(())
    }

    // A gateway can reject an expired ID after acknowledging the request.
    // Unlike steering, this must replay both sides on a new authenticated socket.
    #[tokio::test]
    async fn openai_websocket_replays_history_when_gateway_rejects_continuation() -> Result<()> {
        use crate::runtime::{AgentSession, session_tree::branch_navigation_tests::run_config};
        use tokio_tungstenite::{accept_hdr_async, tungstenite::handshake::server::Request};

        let directory = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let mut config = run_config(directory.path());
        config.model = "gpt-fixture".into();
        let mut model = configured_model(ChatApi::OpenAiResponses);
        model.provider = "openai".into();
        model.id.clone_from(&config.model);
        model
            .thinking_level_map
            .get_or_insert_default()
            .insert("persistent".into(), Some("persistent".into()));
        config.provider = config.provider.with_discovered_models(vec![model]);
        config.thinking_selection =
            crate::runtime::ThinkingSelection::Level(crate::runtime::ThinkingLevel::Persistent);
        config.base_url = Some(format!("http://{}/v1", listener.local_addr()?));
        config.api_key_override = Some(config.api_key.clone());
        config.request_options.transport = Some(PreferredTransport::WebsocketCached);
        config.request_options.headers =
            Some(BTreeMap::from([("x-route".into(), Some("test".into()))]));
        let mut session = AgentSession::new(config)?;
        let accept = async || -> Result<Socket> {
            let (socket, _) = listener.accept().await?;
            // Tungstenite fixes the handshake callback's error type to an HTTP response.
            #[allow(clippy::result_large_err)]
            let check_headers = |request: &Request, response| {
                assert_eq!(request.uri().path(), "/v1/responses");
                let headers = request.headers();
                assert_eq!(headers["authorization"], "Bearer test-key");
                assert_eq!(headers["x-route"], "test");
                assert!(!headers.contains_key("chatgpt-account-id"));
                assert!(!headers.contains_key("originator"));
                Ok(response)
            };
            Ok(accept_hdr_async(socket, check_headers).await?)
        };
        let server = async {
            let mut ws = accept().await?;
            let first = receive(&mut ws).await?;
            assert!(first.get("stream").is_none());
            assert!(first.get("background").is_none());
            let deadline = json!({"type":"reasoning_deadline","reason":"activated","deadline":"2030-01-02T10:00:00Z"});
            send(
                &mut ws,
                json!({"type":"response.output_item.done","output_index":0,"item":deadline}),
            )
            .await?;
            send(
                &mut ws,
                json!({"type":"response.output_item.done","output_index":1,
                    "item":{"type":"message","role":"assistant","id":"msg_a",
                        "content":[{"type":"output_text","text":"answer"}]}
                }),
            )
            .await?;
            send(
                &mut ws,
                json!({"type":"response.completed",
                    "response":{"id":"resp_a","status":"completed"}
                }),
            )
            .await?;
            let delta = receive(&mut ws).await?;
            assert_eq!(delta["previous_response_id"], "resp_a");
            assert_eq!(delta["input"].as_array().unwrap().len(), 1);
            assert_eq!(delta["input"][0]["content"][0]["text"], "next");
            send(
                &mut ws,
                json!({"type":"response.created","response":{"id":"expired"}}),
            )
            .await?;
            send(
                &mut ws,
                json!({"type":"response.failed","response":{"id":"expired","error":{
                    "code":"previous_response_not_found","message":"Expired continuation"
                }}}),
            )
            .await?;
            let mut ws = accept().await?;
            let retry = receive(&mut ws).await?;
            assert!(retry.get("previous_response_id").is_none());
            let history = first["input"].as_array().unwrap();
            let input = retry["input"].as_array().unwrap();
            assert_eq!(&input[..history.len()], history);
            assert_eq!(input[history.len()], deadline);
            assert_eq!(input[history.len() + 1]["id"], "msg_a");
            assert_eq!(input[history.len() + 1]["content"][0]["text"], "answer");
            assert_eq!(
                &input[history.len() + 2..],
                delta["input"].as_array().unwrap()
            );
            send(
                &mut ws,
                json!({"type":"response.completed",
                    "response":{"id":"resp_b","status":"completed"}
                }),
            )
            .await
        };
        let conversation = async {
            session.prompt("first".into(), &mut |_| Ok(())).await?;
            session
                .prompt("next".into(), &mut |event| {
                    if let crate::runtime::AgentEvent::TurnEnd { stop_reason, .. } = event {
                        assert_ne!(stop_reason.as_deref(), Some("error"));
                    }
                    Ok(())
                })
                .await?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(server, Box::pin(conversation))?;
        Ok(())
    }

    // A terminal-only output is invisible to the transcript. Even a matching
    // visible prefix must not inherit that hidden server-side context.
    #[tokio::test]
    async fn openai_websocket_omits_unsafe_or_disabled_continuation() -> Result<()> {
        use crate::runtime::{AgentSession, session_tree::branch_navigation_tests::run_config};

        for disabled in [false, true] {
            let directory = tempfile::tempdir()?;
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
            let mut config = run_config(directory.path());
            config.model = "gpt-fixture".into();
            config.base_url = Some(format!("http://{}/v1", listener.local_addr()?));
            config.api_key_override = Some(config.api_key.clone());
            config.request_options.transport = Some(PreferredTransport::WebsocketCached);
            if disabled {
                let mut model = configured_model(ChatApi::OpenAiResponses);
                model.id = config.model.clone();
                model.provider = config.provider.id().into();
                model.compat = Some(
                    json!({"supportsWebSocketResponses":true,"supportsWebSocketContinuation":false}),
                );
                config.provider = config.provider.with_discovered_models(vec![model]);
            }
            let mut session = AgentSession::new(config)?;
            let server = async {
                let mut ws = tokio_tungstenite::accept_async(listener.accept().await?.0).await?;
                let first = receive(&mut ws).await?;
                send(
                &mut ws,
                json!({"type":"response.completed","response":{
                    "id":"resp_hidden","status":"completed",
                    "output":if disabled { json!([]) } else {json!([{"type":"function_call","id":"missing","name":"hidden"}])}
                }}),
            )
            .await?;
                let next = receive(&mut ws).await?;
                assert!(next.get("previous_response_id").is_none());
                assert!(
                    next["input"]
                        .as_array()
                        .unwrap()
                        .starts_with(first["input"].as_array().unwrap())
                );
                send(
                &mut ws,
                json!({"type":"response.completed","response":{"id":"done","status":"completed"}}),
            )
            .await
            };
            let conversation = async {
                session.prompt("first".into(), &mut |_| Ok(())).await?;
                session.prompt("next".into(), &mut |_| Ok(())).await?;
                Ok::<_, anyhow::Error>(())
            };
            tokio::try_join!(server, Box::pin(conversation))?;
        }
        Ok(())
    }

    static TEST_OAUTH_ENV_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
        std::sync::OnceLock::new();

    fn codex_jwt(account_id: &str, nonce: &str) -> String {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&json!({
                "https://api.openai.com/auth": {"chatgpt_account_id": account_id},
                "jti": nonce
            }))
            .expect("serialize JWT claims"),
        );
        format!("header.{payload}.sig")
    }

    fn builtin_oauth_client(
        provider_id: &str,
        api: ChatApi,
        model_id: &str,
        api_key: &str,
    ) -> (ProviderClient, Arc<CaptureTransport>) {
        let transport = Arc::new(CaptureTransport::default());
        let mut model = configured_model(api);
        model.provider = provider_id.to_owned();
        model.id = model_id.to_owned();
        let kind = ProviderKind::with_runtime(
            get_provider(provider_id),
            ConfiguredProviderRuntime {
                id: provider_id.to_owned(),
                name: Some(provider_id.to_owned()),
                base_url: Some("https://example.test/v1".to_owned()),
                api_key: None,
                api: Some(api),
                headers: BTreeMap::new(),
                auth_header: false,
                models: vec![model],
            },
        );
        let client = ProviderClient::new(
            kind,
            Some(api),
            model_id,
            api_key.to_owned(),
            Some("https://example.test/v1".to_owned()),
            None,
            None,
        )
        .expect("build OAuth provider client");
        (client, transport)
    }

    async fn captured_auth_header(
        client: &ProviderClient,
        transport: &Arc<CaptureTransport>,
        options: ProviderRequestOptions,
    ) -> BTreeMap<String, String> {
        let options = ProviderRequestOptions {
            http_transport: Some(transport.clone()),
            ..options
        };
        let mut on_text = |_: &str| Ok(());
        let mut on_event = |_: AssistantStreamEvent| Ok(());
        let _ = client
            .complete_with_stream_events(
                &[Message::User("ping".to_owned())],
                "system",
                &[],
                &options,
                &mut on_text,
                &mut on_event,
            )
            .await;
        let requests = transport.requests.lock().unwrap();
        requests
            .last()
            .expect("captured provider request")
            .headers
            .clone()
    }

    #[tokio::test]
    async fn dynamic_oauth_refreshes_expired_kimi_and_picks_up_rotated_tokens_for_all_providers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _guard = TEST_OAUTH_ENV_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let home = tempfile::tempdir().expect("temp home");
        let auth_path = home.path().join(".vanora").join("auth.json");
        std::fs::create_dir_all(auth_path.parent().expect("auth parent")).unwrap();

        // Start a local mock OAuth server for Kimi token refresh.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock kimi oauth server");
        let addr = listener.local_addr().expect("read mock server addr");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept refresh request");
            let mut buf = [0_u8; 4096];
            let _ = stream.read(&mut buf).await;
            let body = r#"{"access_token":"kimi-fresh-token","refresh_token":"kimi-refresh-2","expires_in":3600}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        });

        let future_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 3_600_000;
        let codex_v1 = codex_jwt("acct-1", "v1");
        let codex_v2 = codex_jwt("acct-1", "v2");

        std::fs::write(
            &auth_path,
            serde_json::to_vec_pretty(&json!({
                "kimi-coding": {
                    "type": "oauth",
                    "access": "kimi-expired-token",
                    "refresh": "kimi-refresh-1",
                    "expires": 1
                },
                "github-copilot": {
                    "type": "oauth",
                    "access": "copilot-v1",
                    "refresh": "ghu-refresh",
                    "expires": future_ms
                },
                "anthropic": {
                    "type": "oauth",
                    "access": "sk-ant-oat01-v1",
                    "refresh": "ant-refresh",
                    "expires": future_ms
                },
                "openai-codex": {
                    "type": "oauth",
                    "access": codex_v1,
                    "refresh": "codex-refresh",
                    "expires": future_ms,
                    "accountId": "acct-1"
                },
                "openai": {
                    "type": "oauth",
                    "access": "openai-oauth-v1",
                    "refresh": "openai-refresh",
                    "expires": future_ms,
                    "clientId": "client-1"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let _env = ScopedEnv::set(&[
            ("HOME", home.path().display().to_string()),
            ("USERPROFILE", home.path().display().to_string()),
            ("KIMI_CODE_OAUTH_HOST", format!("http://{addr}")),
        ]);

        let (kimi_client, kimi_transport) = builtin_oauth_client(
            "kimi-coding",
            ChatApi::OpenAiCompletions,
            "kimi-k2",
            "kimi-expired-token",
        );
        let (copilot_client, copilot_transport) = builtin_oauth_client(
            "github-copilot",
            ChatApi::OpenAiCompletions,
            "gpt-4o",
            "copilot-v1",
        );
        let (anthropic_client, anthropic_transport) = builtin_oauth_client(
            "anthropic",
            ChatApi::AnthropicMessages,
            "claude-sonnet-4-5",
            "sk-ant-oat01-v1",
        );
        let (explicit_anthropic_client, explicit_anthropic_transport) = builtin_oauth_client(
            "anthropic",
            ChatApi::AnthropicMessages,
            "claude-sonnet-4-5",
            "sk-ant-api03-explicit",
        );
        let (codex_client, codex_transport) = builtin_oauth_client(
            "openai-codex",
            ChatApi::OpenAiCodexResponses,
            "gpt-5-codex",
            &codex_v1,
        );
        let (openai_client, openai_transport) = builtin_oauth_client(
            "openai",
            ChatApi::OpenAiResponses,
            "gpt-5",
            "openai-oauth-v1",
        );

        // 1. Expired Kimi token refreshes transparently over HTTP before dispatch.
        let headers = captured_auth_header(
            &kimi_client,
            &kimi_transport,
            ProviderRequestOptions::default(),
        )
        .await;
        server.await.expect("mock kimi server completes");
        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some("Bearer kimi-fresh-token")
        );

        // 2. Simulate rotated tokens written to auth.json mid-session and ensure
        // long-lived clients pick them up transparently on subsequent requests.
        std::fs::write(
            &auth_path,
            serde_json::to_vec_pretty(&json!({
                "github-copilot": {
                    "type": "oauth",
                    "access": "copilot-v2",
                    "refresh": "ghu-refresh",
                    "expires": future_ms
                },
                "anthropic": {
                    "type": "oauth",
                    "access": "sk-ant-oat01-v2",
                    "refresh": "ant-refresh",
                    "expires": future_ms
                },
                "openai-codex": {
                    "type": "oauth",
                    "access": codex_v2,
                    "refresh": "codex-refresh",
                    "expires": future_ms,
                    "accountId": "acct-1"
                },
                "openai": {
                    "type": "oauth",
                    "access": "openai-oauth-v2",
                    "refresh": "openai-refresh",
                    "expires": future_ms,
                    "clientId": "client-1"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let copilot_headers = captured_auth_header(
            &copilot_client,
            &copilot_transport,
            ProviderRequestOptions::default(),
        )
        .await;
        assert_eq!(
            copilot_headers.get("authorization").map(String::as_str),
            Some("Bearer copilot-v2")
        );

        let anthropic_headers = captured_auth_header(
            &anthropic_client,
            &anthropic_transport,
            ProviderRequestOptions::default(),
        )
        .await;
        assert_eq!(
            anthropic_headers.get("authorization").map(String::as_str),
            Some("Bearer sk-ant-oat01-v2")
        );

        let codex_headers = captured_auth_header(
            &codex_client,
            &codex_transport,
            ProviderRequestOptions::default(),
        )
        .await;
        assert_eq!(
            codex_headers.get("authorization").map(String::as_str),
            Some(format!("Bearer {codex_v2}")).as_deref()
        );

        let openai_headers = captured_auth_header(
            &openai_client,
            &openai_transport,
            ProviderRequestOptions::default(),
        )
        .await;
        assert_eq!(
            openai_headers.get("authorization").map(String::as_str),
            Some("Bearer openai-oauth-v2")
        );

        // 3. Explicit API-key clients and explicit per-request api_key overrides
        // must never be replaced by stored OAuth credentials.
        let explicit_headers = captured_auth_header(
            &explicit_anthropic_client,
            &explicit_anthropic_transport,
            ProviderRequestOptions::default(),
        )
        .await;
        assert_eq!(
            explicit_headers.get("x-api-key").map(String::as_str),
            Some("sk-ant-api03-explicit")
        );

        let override_headers = captured_auth_header(
            &copilot_client,
            &copilot_transport,
            ProviderRequestOptions {
                api_key: Some(SecretString::from("override-key")),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            override_headers.get("authorization").map(String::as_str),
            Some("Bearer override-key")
        );
    }
}
