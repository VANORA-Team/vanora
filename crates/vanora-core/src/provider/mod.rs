//! Native streaming API adapters and the built-in provider registry.

mod anthropic;
mod azure_responses;
mod bedrock;
mod catalog;
mod completions;
mod credentials;
mod default_model;
pub(crate) mod estimate;
mod google_genai;
mod google_vertex;
pub mod login;
mod mistral;
mod openai;
mod openai_codex;
mod pi_messages;
mod radius_config;
pub mod request;
mod strict_tool_limits;

use std::{
    collections::BTreeMap,
    str::FromStr,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use reqwest::{Client, header::HeaderMap};
use serde_json::Value;

use crate::{
    AssistantStreamEvent, ProviderUsage, ProviderUsageCost,
    model::{Completion, Message, ToolSpec},
    model_catalog::{ModelCost, find_model},
    provider::{
        anthropic::AnthropicProvider,
        azure_responses::{
            AzureOpenAiResponsesProvider, azure_api_version, azure_deployment_name,
            resolve_azure_base_url,
        },
        bedrock::BedrockProvider,
        catalog::{ChatApi, get_provider},
        completions::OpenAiCompletionsProvider,
        google_genai::GoogleGenAiProvider,
        google_vertex::{GoogleVertexProvider, GoogleVertexProviderParams},
        mistral::MistralProvider,
        openai::OpenAiProvider,
        openai_codex::{CodexServerCompaction, OpenAiCodexResponsesProvider},
        pi_messages::PiMessagesProvider,
    },
};

pub(crate) use catalog::ConfiguredProviderRuntime;
pub use catalog::{ChatApi as ProviderApi, ProviderSpec};
pub(crate) use credentials::resolve_pi_credential_token_with_env;
pub use credentials::{
    PiCredentialAuth, ResolvedProviderAuth, apply_configured_model_auth,
    load_legacy_radius_gateway_config, resolve_pi_credential_auth_for_gateway,
    resolve_pi_credential_token, resolve_pi_credential_token_for_gateway, resolve_provider_auth,
};
pub use default_model::{
    ConfiguredProviderModels, configured_chat_models, configured_chat_models_with_config,
    select_configured_chat_model,
};
pub(crate) use pi_messages::pi_tool_definition;
pub use radius_config::{
    RadiusGatewayConfig, RadiusGatewayModel, fetch_radius_gateway_config, radius_gateway_models,
    radius_models_store_entry,
};
pub use request::{
    AnthropicThinkingDisplay, BedrockThinkingDisplay, CacheRetention, ClientAttribution,
    ClientIdentity, DeferredFetchOptions, DeferredOptions, DeferredWindow, GoogleThinkingLevel,
    GoogleThinkingOptions, MidConvoUpdate, MistralPromptMode, MistralReasoningEffort,
    OnPayloadHook, OnPayloadHookFuture, OnProviderStreamEventHook, OnResponseHook,
    PreferredTransport, ProviderBodySender, ProviderCallContext, ProviderEnv, ProviderHeaders,
    ProviderHookFuture, ProviderHttpMethod, ProviderHttpRequest, ProviderHttpResponse,
    ProviderRequestOptions, ProviderResponse, ProviderResponseBody, ProviderTransport,
    ProviderTransportError, SamplingParams, SecretString, SimpleStreamOptions, StandardUserAgent,
    StreamOptions, ThinkingBudgets, ThinkingLevel, ToolChoice, UserAgentMode,
};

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

    fn supports_chat_api(&self, api: ChatApi) -> bool {
        self.chat_apis().contains(&api)
    }

    fn base_url(&self) -> Option<&str> {
        self.configured
            .as_ref()
            .and_then(|config| config.base_url.as_deref())
            .or_else(|| self.spec.and_then(|spec| spec.base_url))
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
        get_provider(&id)
            .map(|spec| Self {
                spec: Some(spec),
                configured: None,
            })
            .ok_or_else(|| anyhow::anyhow!("unknown Vanora provider {value:?}"))
    }
}

pub(crate) struct ProviderClient {
    adapter: ProviderAdapter,
    model_cost: Option<ModelCost>,
    model_reasoning: bool,
    model_thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    model_image_resize: Option<crate::model_catalog::ModelImageResizeOptions>,
    model_sampling_params: Option<SamplingParams>,
    model_sampling_params_by_thinking_level: Option<BTreeMap<String, SamplingParams>>,
    /// Catalog context window of the request model; 0 means unknown.
    model_context_window: u64,
    /// Catalog output ceiling of the request model; 0 means unknown.
    model_max_output_tokens: u64,
    /// Whether the resolved model accepts mid-conversation system messages.
    supports_mid_convo_system_messages: bool,
    provider_id: String,
    api: ChatApi,
    model: String,
}

enum ProviderAdapter {
    OpenAiResponses(OpenAiProvider),
    OpenAiCompletions(OpenAiCompletionsProvider),
    OpenAiCodexResponses(OpenAiCodexResponsesProvider),
    AzureResponses(AzureOpenAiResponsesProvider),
    Bedrock(BedrockProvider),
    Anthropic(AnthropicProvider),
    GoogleGenAi(GoogleGenAiProvider),
    GoogleVertex(GoogleVertexProvider),
    Mistral(MistralProvider),
    PiMessages(PiMessagesProvider),
}

fn sampling_params_from_value(value: Option<&Value>) -> Option<SamplingParams> {
    value.and_then(Value::as_object).map(|params| {
        params
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    })
}

impl ProviderClient {
    pub(crate) fn new(
        kind: ProviderKind,
        requested_api: Option<ChatApi>,
        model: &str,
        api_key: String,
        base_url: Option<String>,
        google_cloud_project: Option<String>,
        google_cloud_location: Option<String>,
    ) -> Result<Self> {
        let model_record = kind
            .configured_runtime()
            .and_then(|runtime| {
                runtime
                    .models
                    .iter()
                    .find(|record| record.id == model)
                    .cloned()
            })
            .or_else(|| find_model(kind.id(), model));
        let model_api = model_record
            .as_ref()
            .map(|record| {
                ChatApi::from_str(&record.api)
                    .with_context(|| format!("model catalog has unknown API {:?}", record.api))
            })
            .transpose()?;
        let api = match requested_api.or(model_api) {
            Some(api) if kind.supports_chat_api(api) => api,
            Some(api) => bail!("provider {} does not use chat API {api}", kind.id()),
            None if kind.chat_apis().len() == 1 => kind.chat_apis()[0],
            None if kind.chat_apis().is_empty() => {
                bail!("provider {} does not expose a chat API", kind.id())
            }
            None => bail!(
                "provider {} exposes multiple chat APIs; select one with --api",
                kind.id()
            ),
        };
        if api_key.is_empty()
            && !matches!(
                api,
                ChatApi::OpenAiResponses
                    | ChatApi::OpenAiCompletions
                    | ChatApi::AzureOpenAiResponses
                    | ChatApi::OpenAiCodexResponses
                    | ChatApi::BedrockConverseStream
                    | ChatApi::AnthropicMessages
                    | ChatApi::GoogleGenerativeAi
                    | ChatApi::GoogleVertex
                    | ChatApi::MistralConversations
                    | ChatApi::PiMessages
            )
        {
            bail!("provider API credential is empty");
        }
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
        let client = Client::builder()
            .default_headers(model_headers.clone())
            .build()
            .context("create HTTP client")?;
        let model_base_url = model_record
            .as_ref()
            .and_then(|record| record.base_url.clone());
        let default_url = model_base_url
            .clone()
            .or_else(|| kind.base_url().map(str::to_owned))
            .or_else(|| default_base_url(api).map(str::to_owned));
        let base_url = match api {
            ChatApi::AzureOpenAiResponses => {
                Some(resolve_azure_base_url(base_url, model_base_url)?)
            }
            ChatApi::GoogleVertex | ChatApi::BedrockConverseStream => base_url.or(default_url),
            _ => Some(normalize_base_url(base_url.or(default_url), api)?),
        };
        let model_cost = model_record.as_ref().map(|record| record.cost.clone());
        let model_reasoning = model_record
            .as_ref()
            .is_some_and(|record| record.capabilities.reasoning);
        let model_thinking_level_map = model_record
            .as_ref()
            .and_then(|record| record.thinking_level_map.clone());
        let model_image_resize = model_record
            .as_ref()
            .and_then(|record| record.input_limits.as_ref())
            .and_then(|limits| limits.images.as_ref())
            .and_then(|images| images.resize.clone());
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
        let model_context_window = model_record
            .as_ref()
            .map(|record| record.context_window)
            .unwrap_or_default();
        let model_max_output_tokens = model_record
            .as_ref()
            .map(|record| record.max_output_tokens)
            .unwrap_or_default();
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
                let client = Client::builder()
                    .build()
                    .context("create OpenAI Responses client")?;
                ProviderAdapter::OpenAiResponses(OpenAiProvider {
                    client,
                    provider: kind.id().to_owned(),
                    model: model.to_owned(),
                    base_url,
                    api_key,
                    model_headers: model_headers.clone(),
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
                })
            }
            ChatApi::OpenAiCompletions => {
                // This adapter applies model and per-request headers explicitly so caller
                // `None` entries can remove defaults before the request is sent.
                let client = Client::builder()
                    .build()
                    .context("create OpenAI Chat Completions client")?;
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
                    client,
                    model: model.to_owned(),
                    base_url,
                    api_key,
                    model_headers: model_headers.clone(),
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
                    model: model.to_owned(),
                    deployment_name: azure_deployment_name(model),
                    base_url: base_url.expect("Azure Responses requires an endpoint"),
                    api_version: azure_api_version(),
                    api_key,
                    supports_reasoning: model_record
                        .as_ref()
                        .is_some_and(|record| record.capabilities.reasoning),
                    supports_prompt_cache_key: model_record
                        .as_ref()
                        .and_then(|record| record.compat.as_ref())
                        .and_then(|compat| compat.get("promptCacheKeyMode"))
                        .and_then(serde_json::Value::as_str)
                        != Some("disabled"),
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
                let client = Client::builder()
                    .build()
                    .context("create Anthropic client")?;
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
                    model_record,
                })
            }
            ChatApi::GoogleGenerativeAi => {
                // Per-request headers can remove model defaults, so Google
                // adapters merge model headers explicitly instead of relying on
                // reqwest's immutable client defaults.
                let client = Client::builder()
                    .build()
                    .context("create Google Generative AI client")?;
                ProviderAdapter::GoogleGenAi(GoogleGenAiProvider {
                    client,
                    provider: kind.id().to_owned(),
                    model: model.to_owned(),
                    base_url: base_url.expect("Google Generative AI has a default endpoint"),
                    api_key,
                    model_headers: model_headers.clone(),
                })
            }
            ChatApi::GoogleVertex => {
                let client = Client::builder()
                    .build()
                    .context("create Google Vertex client")?;
                ProviderAdapter::GoogleVertex(GoogleVertexProvider::new(
                    GoogleVertexProviderParams {
                        client,
                        model_headers: model_headers.clone(),
                        provider: kind.id().to_owned(),
                        model: model.to_owned(),
                        api_key,
                        base_url,
                        project: google_cloud_project,
                        location: google_cloud_location,
                    },
                )?)
            }
            ChatApi::MistralConversations => {
                // The Mistral adapter merges model and request headers itself so a
                // caller can explicitly remove a default header with `None`.
                let client = Client::builder()
                    .build()
                    .context("create Mistral Conversations client")?;
                ProviderAdapter::Mistral(MistralProvider {
                    client,
                    model: model.to_owned(),
                    base_url: base_url.expect("Mistral has a registered endpoint"),
                    api_key,
                })
            }
            ChatApi::PiMessages => {
                // Pi Messages merges caller header removals after model defaults, so
                // keep model headers out of reqwest's immutable client defaults.
                let client = Client::builder()
                    .build()
                    .context("create Pi Messages client")?;
                ProviderAdapter::PiMessages(PiMessagesProvider {
                    client,
                    provider: kind.id().to_owned(),
                    model: model.to_owned(),
                    base_url: base_url.expect("Pi Messages has a registered endpoint"),
                    api_key,
                    model_headers: model_headers.clone(),
                })
            }
        };
        Ok(Self {
            adapter: provider,
            model_cost,
            model_reasoning,
            model_thinking_level_map,
            model_image_resize,
            model_sampling_params,
            model_sampling_params_by_thinking_level,
            model_context_window,
            model_max_output_tokens,
            supports_mid_convo_system_messages,
            provider_id: kind.id().to_owned(),
            api,
            model: model.to_owned(),
        })
    }

    fn effective_sampling_thinking_level(&self, requested: Option<ThinkingLevel>) -> &'static str {
        const LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
        let requested = match requested {
            None => "off",
            Some(ThinkingLevel::Minimal) => "minimal",
            Some(ThinkingLevel::Low) => "low",
            Some(ThinkingLevel::Medium) => "medium",
            Some(ThinkingLevel::High) => "high",
            Some(ThinkingLevel::Xhigh) => "xhigh",
            Some(ThinkingLevel::Max) => "max",
        };
        let available = LEVELS
            .into_iter()
            .filter(|level| {
                if !self.model_reasoning && *level != "off" {
                    return false;
                }
                let mapped = self
                    .model_thinking_level_map
                    .as_ref()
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

    /// Identity of the request model used to decide which provider-specific
    /// signatures and replay metadata can be sent back on a later turn.
    pub(crate) fn history_identity(&self) -> (&str, &str, &str) {
        (&self.provider_id, self.api.as_str(), &self.model)
    }

    pub(crate) fn model_image_resize(
        &self,
    ) -> Option<&crate::model_catalog::ModelImageResizeOptions> {
        self.model_image_resize.as_ref()
    }

    /// Run the provider's native server-side context compaction, if it has one.
    pub(crate) async fn compact_context(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
    ) -> Result<Option<CodexServerCompaction>> {
        match &self.adapter {
            ProviderAdapter::OpenAiCodexResponses(provider) => {
                let mut on_text = |_text: &str| Ok(());
                provider
                    .compact_context(messages, system, tools, options, &mut on_text)
                    .await
                    .map(Some)
            }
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
        F: FnMut(&str) -> Result<()>,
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
        F: FnMut(&str) -> Result<()>,
        E: FnMut(AssistantStreamEvent) -> Result<()>,
    {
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
        // fits it into the context window. Pi Messages passes `maxTokens` through
        // untouched, and the Codex Responses request body carries no max-output
        // field, so both keep the caller's value.
        if !matches!(
            self.api,
            ChatApi::PiMessages | ChatApi::OpenAiCodexResponses
        ) && (effective_options.max_tokens.is_some() || self.model_max_output_tokens > 0)
        {
            let context_tokens = if self.model_context_window > 0 {
                estimate::estimate_context_tokens(model, system, tools)
            } else {
                0
            };
            if let Some(max_tokens) = estimate::resolve_base_max_tokens(
                self.model_context_window,
                context_tokens,
                self.model_max_output_tokens,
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
        ) && self.supports_mid_convo_system_messages;
        let folded_system;
        let system = if !keeps_mid_convo
            && effective_options
                .mid_convo
                .as_ref()
                .is_some_and(|updates| !updates.is_empty())
        {
            let updates = effective_options.mid_convo.take().unwrap_or_default();
            folded_system = fold_mid_convo(system, &updates);
            folded_system.as_str()
        } else {
            system
        };
        let options = &effective_options;
        let supported_options: &[&str] = match &self.adapter {
            ProviderAdapter::OpenAiResponses(_) => &[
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
                "service_tier",
                "reasoning_summary",
                "cache_retention",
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
            ProviderAdapter::GoogleGenAi(_) => &[
                "api_key",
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
            ],
            ProviderAdapter::PiMessages(_) => &[
                "api_key",
                "env",
                "headers",
                "identity",
                "timeout_ms",
                "signal",
                "http_transport",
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
                "tool_choice",
                "mid_convo",
                "reasoning",
                "service_tier",
                "reasoning_summary",
                "text_verbosity",
                "transport",
                "cache_retention",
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
        };
        let unsupported = options
            .non_default_option_names()
            .into_iter()
            .filter(|name| !supported_options.contains(name))
            .collect::<Vec<_>>();
        if !unsupported.is_empty() {
            bail!(
                "provider API {} does not support request options: {}",
                self.api_name(),
                unsupported.join(", ")
            );
        }

        let completion = match &self.adapter {
            ProviderAdapter::OpenAiResponses(provider) => {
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
        let fallback_cost = match &self.adapter {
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
            let mut calculated =
                calculate_usage_cost(cost, usage, completion.cost_multiplier.unwrap_or(1.0));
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
        match &self.adapter {
            ProviderAdapter::OpenAiResponses(_) => "openai-responses",
            ProviderAdapter::OpenAiCompletions(_) => "openai-completions",
            ProviderAdapter::OpenAiCodexResponses(_) => "openai-codex-responses",
            ProviderAdapter::AzureResponses(_) => "azure-openai-responses",
            ProviderAdapter::Bedrock(_) => "bedrock-converse-stream",
            ProviderAdapter::Anthropic(_) => "anthropic-messages",
            ProviderAdapter::GoogleGenAi(_) => "google-generative-ai",
            ProviderAdapter::GoogleVertex(_) => "google-vertex",
            ProviderAdapter::Mistral(_) => "mistral-conversations",
            ProviderAdapter::PiMessages(_) => "pi-messages",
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
    let rate = |base: Option<f64>, tier_rate: Option<f64>| tier_rate.or(base).unwrap_or_default();
    let input_rate = rate(model.input, tier.and_then(|tier| tier.input));
    let output_rate = rate(model.output, tier.and_then(|tier| tier.output));
    let cache_read_rate = rate(model.cache_read, tier.and_then(|tier| tier.cache_read));
    let cache_write_rate = rate(model.cache_write, tier.and_then(|tier| tier.cache_write));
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

fn default_base_url(api: ChatApi) -> Option<&'static str> {
    match api {
        ChatApi::OpenAiCompletions | ChatApi::OpenAiResponses => Some("https://api.openai.com/v1"),
        ChatApi::AnthropicMessages => Some("https://api.anthropic.com"),
        ChatApi::GoogleGenerativeAi => Some("https://generativelanguage.googleapis.com/v1beta"),
        ChatApi::MistralConversations => Some("https://api.mistral.ai"),
        ChatApi::PiMessages => Some("https://radius.pi.dev"),
        ChatApi::AzureOpenAiResponses
        | ChatApi::OpenAiCodexResponses
        | ChatApi::GoogleVertex
        | ChatApi::BedrockConverseStream => None,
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
    use crate::{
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
        let transport = Arc::new(CaptureTransport::default());
        let kind = ProviderKind::with_runtime(
            None,
            ConfiguredProviderRuntime {
                id: "custom".to_owned(),
                name: Some("Custom".to_owned()),
                base_url: Some("https://example.test/v1".to_owned()),
                api_key: None,
                api: None,
                headers: BTreeMap::new(),
                auth_header: false,
                models: vec![configured_model(api)],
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

    fn image_message() -> Vec<Message> {
        vec![Message::UserWithImages {
            text: "inspect this".to_owned(),
            images: vec![ImageContent {
                kind: "image".to_owned(),
                data: "aGVsbG8=".to_owned(),
                mime_type: "image/png".to_owned(),
            }],
            timestamp: 0,
        }]
    }

    async fn captured_body(api: ChatApi) -> Value {
        let (client, transport) = configured_client(api);
        let options = ProviderRequestOptions {
            http_transport: Some(transport.clone()),
            reasoning: Some(ThinkingLevel::High),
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

        let input = body["input"].as_array().expect("input");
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
}
