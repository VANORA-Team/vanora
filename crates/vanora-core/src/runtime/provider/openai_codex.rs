//! OpenAI Codex's ChatGPT-hosted Responses API adapter.
//!
//! Codex does not use the public OpenAI `/v1/responses` endpoint. It requires
//! the ChatGPT backend route, a bearer token containing the ChatGPT account
//! claim, and Codex-specific request headers.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    sync::{
        Mutex as StdMutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use reqwest::{
    Client, Response, Url,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::{Instant, timeout};

use super::ServerCompaction;
use super::callbacks::{StreamEventCallback, TextCallback};
use super::responses_common::{
    prepare_responses_messages, request_effort_baseline, request_service_tier,
};
use super::responses_stream::{ResponseStream, StreamResult};
use super::sse::{SseFramer, SseFraming, join_data_lines};
use crate::runtime::tool_sampling::resolve_grammar_tool_input_properties;
use crate::runtime::{
    AssistantStreamEvent, ClientIdentity, ProviderCallContext, ProviderHttpMethod,
    ProviderHttpRequest, ProviderHttpResponse, ProviderRequestOptions, ProviderResponse,
    StandardUserAgent, ThinkingLevel, ToolChoice, UserAgentMode,
    model::{Completion, Message, ToolSpec},
};

use super::responses_websocket::{ResponseInterrupt, WebSocketPool, WebSocketRequest};

pub(super) const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api";
const JWT_AUTH_CLAIM: &str = "https://api.openai.com/auth";
const CODEX_WEBSOCKET_BETA: &str = "responses_websockets=2026-02-06";
const CODEX_LITE_METADATA: &str = "ws_request_header_x_openai_internal_codex_responses_lite";
const CODEX_REQUEST_COMPRESSION_ZSTD_LEVEL: i32 = 3;
const NON_VISION_USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const DEFAULT_MAX_RETRIES: u32 = 0;
const BASE_RETRY_DELAY: Duration = Duration::from_secs(1);
const DEFAULT_MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
// The Responses API rejects max_output_tokens below 16.
const MIN_OUTPUT_TOKENS: u32 = 16;

static NEXT_CODEX_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// How long a fetched plan quota serves before a request fetches it again.
const CODEX_PLAN_QUOTA_TTL: Duration = Duration::from_secs(60);
/// How long one plan quota fetch may take before it gives up.
const CODEX_PLAN_QUOTA_TIMEOUT: Duration = Duration::from_secs(10);

/// The last plan quota fetched for one ChatGPT account, and whether a fetch is under way.
#[derive(Default)]
struct CodexPlanQuotaEntry {
    fetched_at: Option<Instant>,
    fetching: bool,
    quota: Option<crate::runtime::PlanQuota>,
}

/// Plan quotas by ChatGPT account. The quota belongs to the account, not to one session, so the
/// tabs signed in to the same account share one fetch.
static CODEX_PLAN_QUOTAS: OnceLock<StdMutex<HashMap<String, CodexPlanQuotaEntry>>> =
    OnceLock::new();

fn codex_plan_quotas() -> std::sync::MutexGuard<'static, HashMap<String, CodexPlanQuotaEntry>> {
    CODEX_PLAN_QUOTAS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The plan quota the ChatGPT backend reports for `account_id`, from its `wham/usage` endpoint:
/// `None` when it answers without one.
async fn fetch_codex_plan_quota(
    client: &Client,
    token: &str,
    account_id: &str,
) -> Result<Option<crate::runtime::PlanQuota>> {
    let request = client
        .get(format!("{DEFAULT_CODEX_BASE_URL}/wham/usage"))
        .bearer_auth(token)
        .header("chatgpt-account-id", account_id)
        .header("originator", "pi")
        .header("user-agent", codex_user_agent(None))
        .send();
    let response = timeout(CODEX_PLAN_QUOTA_TIMEOUT, request)
        .await
        .context("Codex plan quota request timed out")?
        .context("send Codex plan quota request")?;
    if !response.status().is_success() {
        return Ok(None);
    }
    let body: Value = response
        .json()
        .await
        .context("read Codex plan quota reply")?;
    Ok(crate::runtime::plan_quota_from_codex_usage(&body))
}

/// Responses adapter for the ChatGPT Codex backend.
///
/// `api_key` is the explicit ChatGPT/Codex access token. This adapter consumes
/// it directly and deliberately does not implement OAuth login or refresh.
pub(crate) struct OpenAiCodexResponsesProvider {
    pub websockets: WebSocketPool,
    pub client: Client,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key: String,
    pub model_headers: HeaderMap,
    pub supports_reasoning: bool,
    pub thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    pub model_record: Option<crate::runtime::model_catalog::ModelRecord>,
}

struct RequestSseParams<'a> {
    endpoint: &'a Url,
    request_body: &'a Value,
    api_key: &'a str,
    account_id: &'a str,
    grammar_tool_input_properties: &'a BTreeMap<String, String>,
    session_id: Option<&'a str>,
    model_headers: &'a HeaderMap,
    options: &'a ProviderRequestOptions,
    call_context: &'a ProviderCallContext,
}

impl OpenAiCodexResponsesProvider {
    /// The ChatGPT account whose plan quota this adapter can read: only the ChatGPT backend
    /// answers `wham/usage`, so an adapter pointed at another base URL reads none.
    fn plan_quota_account(&self) -> Option<String> {
        let default_backend = self
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .is_none_or(|base| base.trim_end_matches('/') == DEFAULT_CODEX_BASE_URL);
        default_backend
            .then(|| extract_account_id(&self.api_key).ok())
            .flatten()
    }

    /// The account's plan quota as last fetched, when one has been.
    pub(crate) fn plan_quota(&self) -> Option<crate::runtime::PlanQuota> {
        let account = self.plan_quota_account()?;
        codex_plan_quotas().get(&account)?.quota.clone()
    }

    /// A future that reads the account's plan quota now, for a frontend that shows it before the
    /// first request: the quota fetched in the last minute when there is one, else a fresh fetch.
    pub(crate) fn plan_quota_fetch(
        &self,
    ) -> Option<futures_util::future::BoxFuture<'static, Option<crate::runtime::PlanQuota>>> {
        let account = self.plan_quota_account()?;
        let client = self.client.clone();
        let token = self.api_key.clone();
        Some(Box::pin(async move {
            {
                let quotas = codex_plan_quotas();
                if let Some(entry) = quotas.get(&account)
                    && entry
                        .fetched_at
                        .is_some_and(|fetched| fetched.elapsed() < CODEX_PLAN_QUOTA_TTL)
                {
                    return entry.quota.clone();
                }
            }
            let quota = fetch_codex_plan_quota(&client, &token, &account)
                .await
                .ok()
                .flatten();
            let mut quotas = codex_plan_quotas();
            let entry = quotas.entry(account).or_default();
            entry.fetched_at = Some(Instant::now());
            if quota.is_some() {
                entry.quota = quota;
            }
            entry.quota.clone()
        }))
    }

    /// Fetches the account's plan quota in the background when the last fetch is older than a
    /// minute. A request calls it as it starts, so the quota is in by the time the response ends
    /// and no request waits on it.
    pub(crate) fn refresh_plan_quota(&self) {
        let Some(account) = self.plan_quota_account() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        {
            let mut quotas = codex_plan_quotas();
            let entry = quotas.entry(account.clone()).or_default();
            if entry.fetching
                || entry
                    .fetched_at
                    .is_some_and(|fetched| fetched.elapsed() < CODEX_PLAN_QUOTA_TTL)
            {
                return;
            }
            entry.fetching = true;
        }
        let client = self.client.clone();
        let token = self.api_key.clone();
        runtime.spawn(async move {
            // A failed fetch keeps the last quota and waits out the same minute before retrying.
            let quota = fetch_codex_plan_quota(&client, &token, &account)
                .await
                .ok()
                .flatten();
            let mut quotas = codex_plan_quotas();
            let entry = quotas.entry(account).or_default();
            entry.fetching = false;
            entry.fetched_at = Some(Instant::now());
            if quota.is_some() {
                entry.quota = quota;
            }
        });
    }

    fn is_persistent(&self, options: &ProviderRequestOptions) -> bool {
        options.reasoning == Some(ThinkingLevel::Persistent)
            && self
                .model_record
                .as_ref()
                .is_some_and(|record| super::codex_tiers::persistent_budget(record).is_some())
    }

    fn default_non_persistent_level(&self) -> ThinkingLevel {
        self.model_record
            .as_ref()
            .and_then(crate::runtime::ModelRecord::default_non_persistent_thinking_level)
            .unwrap_or(ThinkingLevel::Medium)
    }

    /// Effort carried by configuration_update items, or `None` when the model
    /// does not accept them. Used for the request body and the start snapshot.
    pub(crate) fn configuration_update_effort(
        &self,
        options: &ProviderRequestOptions,
    ) -> Option<String> {
        codex_configuration_update_effort(
            self.model_record
                .as_ref()
                .and_then(|record| record.compat.as_ref()),
            self.supports_reasoning,
            self.thinking_level_map.as_ref(),
            options,
            self.is_persistent(options),
            self.default_non_persistent_level(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn complete_with_stream_events(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        interrupt: &ResponseInterrupt,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        if options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
        {
            bail!("OpenAI Codex request was aborted");
        }
        let api_key = options
            .api_key
            .as_ref()
            .map(|api_key| api_key.expose_secret())
            .unwrap_or(&self.api_key);
        if api_key.is_empty() {
            bail!("No API key for provider: openai-codex");
        }
        // The per-call credential must still identify a ChatGPT account. A
        // generic OpenAI API key is not valid for the Codex backend.
        let account_id = extract_account_id(api_key)?;
        let model_record = self.model_record.as_ref();
        let model_compat = model_record.and_then(|record| record.compat.as_ref());
        let supports_images = model_record.is_some_and(|record| {
            record
                .capabilities
                .input_modalities
                .iter()
                .any(|modality| modality == "image")
        });
        let supports_openai_grammar_tools = model_compat
            .and_then(|compat| {
                compat
                    .get("supportsOpenAIGrammarTools")
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false);
        let instruction_role = if self.supports_reasoning
            && model_compat
                .and_then(|compat| compat.get("supportsDeveloperRole"))
                .and_then(Value::as_bool)
                != Some(false)
        {
            "developer"
        } else {
            "system"
        };
        let grammar_tool_input_properties =
            resolve_grammar_tool_input_properties(tools, supports_openai_grammar_tools)?;
        let configuration_update_effort = self.configuration_update_effort(options);
        let mut input = Vec::with_capacity(messages.len() + 2);
        if !system.is_empty() {
            input.push(json!({"role": instruction_role, "content": system}));
        }
        let is_persistent = self.is_persistent(options);
        let default_level = self.default_non_persistent_level();
        input.extend(codex_input(
            messages,
            &grammar_tool_input_properties,
            &self.model,
            supports_images,
            is_persistent,
            configuration_update_effort.as_deref(),
        )?);
        let supports_strict_mode = model_compat
            .and_then(|compat| compat.get("supportsStrictMode").and_then(Value::as_bool))
            .unwrap_or(true);
        let tool_definitions = super::responses_tools::ToolReplay {
            provider: "openai-codex",
            model: &self.model,
            compat: model_compat,
            instruction_role,
            options: super::openai::ResponsesToolOptions {
                supports_strict_mode,
                supports_openai_grammar_tools,
                default_strict_marker: supports_strict_mode.then(codex_default_strict_marker),
            },
        }
        .render(&mut input, 0, messages, tools, options.mid_convo.as_deref())?;
        let request_effort_baseline =
            request_effort_baseline(&mut input, configuration_update_effort.as_deref());

        let endpoint = codex_endpoint(self.base_url.as_deref())?;
        let prompt_cache_key = codex_prompt_cache_key(options, model_compat);
        let mut request_body = json!({
            "model": self.model,
            "store": false,
            "stream": true,
            "input": input,
            "text": {"verbosity": "low"},
            "include": ["reasoning.encrypted_content"],
            "tool_choice": "auto",
            "parallel_tool_calls": true
        });
        if let Some(service_tier) = request_service_tier(options) {
            request_body["service_tier"] = json!(service_tier);
        }
        if let Some(text_verbosity) = options
            .text_verbosity
            .as_deref()
            .filter(|text_verbosity| !text_verbosity.is_empty())
        {
            request_body["text"]["verbosity"] = json!(text_verbosity);
        }
        if let Some(prompt_cache_key) = prompt_cache_key.as_deref() {
            request_body["prompt_cache_key"] = json!(prompt_cache_key);
        }
        if !tool_definitions.is_empty() {
            request_body["tools"] = json!(tool_definitions);
        }
        if let Some(max_tokens) = options.max_tokens.filter(|max_tokens| *max_tokens > 0)
            && model_compat
                .and_then(|compat| compat.get("supportsMaxOutputTokens"))
                .and_then(Value::as_bool)
                != Some(false)
        {
            request_body["max_output_tokens"] = json!(max_tokens.max(MIN_OUTPUT_TOKENS));
        }
        apply_codex_generation_options(
            &mut request_body,
            self.supports_reasoning,
            self.thinking_level_map.as_ref(),
            request_effort_baseline.as_deref(),
            options,
            is_persistent,
            default_level,
        )?;

        let call_context = ProviderCallContext {
            provider: "openai-codex".to_owned(),
            api: "openai-codex-responses".to_owned(),
            model: self.model.clone(),
        };
        if options.on_payload.is_some() {
            await_codex_future(
                crate::runtime::provider::request::apply_on_payload_hook(
                    options.on_payload.as_ref(),
                    &mut request_body,
                    &call_context,
                ),
                None,
                options.signal.as_ref(),
                None,
            )
            .await?;
        }

        super::cache_trace::request(options, &call_context, &request_body);
        let mut emit_stream_event = super::responses_websocket::start_once(on_stream_event);
        let session_id = options
            .session_id
            .as_deref()
            .filter(|_| options.cache_retention != Some(super::CacheRetention::None));
        if options.transport != Some(super::PreferredTransport::Sse) && request_body.is_object() {
            let request_id = session_id
                .map(str::to_owned)
                .unwrap_or_else(next_codex_session_id);
            let headers = codex_request_headers(
                &self.model_headers,
                options,
                api_key,
                &account_id,
                Some(&request_id),
                true,
            )?;
            let official = endpoint.as_str() == "https://chatgpt.com/backend-api/codex/responses";
            let lite = official && supports_lite(&request_body, model_compat);
            let request = WebSocketRequest {
                endpoint: endpoint.as_str(),
                headers,
                body: &request_body,
                allow_continuation: model_compat
                    .and_then(|c| c["supportsWebSocketContinuation"].as_bool())
                    .unwrap_or(true),
                session_id,
                options,
                context: &call_context,
                interrupt,
                grammar: &grammar_tool_input_properties,
                message_index: messages.len(),
                prepare_frame: lite.then_some(apply_lite_options),
                send_interrupt: !official || lite,
                io_timeout_ms: options.timeout_ms,
            };
            if let Some(mut completion) = request
                .complete(&self.websockets, on_text, &mut emit_stream_event)
                .await?
            {
                completion.provider_thinking_level = configuration_update_effort;
                return Ok(completion);
            }
        }
        let mut completion = self
            .request_sse(
                RequestSseParams {
                    endpoint: &endpoint,
                    request_body: &request_body,
                    api_key,
                    account_id: &account_id,
                    grammar_tool_input_properties: &grammar_tool_input_properties,
                    session_id,
                    model_headers: &self.model_headers,
                    options,
                    call_context: &call_context,
                },
                on_text,
                &mut emit_stream_event,
            )
            .await?
            .completion;
        completion.provider_thinking_level = configuration_update_effort;
        Ok(completion)
    }

    /// Ask the ChatGPT Codex Responses backend to compact an existing context.
    ///
    /// Codex's V2 flow uses a request-only `compaction_trigger` item rather
    /// than the public `/responses/compact` endpoint. The server returns an
    /// opaque `compaction` item that callers must preserve for later replay.
    pub(crate) async fn compact_context(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_event_text: &mut TextCallback<'_>,
    ) -> Result<ServerCompaction> {
        if codex_request_cancelled(options) {
            bail!("OpenAI Codex request was aborted");
        }
        let api_key = options
            .api_key
            .as_ref()
            .map(|api_key| api_key.expose_secret())
            .unwrap_or(&self.api_key);
        if api_key.is_empty() {
            bail!("No API key for provider: openai-codex");
        }
        let account_id = extract_account_id(api_key)?;
        let model_record = self.model_record.as_ref();
        let model_compat = model_record.and_then(|record| record.compat.as_ref());
        let supports_images = model_record.is_some_and(|record| {
            record
                .capabilities
                .input_modalities
                .iter()
                .any(|modality| modality == "image")
        });
        let supports_openai_grammar_tools = model_compat
            .and_then(|compat| compat.get("supportsOpenAIGrammarTools"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let grammar_tool_input_properties =
            resolve_grammar_tool_input_properties(tools, supports_openai_grammar_tools)?;
        let instruction_role = if self.supports_reasoning
            && model_compat
                .and_then(|compat| compat.get("supportsDeveloperRole"))
                .and_then(Value::as_bool)
                != Some(false)
        {
            "developer"
        } else {
            "system"
        };
        let configuration_update_effort = self.configuration_update_effort(options);
        let mut input = Vec::with_capacity(messages.len() + 2);
        if !system.is_empty() {
            input.push(json!({"role": instruction_role, "content": system}));
        }
        let is_persistent = self.is_persistent(options);
        let default_level = self.default_non_persistent_level();
        input.extend(codex_input(
            messages,
            &grammar_tool_input_properties,
            &self.model,
            supports_images,
            is_persistent,
            configuration_update_effort.as_deref(),
        )?);
        let supports_strict_mode = model_compat
            .and_then(|compat| compat.get("supportsStrictMode"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let tool_definitions = super::responses_tools::ToolReplay {
            provider: "openai-codex",
            model: &self.model,
            compat: model_compat,
            instruction_role,
            options: super::openai::ResponsesToolOptions {
                supports_strict_mode,
                supports_openai_grammar_tools,
                default_strict_marker: supports_strict_mode.then(codex_default_strict_marker),
            },
        }
        .render(&mut input, 0, messages, tools, options.mid_convo.as_deref())?;
        let request_effort_baseline =
            request_effort_baseline(&mut input, configuration_update_effort.as_deref());
        // This control is sent only with the compaction request; it is not
        // persisted as part of the compacted transcript.
        input.push(json!({"type": "compaction_trigger"}));
        let prompt_cache_key = codex_prompt_cache_key(options, model_compat);
        let mut request_body = json!({
            "model": self.model,
            "store": false,
            "stream": true,
            "input": input,
            "text": {"verbosity": "low"},
            "include": ["reasoning.encrypted_content"],
            "tool_choice": "auto",
            "parallel_tool_calls": true
        });
        if let Some(service_tier) = request_service_tier(options) {
            request_body["service_tier"] = json!(service_tier);
        }
        if let Some(prompt_cache_key) = prompt_cache_key.as_deref() {
            request_body["prompt_cache_key"] = json!(prompt_cache_key);
        }
        if !tool_definitions.is_empty() {
            request_body["tools"] = json!(tool_definitions);
        }
        let mut compaction_options = options.clone();
        compaction_options.temperature = None;
        compaction_options.tool_choice = None;
        compaction_options.max_tokens = None;
        compaction_options.sampling_params = None;
        apply_codex_generation_options(
            &mut request_body,
            self.supports_reasoning,
            self.thinking_level_map.as_ref(),
            request_effort_baseline.as_deref(),
            &compaction_options,
            is_persistent,
            default_level,
        )?;

        let endpoint = codex_endpoint(self.base_url.as_deref())?;
        let call_context = ProviderCallContext {
            provider: "openai-codex".to_owned(),
            api: "openai-codex-responses".to_owned(),
            model: self.model.clone(),
        };
        if options.on_payload.is_some() {
            await_codex_future(
                crate::runtime::provider::request::apply_on_payload_hook(
                    options.on_payload.as_ref(),
                    &mut request_body,
                    &call_context,
                ),
                None,
                options.signal.as_ref(),
                None,
            )
            .await?;
        }

        super::cache_trace::request(options, &call_context, &request_body);
        // Compaction requests use the Responses stream and do not reuse a
        // generation WebSocket continuation.
        let stream = self
            .request_sse(
                RequestSseParams {
                    endpoint: &endpoint,
                    request_body: &request_body,
                    api_key,
                    account_id: &account_id,
                    grammar_tool_input_properties: &grammar_tool_input_properties,
                    session_id: options
                        .session_id
                        .as_deref()
                        .filter(|_| options.cache_retention != Some(super::CacheRetention::None)),
                    model_headers: &self.model_headers,
                    options,
                    call_context: &call_context,
                },
                on_event_text,
                &mut |_| Ok(()),
            )
            .await?;
        let completion = stream.completion;
        if completion.stop_reason.as_deref() != Some("stop") {
            bail!(
                "OpenAI Codex server compaction failed: {}",
                completion
                    .error_message
                    .as_deref()
                    .or(completion.stop_reason.as_deref())
                    .unwrap_or("response did not complete")
            );
        }
        let response_id = completion
            .response_id
            .context("OpenAI Codex compaction response is missing its response ID")?;
        let mut compaction_items = stream.compaction_items;
        let compaction_item = match (compaction_items.len(), compaction_items.pop()) {
            (1, Some(item)) => item,
            (count, _) => {
                bail!(
                    "OpenAI Codex server compaction expected exactly one compaction output item, got {count} from {} output items",
                    stream.output_item_count
                );
            }
        };
        Ok(ServerCompaction {
            compaction_item,
            response_id,
            usage: completion.usage,
        })
    }

    async fn request_sse(
        &self,
        params: RequestSseParams<'_>,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<StreamResult> {
        let RequestSseParams {
            endpoint,
            request_body,
            api_key,
            account_id,
            grammar_tool_input_properties,
            session_id,
            model_headers,
            options,
            call_context,
        } = params;
        let mut headers = codex_request_headers(
            model_headers,
            options,
            api_key,
            account_id,
            session_id,
            false,
        )?;
        let uncompressed_body =
            serde_json::to_vec(request_body).context("encode OpenAI Codex request")?;
        let body =
            match zstd::bulk::compress(&uncompressed_body, CODEX_REQUEST_COMPRESSION_ZSTD_LEVEL) {
                Ok(compressed_body) => {
                    insert_codex_header(&mut headers, "content-encoding", "zstd")?;
                    compressed_body
                }
                // Pi falls back to its original JSON body if zstd is unavailable or
                // compression fails. Keep the same behavior and omit the generated
                // encoding header in that case.
                Err(_) => uncompressed_body,
            };
        let wire_headers = header_map_to_wire(&headers);
        let max_retries = options.max_retries.unwrap_or(DEFAULT_MAX_RETRIES);
        let removes_model_default = options.headers.as_ref().is_some_and(|headers| {
            headers.iter().any(|(name, value)| {
                value.is_none()
                    && model_headers
                        .keys()
                        .any(|model_name| model_name.as_str().eq_ignore_ascii_case(name))
            })
        });
        let client = if let Some(env) = options.env.as_ref() {
            codex_client_with_env(endpoint, env)?
        } else if removes_model_default {
            super::http_client_builder()
                .build()
                .context("create OpenAI Codex request client")?
        } else {
            self.client.clone()
        };

        for attempt in 0..=max_retries {
            if options
                .signal
                .as_ref()
                .is_some_and(|signal| signal.is_cancelled())
            {
                bail!("OpenAI Codex request was aborted");
            }
            let mut response = match send_codex_request(
                &client,
                options.http_transport.as_ref(),
                endpoint,
                &headers,
                &wire_headers,
                &body,
                options,
            )
            .await
            {
                Ok(response) => response,
                Err(error)
                    if attempt < max_retries
                        && !codex_request_cancelled(options)
                        && !error.to_string().contains("usage limit") =>
                {
                    codex_retry_sleep(attempt, None, options).await?;
                    continue;
                }
                Err(error) => return Err(error.context("send OpenAI Codex Responses SSE request")),
            };

            let metadata = response.metadata();
            if let Some(hook) = options.on_response.as_ref()
                && let Err(error) = await_codex_future(
                    hook(&metadata, call_context),
                    None,
                    options.signal.as_ref(),
                    None,
                )
                .await
            {
                if attempt < max_retries
                    && !codex_request_cancelled(options)
                    && !error.to_string().contains("usage limit")
                {
                    codex_retry_sleep(attempt, None, options).await?;
                    continue;
                }
                return Err(error);
            }
            if !(200..300).contains(&metadata.status) {
                let body = match response.read_body(options.signal.as_ref()).await {
                    Ok(body) => body,
                    Err(error)
                        if attempt < max_retries
                            && !codex_request_cancelled(options)
                            && !error.to_string().contains("usage limit") =>
                    {
                        codex_retry_sleep(attempt, None, options).await?;
                        continue;
                    }
                    Err(error) => {
                        return Err(error.context("read OpenAI Codex error response body"));
                    }
                };
                let body_text = String::from_utf8_lossy(&body).into_owned();
                if attempt < max_retries && codex_retryable_status(metadata.status, &body_text) {
                    let delay = codex_retry_after_delay(&metadata);
                    codex_retry_sleep(attempt, delay, options).await?;
                    continue;
                }
                bail!("{}", codex_http_error_message(metadata.status, &body_text));
            }
            // The response headers are in hand, so the assistant stream has
            // started even if the first SSE payload never arrives or fails to
            // parse.
            on_stream_event(AssistantStreamEvent::Start)?;

            let mut reader = CodexSseReader::new(response);
            let mut accumulator = ResponseStream::new(
                grammar_tool_input_properties,
                call_context,
                request_service_tier(options),
            );
            let mut raw_hook_error = None;
            let stream_result = async {
                while let Some(event) = reader.next_event(options.signal.as_ref()).await? {
                    if event == "[DONE]" {
                        continue;
                    }
                    let payload: Value = serde_json::from_str(&event)
                        .context("parse OpenAI Codex Responses stream event")?;
                    if let Some(hook) = options.on_provider_stream_event.as_ref()
                        && let Err(error) = await_codex_future(
                            hook(&payload, call_context),
                            None,
                            options.signal.as_ref(),
                            None,
                        )
                        .await
                    {
                        raw_hook_error = Some(error.context("OpenAI Codex stream event hook"));
                        return Err(anyhow::anyhow!("OpenAI Codex stream event hook failed"));
                    }
                    accumulator.consume(payload, on_text, on_stream_event)?;
                    if accumulator.terminal {
                        break;
                    }
                }
                Ok::<(), anyhow::Error>(())
            };
            let stream_result = {
                tokio::pin!(stream_result);
                if let Some(signal) = options.signal.as_ref() {
                    tokio::select! {
                        biased;
                        _ = signal.cancelled() => Err(anyhow::anyhow!("OpenAI Codex request was aborted")),
                        result = &mut stream_result => result,
                    }
                } else {
                    stream_result.await
                }
            };
            if let Some(error) = raw_hook_error {
                return Err(error);
            }
            if let Err(error) = stream_result {
                accumulator.record_stream_error(error, codex_request_cancelled(options));
            }
            if codex_request_cancelled(options) {
                accumulator.record_error("OpenAI Codex request was aborted".to_owned(), true);
            }
            return Ok(accumulator.finish());
        }

        bail!("OpenAI Codex SSE request exhausted retries")
    }
}

enum CodexHttpResponse {
    Reqwest(Response),
    Injected(ProviderHttpResponse),
}

impl CodexHttpResponse {
    fn metadata(&self) -> ProviderResponse {
        match self {
            Self::Reqwest(response) => ProviderResponse {
                status: response.status().as_u16(),
                status_text: response.status().canonical_reason().map(str::to_owned),
                headers: response
                    .headers()
                    .iter()
                    .filter_map(|(name, value)| {
                        value
                            .to_str()
                            .ok()
                            .map(|value| (name.as_str().to_ascii_lowercase(), value.to_owned()))
                    })
                    .collect(),
            },
            Self::Injected(response) => response.metadata.clone(),
        }
    }

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Reqwest(response) => response
                .chunk()
                .await
                .context("read OpenAI Codex SSE stream")
                .map(|chunk| chunk.map(|chunk| chunk.to_vec())),
            Self::Injected(response) => response.body.next_streamed_chunk("OpenAI Codex SSE").await,
        }
    }

    async fn read_body(
        &mut self,
        signal: Option<&crate::runtime::CancellationToken>,
    ) -> Result<Vec<u8>> {
        let mut body = Vec::new();
        loop {
            let chunk = next_codex_chunk(self, signal).await?;
            let Some(chunk) = chunk else {
                return Ok(body);
            };
            body.extend_from_slice(&chunk);
        }
    }
}

struct CodexSseReader {
    response: CodexHttpResponse,
    framer: SseFramer,
}

impl CodexSseReader {
    fn new(response: CodexHttpResponse) -> Self {
        Self {
            response,
            framer: SseFramer::new(SseFraming::BlankLine).strip_first_bom(),
        }
    }

    async fn next_event(
        &mut self,
        signal: Option<&crate::runtime::CancellationToken>,
    ) -> Result<Option<String>> {
        if self.framer.is_finished() {
            return Ok(None);
        }
        loop {
            if let Some(frame) = self.framer.next_frame() {
                if let Some(event) = codex_frame_data(&frame) {
                    return Ok(Some(event));
                }
                continue;
            }
            let chunk = next_codex_chunk(&mut self.response, signal).await?;
            let Some(chunk) = chunk else {
                self.framer.finish();
                // A final event may arrive without its closing blank line.
                return Ok(self
                    .framer
                    .take_remaining()
                    .and_then(|frame| codex_frame_data(&frame)));
            };
            self.framer.push(&chunk)?;
        }
    }
}

async fn next_codex_chunk(
    response: &mut CodexHttpResponse,
    signal: Option<&crate::runtime::CancellationToken>,
) -> Result<Option<Vec<u8>>> {
    if let Some(signal) = signal {
        tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("OpenAI Codex request was aborted"),
            chunk = response.next_chunk() => chunk,
        }
    } else {
        response.next_chunk().await
    }
}

fn codex_frame_data(frame: &str) -> Option<String> {
    let data = join_data_lines(
        frame
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|line| line.strip_prefix(' ').unwrap_or(line).trim()),
    )?;
    let trimmed = data.trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == data.len() {
        Some(data)
    } else {
        Some(trimmed.to_owned())
    }
}

async fn send_codex_request(
    client: &Client,
    transport: Option<&std::sync::Arc<dyn super::ProviderTransport>>,
    endpoint: &Url,
    headers: &HeaderMap,
    wire_headers: &BTreeMap<String, String>,
    body: &[u8],
    options: &ProviderRequestOptions,
) -> Result<CodexHttpResponse> {
    let timeout_message = options.timeout_ms.map(|timeout_ms| {
        format!("OpenAI Codex SSE response headers timed out after {timeout_ms}ms")
    });
    if let Some(transport) = transport {
        let send = transport.send(ProviderHttpRequest {
            method: ProviderHttpMethod::Post,
            url: endpoint.to_string(),
            headers: wire_headers.clone(),
            body: Some(body.to_vec()),
            timeout_ms: options.timeout_ms.filter(|timeout_ms| *timeout_ms > 0),
        });
        let response = await_codex_future(
            send,
            options.timeout_ms,
            options.signal.as_ref(),
            timeout_message.as_deref(),
        )
        .await?;
        return Ok(CodexHttpResponse::Injected(response));
    }

    // Build a client without model defaults: explicit `None` request headers
    // must remove model headers just as Pi's Headers.delete does.
    let request = client
        .post(endpoint.clone())
        .headers(headers.clone())
        .body(body.to_vec());
    let send = async move { request.send().await.map_err(anyhow::Error::from) };
    let response = await_codex_future(
        send,
        options.timeout_ms,
        options.signal.as_ref(),
        timeout_message.as_deref(),
    )
    .await?;
    Ok(CodexHttpResponse::Reqwest(response))
}

fn codex_client_with_env(endpoint: &Url, env: &BTreeMap<String, String>) -> Result<Client> {
    let scheme = endpoint.scheme();
    let proxy = codex_env_value(env, &format!("{scheme}_proxy"))
        .filter(|value| !value.is_empty())
        .or_else(|| codex_env_value(env, "all_proxy").filter(|value| !value.is_empty()));
    let no_proxy = codex_env_value(env, "no_proxy").unwrap_or_default();
    let mut builder = super::http_client_builder().no_proxy();
    if let Some(proxy) = proxy.filter(|_| !codex_no_proxy_matches(&no_proxy, endpoint)) {
        let proxy = if proxy.contains("://") {
            proxy
        } else {
            format!("{scheme}://{proxy}")
        };
        let proxy_url =
            Url::parse(&proxy).with_context(|| format!("invalid Codex proxy URL: {proxy}"))?;
        if !matches!(proxy_url.scheme(), "http" | "https") {
            bail!("Codex proxy URLs must use http or https");
        }
        builder = builder
            .proxy(reqwest::Proxy::all(proxy_url.as_str()).context("configure Codex HTTP proxy")?);
    }
    builder
        .build()
        .context("create OpenAI Codex request client")
}

fn codex_env_value(env: &BTreeMap<String, String>, name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let upper = name.to_ascii_uppercase();
    env.get(&lower)
        .or_else(|| env.get(&upper))
        .cloned()
        .or_else(|| std::env::var(&lower).ok())
        .or_else(|| std::env::var(&upper).ok())
}

fn codex_no_proxy_matches(no_proxy: &str, endpoint: &Url) -> bool {
    if no_proxy.trim() == "*" {
        return true;
    }
    let host = endpoint.host_str().unwrap_or_default().to_ascii_lowercase();
    let port = endpoint.port_or_known_default().unwrap_or_default();
    no_proxy
        .split([',', ' ', '\t', '\n'])
        .filter(|entry| !entry.trim().is_empty())
        .any(|entry| {
            let entry = entry.trim().to_ascii_lowercase();
            let (entry_host, entry_port) = if entry.starts_with('[') {
                match entry.find(']') {
                    Some(end) => {
                        let host = &entry[1..end];
                        let suffix = &entry[end + 1..];
                        let port = suffix
                            .strip_prefix(':')
                            .and_then(|port| port.parse::<u16>().ok());
                        (host, port)
                    }
                    None => (entry.as_str(), None),
                }
            } else if entry.matches(':').count() == 1 {
                let (host, port) = entry.split_once(':').expect("one colon was counted");
                (host, port.parse::<u16>().ok())
            } else {
                (entry.as_str(), None)
            };
            if entry_port.is_some_and(|entry_port| entry_port != port) {
                return false;
            }
            let suffix = entry_host
                .strip_prefix("*.")
                .or_else(|| entry_host.strip_prefix('.'))
                .or_else(|| entry_host.strip_prefix('*'))
                .unwrap_or(entry_host);
            !suffix.is_empty() && (host == suffix || host.ends_with(&format!(".{suffix}")))
        })
}

async fn await_codex_future<T, F>(
    future: F,
    timeout_ms: Option<u64>,
    signal: Option<&crate::runtime::CancellationToken>,
    timeout_message: Option<&str>,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    let operation = async {
        if let Some(timeout_ms) = timeout_ms.filter(|timeout_ms| *timeout_ms > 0) {
            tokio::time::timeout(Duration::from_millis(timeout_ms), future)
                .await
                .map_err(|_| {
                    anyhow::anyhow!(
                        "{}",
                        timeout_message.unwrap_or("OpenAI Codex request timed out")
                    )
                })?
        } else {
            future.await
        }
    };
    if let Some(signal) = signal {
        tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("OpenAI Codex request was aborted"),
            result = operation => result,
        }
    } else {
        operation.await
    }
}

fn codex_request_headers(
    model_headers: &HeaderMap,
    options: &ProviderRequestOptions,
    api_key: &str,
    account_id: &str,
    session_id: Option<&str>,
    websocket: bool,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    insert_codex_header(&mut headers, "originator", "pi")?;
    insert_codex_header(
        &mut headers,
        "user-agent",
        &codex_user_agent(options.identity.as_ref()),
    )?;
    for (name, value) in model_headers {
        headers.insert(name.clone(), value.clone());
    }
    if let Some(overrides) = options.headers.as_ref() {
        for (name, value) in overrides {
            let name = HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid Codex request header name {name:?}"))?;
            if let Some(value) = value {
                headers.insert(
                    name.clone(),
                    HeaderValue::from_str(value).with_context(|| {
                        format!("invalid value for Codex request header {name}")
                    })?,
                );
            } else {
                headers.remove(name);
            }
        }
    }
    insert_codex_header(&mut headers, "authorization", &format!("Bearer {api_key}"))?;
    insert_codex_header(&mut headers, "chatgpt-account-id", account_id)?;
    if websocket {
        headers.remove("accept");
        headers.remove("content-type");
        // Pi's Headers iterator lowercases names, so its later deletion of
        // `wsHeaders["OpenAI-Beta"]` leaves this header on the wire.
        insert_codex_header(&mut headers, "openai-beta", CODEX_WEBSOCKET_BETA)?;
        if let Some(session_id) = session_id {
            insert_codex_header(&mut headers, "session-id", session_id)?;
            insert_codex_header(&mut headers, "x-client-request-id", session_id)?;
        }
    } else {
        insert_codex_header(&mut headers, "openai-beta", "responses=experimental")?;
        insert_codex_header(&mut headers, "accept", "text/event-stream")?;
        insert_codex_header(&mut headers, "content-type", "application/json")?;
        if let Some(session_id) = session_id {
            insert_codex_header(&mut headers, "session-id", session_id)?;
            insert_codex_header(&mut headers, "x-client-request-id", session_id)?;
        }
    }
    Ok(headers)
}

fn insert_codex_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<()> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("invalid Codex header name {name:?}"))?;
    let value = HeaderValue::from_str(value)
        .with_context(|| format!("invalid value for Codex header {name}"))?;
    headers.insert(name, value);
    Ok(())
}

fn header_map_to_wire(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_owned(), value.to_owned()))
        })
        .collect()
}

pub(super) fn codex_user_agent(identity: Option<&ClientIdentity>) -> String {
    match identity.and_then(|identity| identity.user_agent.as_ref()) {
        Some(UserAgentMode::Custom { custom }) => custom.clone(),
        Some(UserAgentMode::Standard(StandardUserAgent::Short)) => "vanora".to_owned(),
        Some(UserAgentMode::Standard(StandardUserAgent::Detailed)) | None => format!(
            "vanora/{} ({}; rust; {})",
            identity
                .and_then(|identity| identity.version.as_deref())
                .unwrap_or(env!("CARGO_PKG_VERSION")),
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    }
}

fn codex_request_cancelled(options: &ProviderRequestOptions) -> bool {
    options
        .signal
        .as_ref()
        .is_some_and(|signal| signal.is_cancelled())
}

fn codex_http_error_message(status: u16, body: &str) -> String {
    let raw = if body.is_empty() {
        reqwest::StatusCode::from_u16(status)
            .ok()
            .and_then(|status| status.canonical_reason())
            .unwrap_or("Request failed")
            .to_owned()
    } else {
        body.to_owned()
    };
    let Ok(payload) = serde_json::from_str::<Value>(body) else {
        return raw;
    };
    let Some(error) = payload.get("error").filter(|error| error.is_object()) else {
        return raw;
    };
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty())
        .or_else(|| {
            error
                .get("type")
                .and_then(Value::as_str)
                .filter(|kind| !kind.is_empty())
        });
    let is_usage_limit = status == 429
        || code.is_some_and(|code| {
            let code = code.to_ascii_lowercase();
            [
                "usage_limit_reached",
                "usage_not_included",
                "rate_limit_exceeded",
            ]
            .iter()
            .any(|needle| code.contains(needle))
        });
    if is_usage_limit {
        let plan = error
            .get("plan_type")
            .and_then(Value::as_str)
            .filter(|plan| !plan.is_empty())
            .map(|plan| format!(" ({} plan)", plan.to_lowercase()))
            .unwrap_or_default();
        let when = error
            .get("resets_at")
            .and_then(Value::as_f64)
            .filter(|timestamp| *timestamp != 0.0)
            .map(|timestamp| {
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64()
                    * 1000.0;
                let minutes = ((timestamp * 1000.0 - now_ms) / 60_000.0).round().max(0.0) as u64;
                format!(" Try again in ~{minutes} min.")
            })
            .unwrap_or_default();
        let friendly = format!("You have hit your ChatGPT usage limit{plan}.{when}");
        return friendly;
    }
    error
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
        .unwrap_or(raw)
}

fn codex_retryable_status(status: u16, body: &str) -> bool {
    let body = body.to_ascii_lowercase();
    if status == 429 && codex_terminal_rate_limit(&body) {
        return false;
    }
    matches!(status, 429 | 500 | 502 | 503 | 504)
        || body.contains("overloaded")
        || codex_contains_optional_separator(&body, "rate", "limit")
        || codex_contains_optional_separator(&body, "service", "unavailable")
        || codex_contains_optional_separator(&body, "upstream", "connect")
        || codex_contains_optional_separator(&body, "connection", "refused")
}

fn codex_contains_optional_separator(body: &str, prefix: &str, suffix: &str) -> bool {
    body.match_indices(prefix).any(|(index, _)| {
        let remainder = &body[index + prefix.len()..];
        remainder.starts_with(suffix)
            || remainder
                .chars()
                .next()
                .filter(|character| !matches!(character, '\n' | '\r'))
                .is_some_and(|character| remainder[character.len_utf8()..].starts_with(suffix))
    })
}

fn codex_terminal_rate_limit(body: &str) -> bool {
    let body = body.to_ascii_lowercase();
    [
        "gousagelimiterror",
        "freeusagelimiterror",
        "monthly usage limit reached",
        "available balance",
        "insufficient_quota",
        "out of budget",
        "quota exceeded",
        "billing",
    ]
    .iter()
    .any(|needle| body.contains(needle))
}

fn codex_retry_after_delay(metadata: &ProviderResponse) -> Option<Duration> {
    let retry_after_ms = metadata
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("retry-after-ms"))
        .map(|(_, value)| value.as_str());
    if let Some(delay_ms) = retry_after_ms
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|delay_ms| delay_ms.is_finite())
    {
        return Some(codex_duration_from_millis(delay_ms.max(0.0)));
    }
    let retry_after = metadata
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("retry-after"))
        .map(|(_, value)| value.as_str());
    let retry_after = retry_after?;
    if let Some(seconds) = retry_after
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite())
    {
        return Some(codex_duration_from_millis(seconds.max(0.0) * 1000.0));
    }
    codex_retry_after_http_date(retry_after)
}

fn codex_duration_from_millis(milliseconds: f64) -> Duration {
    if milliseconds >= u64::MAX as f64 {
        return Duration::MAX;
    }
    Duration::from_millis(milliseconds.ceil() as u64)
}

fn codex_retry_after_http_date(value: &str) -> Option<Duration> {
    let value = value.trim();
    let (day, month, time, year) = if let Some((_, date_and_time)) = value.split_once(", ") {
        let fields = date_and_time.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.first().is_some_and(|date| date.contains('-')) {
            // Obsolete RFC 850: Sunday, 06-Nov-94 08:49:37 GMT.
            if fields.len() != 3 || !fields[2].eq_ignore_ascii_case("GMT") {
                return None;
            }
            let mut date = fields[0].split('-');
            let day = date.next()?.parse::<i64>().ok()?;
            let month = codex_http_month(date.next()?)?;
            let short_year = date.next()?.parse::<i64>().ok()?;
            if date.next().is_some() || !(0..=99).contains(&short_year) {
                return None;
            }
            let year = if short_year < 50 {
                2_000 + short_year
            } else {
                1_900 + short_year
            };
            (day, month, fields[1], year)
        } else {
            // IMF-fixdate: Sun, 06 Nov 1994 08:49:37 GMT.
            if fields.len() != 5 || !fields[4].eq_ignore_ascii_case("GMT") {
                return None;
            }
            (
                fields[0].parse::<i64>().ok()?,
                codex_http_month(fields[1])?,
                fields[3],
                fields[2].parse::<i64>().ok()?,
            )
        }
    } else {
        // ANSI C asctime: Sun Nov  6 08:49:37 1994.
        let fields = value.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.len() != 5 {
            return None;
        }
        (
            fields[2].parse::<i64>().ok()?,
            codex_http_month(fields[1])?,
            fields[3],
            fields[4].parse::<i64>().ok()?,
        )
    };

    let mut time_parts = time.split(':');
    let hour = time_parts.next()?.parse::<i64>().ok()?;
    let minute = time_parts.next()?.parse::<i64>().ok()?;
    let second = time_parts.next()?.parse::<i64>().ok()?;
    if time_parts.next().is_some()
        || !(1601..=9999).contains(&year)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let year_adjusted = year - i64::from(month <= 2);
    let era = if year_adjusted >= 0 {
        year_adjusted
    } else {
        year_adjusted - 399
    } / 400;
    let year_of_era = year_adjusted - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days_since_epoch = era * 146_097 + day_of_era - 719_468;
    let target_seconds = days_since_epoch * 86_400 + hour * 3_600 + minute * 60 + second;
    let now_seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some(codex_duration_from_millis(
        ((target_seconds as f64 - now_seconds).max(0.0)) * 1000.0,
    ))
}

fn codex_http_month(value: &str) -> Option<i64> {
    Some(match value {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    })
}

async fn codex_retry_sleep(
    attempt: u32,
    requested_delay: Option<Duration>,
    options: &ProviderRequestOptions,
) -> Result<()> {
    let delay =
        requested_delay.unwrap_or_else(|| BASE_RETRY_DELAY.saturating_mul(1u32 << attempt.min(31)));
    if requested_delay.is_some() {
        let maximum = options
            .max_retry_delay_ms
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_MAX_RETRY_DELAY);
        if !maximum.is_zero() && delay > maximum {
            bail!(
                "Server requested {}s retry delay (max: {}s)",
                delay.as_millis().div_ceil(1_000),
                maximum.as_millis().div_ceil(1_000)
            );
        }
    }
    if let Some(signal) = options.signal.as_ref() {
        tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("OpenAI Codex request was aborted"),
            _ = tokio::time::sleep(delay) => Ok(()),
        }
    } else {
        tokio::time::sleep(delay).await;
        Ok(())
    }
}

fn supports_lite(frame: &Value, model_compat: Option<&Value>) -> bool {
    frame["model"]
        .as_str()
        .is_some_and(|model| model_uses_responses_lite(model, model_compat))
        && frame.get("tools").is_none()
        && ["client_metadata", "reasoning"].iter().all(|key| {
            frame
                .get(*key)
                .is_none_or(|value| value.is_object() || value.is_null())
        })
}

// Negotiate Lite on every create, including continuations. HTTP fallback
// must keep the original request without WebSocket metadata.
fn apply_lite_options(frame: &mut Value) {
    frame["client_metadata"][CODEX_LITE_METADATA] = json!("true");
    frame["reasoning"]["context"] = json!("all_turns");
    frame["parallel_tool_calls"] = json!(false);
}

/// Whether the model uses the Lite WebSocket protocol. Explicit catalog
/// metadata decides for renamed and custom models; the known-model list only
/// covers bundled records that carry no such metadata.
fn model_uses_responses_lite(model: &str, compat: Option<&Value>) -> bool {
    match compat.and_then(|compat| compat.get("useResponsesLite")) {
        Some(Value::Bool(value)) => *value,
        _ => codex_model_uses_responses_lite(model),
    }
}

/// Pi's model records omit `use_responses_lite`. Follow the [Codex catalog]
/// for known models and keep the standard protocol for unknown models.
///
/// [Codex catalog]: https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/models-manager/models.json
fn codex_model_uses_responses_lite(model: &str) -> bool {
    matches!(
        model,
        "gpt-6.3-astra"
            | "gpt-6.2-sol"
            | "gpt-6.2-astra"
            | "gpt-6.1-sol"
            | "gpt-6.1-terra"
            | "gpt-6-astra"
            | "gpt-6-sol"
            | "gpt-6-luna"
            | "gpt-5.6-sol"
            | "gpt-5.6-terra"
            | "gpt-5.6-luna"
            | "gpt-daybreak-blue-latest"
            | "gpt-daybreak-red-latest"
            | "codex-auto-review"
    )
}

fn codex_prompt_cache_key(
    options: &ProviderRequestOptions,
    compat: Option<&Value>,
) -> Option<String> {
    options
        .cache_key(compat)
        .map(|session_id| session_id.chars().take(64).collect())
}

fn codex_configuration_update_effort(
    compat: Option<&Value>,
    supports_reasoning: bool,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
    options: &ProviderRequestOptions,
    is_persistent: bool,
    default_level: ThinkingLevel,
) -> Option<String> {
    if !supports_reasoning
        || compat
            .and_then(|compat| compat.get("supportsMidConvoEffort"))
            .and_then(Value::as_bool)
            != Some(true)
    {
        return None;
    }
    if is_persistent {
        return Some("disabled".to_owned());
    }
    match options.reasoning {
        Some(level) => clamp_codex_reasoning(level, true, thinking_level_map, default_level),
        None => match thinking_level_map.and_then(|map| map.get("off")) {
            Some(None) => None,
            Some(Some(effort)) => Some(effort.clone()),
            None => Some("none".to_owned()),
        },
    }
}

fn apply_codex_generation_options(
    request_body: &mut Value,
    supports_reasoning: bool,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
    request_effort_baseline: Option<&str>,
    options: &ProviderRequestOptions,
    is_persistent: bool,
    default_level: ThinkingLevel,
) -> Result<()> {
    if let Some(temperature) = options.temperature {
        if !temperature.is_finite() {
            bail!("OpenAI Codex temperature must be a finite number");
        }
        request_body["temperature"] = json!(temperature);
    }

    if let Some(tool_choice) = &options.tool_choice {
        request_body["tool_choice"] = match tool_choice {
            ToolChoice::Auto => json!("auto"),
            ToolChoice::None => json!("none"),
            ToolChoice::Any | ToolChoice::Required => json!("required"),
            ToolChoice::Function { name } => {
                bail!("OpenAI Codex does not support named function tool choice ({name})")
            }
        };
    }

    // Codex uses its client-side turn budget with the wire effort `disabled`.
    if let Some(effort) = request_effort_baseline.or(is_persistent.then_some("disabled")) {
        request_body["reasoning"] = json!({
            "effort": effort,
            "summary": codex_reasoning_summary(options)?
        });
    } else if let Some(requested) = options.reasoning {
        if let Some(effort) = clamp_codex_reasoning(
            requested,
            supports_reasoning,
            thinking_level_map,
            default_level,
        ) {
            request_body["reasoning"] = json!({
                "effort": effort,
                "summary": codex_reasoning_summary(options)?
            });
        }
    } else if supports_reasoning
        && !matches!(
            thinking_level_map.and_then(|map| map.get("off")),
            Some(None)
        )
    {
        let effort = thinking_level_map
            .and_then(|map| map.get("off"))
            .and_then(Option::as_deref)
            .unwrap_or("none");
        request_body["reasoning"] = json!({ "effort": effort });
    }
    Ok(())
}

fn codex_reasoning_summary(options: &ProviderRequestOptions) -> Result<&str> {
    let summary = options
        .reasoning_summary
        .as_deref()
        .filter(|summary| !summary.is_empty())
        .unwrap_or("auto");
    if !matches!(summary, "auto" | "concise" | "detailed" | "off" | "on") {
        bail!("unsupported OpenAI Codex reasoning summary {summary:?}");
    }
    Ok(summary)
}

fn clamp_codex_reasoning(
    requested: ThinkingLevel,
    supports_reasoning: bool,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
    default_level: ThinkingLevel,
) -> Option<String> {
    if !supports_reasoning {
        return None;
    }
    if requested == ThinkingLevel::Persistent {
        if let Some(Some(mapped)) = thinking_level_map.and_then(|map| map.get("persistent")) {
            return Some(mapped.clone());
        }
        let fallback = if default_level == ThinkingLevel::Persistent {
            ThinkingLevel::Medium
        } else {
            default_level
        };
        return clamp_codex_reasoning(fallback, supports_reasoning, thinking_level_map, fallback);
    }
    let levels = [
        ThinkingLevel::Minimal,
        ThinkingLevel::Low,
        ThinkingLevel::Medium,
        ThinkingLevel::High,
        ThinkingLevel::Xhigh,
        ThinkingLevel::Max,
    ];
    let requested_index = levels.iter().position(|level| *level == requested)?;
    let available = |level: ThinkingLevel| {
        let key = codex_thinking_level_key(level);
        match thinking_level_map.and_then(|map| map.get(key)) {
            Some(None) => false,
            Some(Some(_)) => true,
            None => !matches!(level, ThinkingLevel::Xhigh | ThinkingLevel::Max),
        }
    };
    let level = levels
        .iter()
        .skip(requested_index)
        .copied()
        .find(|level| available(*level))
        .or_else(|| {
            levels[..requested_index]
                .iter()
                .rev()
                .copied()
                .find(|level| available(*level))
        })?;
    let key = codex_thinking_level_key(level);
    Some(
        thinking_level_map
            .and_then(|map| map.get(key))
            .and_then(Option::as_deref)
            .unwrap_or(key)
            .to_owned(),
    )
}

fn codex_thinking_level_key(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
        ThinkingLevel::Persistent => "persistent",
    }
}

pub(super) fn codex_api_error(payload: &Value) -> String {
    if payload["type"] == "response.failed" {
        return payload["response"]["error"]["message"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("Codex response failed")
            .to_owned();
    }
    let message = payload["message"]
        .as_str()
        .or_else(|| payload["error"]["message"].as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| payload["code"].as_str())
        .or_else(|| payload["error"]["code"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| payload.to_string());
    format!("Codex error: {message}")
}

fn next_codex_session_id() -> String {
    let serial = NEXT_CODEX_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(0x0000_ffff_ffff_ffff) as u64;
    let mut hasher = Sha256::new();
    hasher.update(timestamp.to_be_bytes());
    hasher.update(std::process::id().to_be_bytes());
    hasher.update(serial.to_be_bytes());
    let entropy = hasher.finalize();

    // Codex models require UUIDv7 request IDs for sessionless WebSockets.
    // Use the current Unix millisecond timestamp and process-local unique input
    // for the remaining UUIDv7 random bits without adding another dependency.
    let mut bytes = [0; 16];
    bytes[..6].copy_from_slice(&timestamp.to_be_bytes()[2..]);
    bytes[6] = 0x70 | (entropy[0] & 0x0f);
    bytes[7] = entropy[1];
    bytes[8] = 0x80 | (entropy[2] & 0x3f);
    bytes[9..].copy_from_slice(&entropy[3..10]);

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

fn codex_endpoint(base_url: Option<&str>) -> Result<Url> {
    let raw = base_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_CODEX_BASE_URL);
    let mut url = Url::parse(raw).with_context(|| format!("invalid Codex base URL: {raw}"))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        bail!("Codex base URL must use http or https");
    }

    let normalized_path = url.path().trim_end_matches('/');
    let has_responses_suffix = normalized_path.ends_with("/codex/responses");
    let has_codex_suffix = normalized_path.ends_with("/codex");
    if !normalized_path.is_empty() && normalized_path != url.path() {
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Codex base URL cannot be a base"))?
            .pop_if_empty();
    }
    if !has_responses_suffix {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Codex base URL cannot be a base"))?;
        segments.pop_if_empty();
        if !has_codex_suffix {
            segments.push("codex");
        }
        segments.push("responses");
    }
    Ok(url)
}

pub(super) fn extract_account_id(token: &str) -> Result<String> {
    let result = (|| {
        let parts = token.split('.').collect::<Vec<_>>();
        if parts.len() != 3 {
            bail!("invalid JWT");
        }
        let payload = decode_base64_url(parts[1])?;
        let payload: Value = serde_json::from_slice(&payload)?;
        payload
            .get(JWT_AUTH_CLAIM)
            .and_then(|claim| claim.get("chatgpt_account_id"))
            .and_then(Value::as_str)
            .filter(|account_id| !account_id.is_empty())
            .map(str::to_owned)
            .context("missing account ID")
    })();
    result.map_err(|_| anyhow::anyhow!("Failed to extract accountId from token"))
}

/// Decode the URL-safe, optionally padded Base64 JWT segment without adding a
/// dependency just for this small claim extraction step.
fn decode_base64_url(input: &str) -> Result<Vec<u8>> {
    let mut decoded = Vec::with_capacity(input.len() * 3 / 4);
    let mut accumulator = 0u32;
    let mut bit_count = 0u32;
    let mut saw_padding = false;

    for byte in input.bytes() {
        if byte == b'=' {
            saw_padding = true;
            continue;
        }
        if saw_padding {
            bail!("invalid Base64 padding");
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => bail!("invalid Base64 URL character"),
        } as u32;
        accumulator = (accumulator << 6) | value;
        bit_count += 6;
        if bit_count >= 8 {
            bit_count -= 8;
            decoded.push(((accumulator >> bit_count) & 0xff) as u8);
            accumulator &= (1 << bit_count) - 1;
        }
    }
    if bit_count >= 6 || accumulator != 0 {
        bail!("invalid Base64 URL trailing bits");
    }
    Ok(decoded)
}

fn codex_input(
    messages: &[Message],
    grammar_tool_input_properties: &BTreeMap<String, String>,
    model: &str,
    supports_images: bool,
    persistent: bool,
    configuration_update_effort: Option<&str>,
) -> Result<Vec<Value>> {
    let replay_messages = prepare_responses_messages(messages);
    let grammar_call_ids = codex_grammar_call_ids(
        replay_messages.iter().map(|message| message.as_ref()),
        grammar_tool_input_properties,
    );
    let mut input = Vec::new();
    let mut message_index = 0;
    for message in &replay_messages {
        let message = message.as_ref();
        if let Some(checkpoint) = crate::runtime::model::server_compaction_checkpoint(message) {
            if checkpoint.provider == "openai-codex"
                && checkpoint.api == "openai-codex-responses"
                && checkpoint.model == model
            {
                input.push(checkpoint.compaction_item);
            }
            continue;
        }
        let message_items = codex_input_message(
            message_index,
            message,
            grammar_tool_input_properties,
            &grammar_call_ids,
            model,
            supports_images,
        )?;
        if !message_items.is_empty() {
            if let Message::Assistant {
                replay: Some(replay),
                ..
            } = message
                && replay.provider == "openai-codex"
                && replay.api == "openai-codex-responses"
                && replay.model == model
            {
                if configuration_update_effort.is_some()
                    && let Some(previous_effort) = replay.provider_thinking_level.as_deref()
                {
                    input.push(json!({
                        "type": "configuration_update",
                        "reasoning": {"effort": previous_effort}
                    }));
                }
                if persistent
                    && let Some(deadline) = replay.reasoning_deadline_ms
                    && let Some(reminder) =
                        crate::runtime::agent::persistent::time_reminder(replay.timestamp, deadline)
                {
                    input.push(json!({"role":"developer", "content":reminder}));
                }
            }
            input.extend(message_items);
            message_index += 1;
        }
    }
    Ok(input)
}

/// The `strict` value of a function tool that is not strict: one that does not ask for strict
/// sampling, or prefers it but has a schema with no strict form.
///
/// The Codex backend reads a missing `strict` as `true` and compiles the schema under the strict
/// limits, which reject keywords such as `not` that the built-in tool schemas use. `false` states
/// that the tool is not strict, as Codex itself and the other Responses providers here send it.
fn codex_default_strict_marker() -> Value {
    Value::Bool(false)
}

fn codex_grammar_call_ids<'a>(
    messages: impl IntoIterator<Item = &'a Message>,
    grammar_tool_input_properties: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    messages
        .into_iter()
        .filter_map(|message| match message {
            Message::Assistant { tool_calls, .. } => Some(tool_calls),
            _ => None,
        })
        .flatten()
        .filter(|call| grammar_tool_input_properties.contains_key(&call.name))
        .map(|call| split_tool_call_id(&call.id).0.to_owned())
        .collect()
}

fn codex_input_message(
    message_index: usize,
    message: &Message,
    grammar_tool_input_properties: &BTreeMap<String, String>,
    grammar_call_ids: &BTreeSet<String>,
    model: &str,
    supports_images: bool,
) -> Result<Vec<Value>> {
    let mut input = Vec::new();
    match message {
        Message::Developer { text, .. } => input.push(json!({
            "role": "developer",
            "content": [{"type": "input_text", "text": text}]
        })),
        Message::User(content)
        | Message::UserAt { text: content, .. }
        | Message::Notification { text: content, .. } => input.push(json!({
            "role": "user",
            "content": [{"type": "input_text", "text": message.text_for_provider(content)}]
        })),
        Message::UserWithImages { text, images, .. } => {
            let mut content = Vec::with_capacity(images.len() + usize::from(!text.is_empty()));
            if !text.is_empty() {
                content.push(json!({"type": "input_text", "text": text}));
            }
            if supports_images {
                content.extend(images.iter().map(|image| {
                    json!({
                        "type": "input_image",
                        "detail": "auto",
                        "image_url": image.data_url()
                    })
                }));
            } else if !images.is_empty() && text != NON_VISION_USER_IMAGE_PLACEHOLDER {
                content.push(json!({
                    "type": "input_text",
                    "text": NON_VISION_USER_IMAGE_PLACEHOLDER
                }));
            }
            if !content.is_empty() {
                input.push(json!({"role": "user", "content": content}));
            }
        }
        Message::Assistant {
            text,
            tool_calls,
            replay,
            ..
        } => input.extend(super::openai::response_assistant_input_items(
            super::openai::ResponseAssistantInputItemsParams {
                message_index,
                text,
                tool_calls,
                replay: replay.as_deref(),
                provider: "openai-codex",
                api: "openai-codex-responses",
                model,
                grammar_tool_input_properties,
            },
        )?),
        Message::ToolResult {
            id,
            content,
            replay,
            ..
        } => {
            let (call_id, _) = split_tool_call_id(id);
            let item_type = if grammar_call_ids.contains(call_id) {
                "custom_tool_call_output"
            } else {
                "function_call_output"
            };
            input.push(json!({
                "type": item_type,
                "call_id": normalize_call_id(call_id),
                "output": super::openai::response_tool_result_output(
                    content,
                    replay.as_deref(),
                    supports_images,
                )
            }));
        }
        Message::Archived(_) => {}
    }
    Ok(input)
}

fn split_tool_call_id(id: &str) -> (&str, Option<&str>) {
    match id.split_once('|') {
        Some((call_id, item_id)) => (call_id, (!item_id.is_empty()).then_some(item_id)),
        None => (id, None),
    }
}

fn normalize_call_id(id: &str) -> String {
    id.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .take(64)
        .collect::<String>()
        .trim_end_matches('_')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        future::Future,
        pin::Pin,
        sync::{Arc, Mutex},
    };

    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio_tungstenite::{connect_async, tungstenite::Message as WebSocketMessage};

    use super::*;
    use crate::runtime::{
        AssistantStreamEvent, ModelSpeed, ProviderHttpRequest, ProviderHttpResponse,
        ProviderResponse, ProviderResponseBody, ProviderTransport,
        model::ToolCall,
        model_catalog::{ModelCapabilities, ModelCost},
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

    fn request_json(request: &ProviderHttpRequest) -> Value {
        let raw_body = request.body.as_deref().expect("request body");
        let body_bytes = if request.headers.get("content-encoding").map(String::as_str)
            == Some("zstd")
        {
            zstd::bulk::decompress(raw_body, 10 * 1024 * 1024).expect("decompress Codex request")
        } else {
            raw_body.to_vec()
        };
        serde_json::from_slice(&body_bytes).unwrap()
    }

    fn account_token() -> String {
        let payload = json!({
            JWT_AUTH_CLAIM: {"chatgpt_account_id": "account-1"}
        });
        format!(
            "e30.{}.signature",
            URL_SAFE_NO_PAD.encode(payload.to_string())
        )
    }

    fn model_record() -> crate::runtime::model_catalog::ModelRecord {
        crate::runtime::model_catalog::ModelRecord {
            provider: "openai-codex".to_owned(),
            id: "gpt-5-codex".to_owned(),
            name: "Codex".to_owned(),
            api: "openai-codex-responses".to_owned(),
            base_url: Some("https://chatgpt.com/backend-api".to_owned()),
            context_window: 128_000,
            max_output_tokens: 16_384,
            capabilities: ModelCapabilities {
                input_modalities: vec!["text".to_owned()],
                output_modalities: vec!["text".to_owned()],
                reasoning: true,
                tools: Some(true),
                structured_output: Some(true),
            },
            cost: ModelCost::default(),
            thinking_level_map: None,
            prompt_cache: None,
            input_limits: None,
            headers: BTreeMap::new(),
            compat: Some(json!({
                "supportsMidConvoSystemMessages": true,
                "supportsAdditionalTools": true,
                "supportsStrictMode": true
            })),
            extra: BTreeMap::new(),
        }
    }

    fn tool(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.to_owned(),
            description: name.to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            }),
            constrained_sampling: None,
            execution_mode: None,
        }
    }

    #[test]
    fn codex_drops_unexecuted_calls_from_failed_responses_before_replay() {
        let model = "gpt-5-codex";
        let assistant = |reason: &str, calls: &[(&str, &str)]| {
            let completion = Completion {
                stop_reason: Some(reason.to_owned()),
                tool_calls: calls
                    .iter()
                    .map(|(id, run_id)| ToolCall {
                        id: (*id).to_owned(),
                        name: "workflow".to_owned(),
                        input: json!({"action": "result", "run_id": run_id}),
                        arguments_error: None,
                    })
                    .collect(),
                ..Completion::default()
            };
            let replay = completion.to_pi_assistant_message(
                "openai-codex",
                "openai-codex-responses",
                model,
                None,
                "",
                0,
                None,
            );
            Message::Assistant {
                text: String::new(),
                tool_calls: completion.tool_calls,
                stop_reason: completion.stop_reason,
                usage: None,
                response_id: None,
                replay: Some(Box::new(replay)),
            }
        };

        for reason in ["error", "aborted"] {
            let messages = [
                assistant("toolUse", &[("call_ok|fc_ok", "cell-1")]),
                Message::ToolResult {
                    id: "call_ok|fc_ok".to_owned(),
                    content: "workflow completed".to_owned(),
                    is_error: false,
                    replay: None,
                },
                assistant(
                    reason,
                    &[
                        ("call_unfinished_a|fc_unfinished_a", "cell-2"),
                        ("call_unfinished_b|fc_unfinished_b", "cell-3"),
                    ],
                ),
                Message::User("Continue".to_owned()),
            ];

            let input =
                codex_input(&messages, &BTreeMap::new(), model, false, false, None).unwrap();
            let tool_items = input
                .iter()
                .filter_map(|item| Some((item["type"].as_str()?, item["call_id"].as_str()?)))
                .collect::<Vec<_>>();
            assert_eq!(
                tool_items,
                [
                    ("function_call", "call_ok"),
                    ("function_call_output", "call_ok")
                ],
                "{reason}: {input:?}"
            );
            assert_eq!(input[1]["output"], "workflow completed");
            assert_eq!(input[2]["content"][0]["text"], "Continue");
        }
    }

    // A local gateway URL cannot exercise the official endpoint's request format.
    // Supply a connected loopback socket and inspect the actual response.create frame.
    #[tokio::test]
    async fn codex_websocket_requests_lite_only_for_supported_official_models() -> Result<()> {
        // Catalog metadata decides for renamed and custom ids: the known-model
        // list only covers bundled records that carry no metadata.
        let mut custom = model_record();
        custom.id = "custom-renamed-model".to_owned();
        custom.compat = Some(json!({"useResponsesLite": true}));
        let mut revoked = model_record();
        revoked.id = "gpt-6.2-sol".to_owned();
        revoked.compat = Some(json!({"useResponsesLite": false}));
        for (base_url, model, model_record, lite) in [
            (DEFAULT_CODEX_BASE_URL, "gpt-6.2-sol", None, true),
            (DEFAULT_CODEX_BASE_URL, "gpt-5.5", None, false),
            (
                "https://example.test/backend-api",
                "gpt-6.2-sol",
                None,
                false,
            ),
            (
                DEFAULT_CODEX_BASE_URL,
                "custom-renamed-model",
                Some(custom),
                true,
            ),
            (DEFAULT_CODEX_BASE_URL, "gpt-6.2-sol", Some(revoked), false),
        ] {
            let model_record = model_record
                .or_else(|| crate::runtime::model_catalog::find_model("openai-codex", model));
            let provider = OpenAiCodexResponsesProvider {
                websockets: WebSocketPool::default(),
                client: Client::new(),
                model: model.into(),
                base_url: Some(base_url.into()),
                api_key: account_token(),
                model_headers: HeaderMap::new(),
                supports_reasoning: true,
                thinking_level_map: None,
                model_record,
            };
            let options = ProviderRequestOptions {
                session_id: Some("codex-lite".into()),
                reasoning: Some(ThinkingLevel::Medium),
                ..Default::default()
            };
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
            let address = listener.local_addr()?;
            let ((socket, _), mut server) =
                tokio::try_join!(connect_async(format!("ws://{address}")), async {
                    tokio_tungstenite::accept_async(listener.accept().await?.0).await
                })?;
            let endpoint = codex_endpoint(provider.base_url.as_deref())?;
            let headers = codex_request_headers(
                &provider.model_headers,
                &options,
                &provider.api_key,
                "account-1",
                options.session_id.as_deref(),
                true,
            )?;
            provider
                .websockets
                .reserve(endpoint.as_str(), &headers, options.session_id.as_deref())
                .context("missing socket reservation")?
                .keep(socket, SystemTime::now(), None);
            let capture = async {
                let frame = server.next().await.context("missing response.create")??;
                let request: Value = serde_json::from_str(frame.to_text()?)?;
                let done = json!({
                    "type": "response.completed", "response": {"id":"done","status":"completed"}
                });
                server
                    .send(WebSocketMessage::text(done.to_string()))
                    .await?;
                Ok::<_, anyhow::Error>(request)
            };
            let generate = async {
                provider
                    .complete_with_stream_events(
                        &[Message::User("go".to_owned())],
                        "system",
                        &[],
                        &options,
                        &ResponseInterrupt::default(),
                        &mut |_| Ok(()),
                        &mut |_| Ok(()),
                    )
                    .await
            };
            let (_, request) = tokio::try_join!(generate, capture)?;
            let metadata = &request["client_metadata"];
            assert_eq!(
                metadata["ws_request_header_x_openai_internal_codex_responses_lite"].as_str(),
                lite.then_some("true")
            );
            assert_eq!(
                request["reasoning"]["context"].as_str(),
                lite.then_some("all_turns")
            );
            assert_eq!(request["reasoning"]["effort"], "medium");
            assert_eq!(request["parallel_tool_calls"], !lite);
        }
        Ok(())
    }

    // Steering keeps its budget fixed. Normal turns can shrink it or omit it
    // entirely as the context fills, without invalidating the server prefix.
    #[tokio::test]
    async fn codex_continues_across_output_budget_changes_only() -> Result<()> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let provider = OpenAiCodexResponsesProvider {
            websockets: WebSocketPool::default(),
            client: Client::new(),
            model: "gpt-fixture".into(),
            base_url: Some(format!("http://{}", listener.local_addr()?)),
            api_key: account_token(),
            model_headers: HeaderMap::new(),
            supports_reasoning: false,
            thinking_level_map: None,
            model_record: None,
        };
        let generate = async {
            let mut history = Vec::new();
            for (budget, system) in [(Some(512), "a"), (Some(256), "a"), (None, "a"), (None, "b")] {
                history.push(Message::User("next".into()));
                let options = ProviderRequestOptions {
                    session_id: Some("changing-output-budget".into()),
                    max_tokens: budget,
                    ..Default::default()
                };
                provider
                    .complete_with_stream_events(
                        &history,
                        system,
                        &[],
                        &options,
                        &ResponseInterrupt::default(),
                        &mut |_| Ok(()),
                        &mut |_| Ok(()),
                    )
                    .await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let server = async {
            let mut ws = tokio_tungstenite::accept_async(listener.accept().await?.0).await?;
            for (index, previous) in [None, Some("r0"), Some("r1"), None].into_iter().enumerate() {
                let frame = ws.next().await.context("missing Codex request")??;
                let body: Value = serde_json::from_str(frame.to_text()?)?;
                assert_eq!(body["previous_response_id"].as_str(), previous);
                if previous.is_some() {
                    assert_eq!(body["input"].as_array().unwrap().len(), 1);
                    assert_eq!(
                        body["max_output_tokens"].as_u64(),
                        (index == 1).then_some(256)
                    );
                }
                let done = json!({"type":"response.completed","response":{"id":format!("r{index}"),"status":"completed"}});
                ws.send(WebSocketMessage::text(done.to_string())).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(generate, server)?;
        Ok(())
    }

    // Only Codex uses a client clock. The hosted Responses fixture cannot show
    // whether a real function result and the original budget reach its next request.
    #[tokio::test]
    async fn codex_persistent_runs_the_client_clock_with_one_turn_budget() -> Result<()> {
        use crate::runtime::{
            AgentSession, ProviderApi, ThinkingSelection,
            classifier::test_support::{MockResponse, MockTransport},
            session_tree::branch_navigation_tests::run_config,
        };
        let directory = tempfile::tempdir()?;
        let mut config = run_config(directory.path());
        config.provider = "openai-codex".parse()?;
        config.api = Some(ProviderApi::OpenAiCodexResponses);
        config.model = "gpt-6.3-astra".into();
        config.api_key = account_token();
        config.base_url = Some("http://127.0.0.1:9".into());
        let response = |item: Value| {
            let event = json!({"type":"response.output_item.done","output_index":0,"item":item});
            let done = json!({"type":"response.completed","response":{"status":"completed","output":[item]}});
            MockResponse::new(200, format!("data: {event}\n\ndata: {done}\n\n"))
        };
        let transport = MockTransport::with_responses(vec![
            response(
                json!({"type":"function_call","name":"curr_time","call_id":"clock1","arguments":"{}"}),
            ),
            response(
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]}),
            ),
            response(
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Normal"}]}),
            ),
        ]);
        config.request_options.http_transport = Some(transport.clone());
        config.request_options.transport = Some(crate::runtime::PreferredTransport::Sse);
        let mut session = AgentSession::new(config.clone())?;
        let mut record = session.provider.model_record().unwrap().clone();
        record.extra.insert(
            "codexPersistentBudget".into(),
            json!({"budget_seconds":86400,"refresh_interval_seconds":43200}),
        );
        session.provider = super::super::ProviderClient::new_with_model_record(
            config.provider,
            config.api,
            (&config.model, Some(record)),
            config.api_key,
            config.base_url,
            None,
            None,
        )?;
        session.set_thinking_selection(ThinkingSelection::Level(ThinkingLevel::Persistent))?;
        session
            .prompt("Check the clock".into(), &mut |_| Ok(()))
            .await?;
        let first = request_json(&transport.request(0));
        let next = request_json(&transport.request(1));
        assert_eq!(first["reasoning"]["effort"], "disabled");
        assert!(
            first["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|item| item["tools"].as_array())
                .flatten()
                .any(|tool| tool["name"] == "curr_time")
        );
        let input = next["input"].as_array().unwrap();
        let result = input
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .unwrap();
        assert_eq!(result["call_id"], "clock1");
        assert!(result["output"].to_string().contains("current_time"));
        let cutoffs = input
            .iter()
            .filter_map(|item| {
                item["content"]
                    .as_str()?
                    .split_once("Task deadline: ")
                    .map(|(_, deadline)| deadline)
            })
            .collect::<Vec<_>>();
        assert_eq!(cutoffs.len(), 2);
        assert_eq!(cutoffs[0], cutoffs[1]);
        session.set_thinking_selection(ThinkingSelection::Level(ThinkingLevel::High))?;
        session.prompt("Follow up".into(), &mut |_| Ok(())).await?;
        let normal = request_json(&transport.request(2));
        let history = normal["input"].as_array().unwrap();
        assert!(!history.iter().any(|item| {
            item["role"] == "developer"
                && item["content"]
                    .as_str()
                    .is_some_and(|text| text.contains(cutoffs[0]))
        }));
        assert!(
            !history
                .iter()
                .filter_map(|item| item["tools"].as_array())
                .flatten()
                .any(|tool| tool["name"] == "curr_time")
        );
        Ok(())
    }

    #[tokio::test]
    async fn codex_reconnects_after_a_websocket_reset_mid_response() -> Result<()> {
        use crate::runtime::{
            AgentEvent, AgentSession, ProviderApi, SessionDefaults,
            session_tree::branch_navigation_tests::run_config,
        };

        let directory = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let mut config = run_config(directory.path());
        config.provider = "openai-codex".parse()?;
        config.api = Some(ProviderApi::OpenAiCodexResponses);
        config.model = "gpt-5-codex".into();
        config.api_key = account_token();
        config.api_key_override = Some(config.api_key.clone());
        config.base_url = Some(format!("http://{}", listener.local_addr()?));
        config.request_options.max_retries = Some(0);
        let mut session = AgentSession::new(config.with_session_defaults(SessionDefaults {
            retry_base_delay_ms: 0,
            retry_max_retries: 1,
            ..Default::default()
        }))?;

        let server = async {
            for event in [
                json!({"type":"response.created","response":{"id":"interrupted"}}),
                json!({"type":"response.completed","response":{"id":"finished","status":"completed"}}),
            ] {
                let (socket, _) = listener.accept().await?;
                let mut ws = tokio_tungstenite::accept_async(socket).await?;
                let frame = ws.next().await.context("missing Codex request")??;
                let request: Value = serde_json::from_str(frame.to_text()?)?;
                assert_eq!(request["type"], "response.create");
                assert!(request["previous_response_id"].is_null());
                ws.send(WebSocketMessage::text(event.to_string())).await?;
                // Drop the first socket without a close frame after the response starts.
            }
            Ok::<_, anyhow::Error>(())
        };
        let mut recovered = false;
        let mut sink = |event| {
            recovered |= matches!(event, AgentEvent::AutoRetryEnd { success: true, .. });
            Ok(())
        };
        {
            let prompt = session.prompt("hello".into(), &mut sink);
            tokio::pin!(prompt);
            tokio::select! {
                result = &mut prompt => result?,
                result = server => {
                    result?;
                    prompt.await?;
                }
            }
        }
        assert!(recovered);
        Ok(())
    }

    #[tokio::test]
    async fn codex_native_tool_changes_and_session_id_reach_the_request() {
        let transport = Arc::new(CaptureTransport::default());
        let make_provider = || OpenAiCodexResponsesProvider {
            websockets: WebSocketPool::default(),
            client: Client::new(),
            model: "gpt-5-codex".to_owned(),
            base_url: Some("https://chatgpt.com/backend-api".to_owned()),
            api_key: account_token(),
            model_headers: HeaderMap::new(),
            supports_reasoning: true,
            thinking_level_map: None,
            model_record: Some(model_record()),
        };
        let provider = make_provider();
        let base = tool("base");
        let added = tool("added");
        let options = ProviderRequestOptions {
            http_transport: Some(transport.clone()),
            transport: Some(super::super::PreferredTransport::Sse),
            session_id: Some("codex-session".to_owned()),
            model_speed: Some(ModelSpeed::Fast),
            cache_retention: Some(crate::runtime::CacheRetention::Short),
            mid_convo: Some(vec![crate::runtime::provider::MidConvoUpdate {
                tools_added: vec![crate::runtime::provider::pi_tool_definition(&added)],
                ..Default::default()
            }]),
            ..Default::default()
        };
        let mut on_text = |_: &str| Ok(());
        let mut on_event = |_: AssistantStreamEvent| Ok(());
        let _ = provider
            .complete_with_stream_events(
                &[Message::User("go".to_owned())],
                "base system",
                &[base, added],
                &options,
                &ResponseInterrupt::default(),
                &mut on_text,
                &mut on_event,
            )
            .await;

        {
            let requests = transport.requests.lock().unwrap();
            let request = requests.first().expect("captured Codex request");
            assert_eq!(request.headers["session-id"], "codex-session");
            assert_eq!(request.headers["x-client-request-id"], "codex-session");
            let raw_body = request.body.as_deref().expect("request body");
            let body_bytes =
                if request.headers.get("content-encoding").map(String::as_str) == Some("zstd") {
                    zstd::bulk::decompress(raw_body, 10 * 1024 * 1024)
                        .expect("decompress Codex request")
                } else {
                    raw_body.to_vec()
                };
            let body: Value = serde_json::from_slice(&body_bytes).unwrap();
            assert_eq!(body["prompt_cache_key"], "codex-session");
            assert_eq!(body["service_tier"], "priority");
            assert!(body.get("tools").is_none());
            assert!(body.get("instructions").is_none());
            let input = body["input"].as_array().expect("input");
            // Pi declares in-place initial tools before the leading system prompt.
            assert_eq!(input[0]["type"], "additional_tools");
            assert_eq!(input[1]["role"], "developer");
            assert_eq!(input[1]["content"], "base system");
            let initial = input
                .iter()
                .find(|item| item["type"] == "additional_tools")
                .expect("initial additional_tools item");
            let names = initial["tools"]
                .as_array()
                .expect("initial tools")
                .iter()
                .filter_map(|tool| tool["name"].as_str())
                .collect::<Vec<_>>();
            assert_eq!(names, ["base"]);
            assert!(input.iter().any(|item| {
                item["type"] == "additional_tools"
                    && item["tools"]
                        .as_array()
                        .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "added"))
            }));
        }

        for (model_speed, service_tier, expected) in [
            (Some(ModelSpeed::Standard), Some("flex"), "default"),
            (None, Some("flex"), "flex"),
        ] {
            let transport = Arc::new(CaptureTransport::default());
            let mut provider = make_provider();
            provider
                .model_record
                .as_mut()
                .unwrap()
                .compat
                .as_mut()
                .unwrap()["promptCacheKeyMode"] = json!("disabled");
            let options = ProviderRequestOptions {
                session_id: Some("codex-session".into()),
                http_transport: Some(transport.clone()),
                transport: Some(super::super::PreferredTransport::Sse),
                service_tier: service_tier.map(str::to_owned),
                model_speed,
                ..Default::default()
            };
            let mut on_text = |_: &str| Ok(());
            let mut on_event = |_: AssistantStreamEvent| Ok(());
            let _ = provider
                .complete_with_stream_events(
                    &[Message::User("go".to_owned())],
                    "base system",
                    &[],
                    &options,
                    &ResponseInterrupt::default(),
                    &mut on_text,
                    &mut on_event,
                )
                .await;
            {
                let requests = transport.requests.lock().unwrap();
                let request = requests.first().expect("captured Codex request");
                let body = request_json(request);
                assert_eq!(body["service_tier"], expected);
                assert!(body.get("prompt_cache_key").is_none());
                assert_eq!(request.headers["session-id"], "codex-session");
            }
        }
    }

    #[tokio::test]
    async fn codex_tools_without_strict_sampling_are_declared_not_strict() {
        let mut exclusive = tool("exclusive");
        exclusive.input_schema = json!({
            "type": "object",
            "properties": {"oldText": {"type": "string"}, "newText": {"type": "string"}},
            "anyOf": [
                {"required": ["oldText"], "not": {"required": ["newText"]}},
                {"required": ["newText"], "not": {"required": ["oldText"]}}
            ]
        });
        let added = tool("added");
        for compat in [
            // Initial tools ride an `additional_tools` input item, later ones another.
            json!({"supportsAdditionalTools": true}),
            // Without tool additions every tool is a request tool.
            json!({}),
        ] {
            let transport = Arc::new(CaptureTransport::default());
            let mut record = model_record();
            record.compat = Some(compat.clone());
            let provider = OpenAiCodexResponsesProvider {
                websockets: WebSocketPool::default(),
                client: Client::new(),
                model: "gpt-5-codex".to_owned(),
                base_url: Some("https://chatgpt.com/backend-api".to_owned()),
                api_key: account_token(),
                model_headers: HeaderMap::new(),
                supports_reasoning: true,
                thinking_level_map: None,
                model_record: Some(record),
            };
            let options = ProviderRequestOptions {
                http_transport: Some(transport.clone()),
                transport: Some(super::super::PreferredTransport::Sse),
                mid_convo: Some(vec![crate::runtime::provider::MidConvoUpdate {
                    tools_added: vec![crate::runtime::provider::pi_tool_definition(&added)],
                    ..Default::default()
                }]),
                ..Default::default()
            };
            let mut on_text = |_: &str| Ok(());
            let mut on_event = |_: AssistantStreamEvent| Ok(());
            let _ = provider
                .complete_with_stream_events(
                    &[Message::User("go".to_owned())],
                    "system",
                    &[exclusive.clone(), added.clone()],
                    &options,
                    &ResponseInterrupt::default(),
                    &mut on_text,
                    &mut on_event,
                )
                .await;

            let requests = transport.requests.lock().unwrap();
            let request = requests.first().expect("captured Codex request");
            let raw_body = request.body.as_deref().expect("request body");
            let body_bytes =
                if request.headers.get("content-encoding").map(String::as_str) == Some("zstd") {
                    zstd::bulk::decompress(raw_body, 10 * 1024 * 1024)
                        .expect("decompress Codex request")
                } else {
                    raw_body.to_vec()
                };
            let body: Value = serde_json::from_slice(&body_bytes).unwrap();
            let declared = body["tools"]
                .as_array()
                .into_iter()
                .chain(
                    body["input"]
                        .as_array()
                        .expect("input")
                        .iter()
                        .filter_map(|item| item["tools"].as_array()),
                )
                .flatten()
                .filter(|tool| tool["type"] == "function")
                .collect::<Vec<_>>();
            let names = declared
                .iter()
                .filter_map(|tool| tool["name"].as_str())
                .collect::<Vec<_>>();
            assert!(
                names.contains(&"exclusive") && names.contains(&"added"),
                "{compat}: {names:?}"
            );
            for tool in declared {
                assert_eq!(tool["strict"], false, "{compat}: {tool}");
            }
        }

        let builtins = crate::runtime::tools::definitions();
        let definitions = super::super::openai::responses_tool_definitions(
            &builtins,
            true,
            true,
            Some(codex_default_strict_marker()),
        )
        .expect("built-in tools");
        let edit = definitions
            .iter()
            .find(|definition| definition["name"] == "edit")
            .expect("the edit tool is built in");
        assert!(
            edit["parameters"].to_string().contains("\"not\""),
            "the edit schema still needs its fallback: {edit}"
        );
        assert_eq!(edit["strict"], false, "{edit}");
        for definition in definitions
            .iter()
            .filter(|definition| definition["type"] == "function")
        {
            match definition.get("strict") {
                Some(Value::Bool(true)) => assert!(
                    !definition["parameters"].to_string().contains("\"not\""),
                    "a strict tool has a schema the strict limits reject: {definition}"
                ),
                Some(Value::Bool(false)) => {}
                other => panic!("{} declares strict {other:?}", definition["name"]),
            }
        }
    }

    #[tokio::test]
    async fn codex_first_thinking_level_and_output_limit_are_request_fields() {
        let transport = Arc::new(CaptureTransport::default());
        let mut record = model_record();
        record.compat = Some(json!({
            "supportsAdditionalTools": true,
            "supportsStrictMode": true,
            "supportsMidConvoEffort": true
        }));
        let mut thinking_level_map = BTreeMap::new();
        thinking_level_map.insert("high".to_owned(), Some("high".to_owned()));
        let provider = OpenAiCodexResponsesProvider {
            websockets: WebSocketPool::default(),
            client: Client::new(),
            model: "gpt-5-codex".to_owned(),
            base_url: Some("https://chatgpt.com/backend-api".to_owned()),
            api_key: account_token(),
            model_headers: HeaderMap::new(),
            supports_reasoning: true,
            thinking_level_map: Some(thinking_level_map),
            model_record: Some(record),
        };
        let options = ProviderRequestOptions {
            http_transport: Some(transport.clone()),
            transport: Some(super::super::PreferredTransport::Sse),
            reasoning: Some(ThinkingLevel::High),
            max_tokens: Some(8),
            ..Default::default()
        };
        let mut on_text = |_: &str| Ok(());
        let mut on_event = |_: AssistantStreamEvent| Ok(());
        let _ = provider
            .complete_with_stream_events(
                &[Message::User("go".to_owned())],
                "base system",
                &[],
                &options,
                &ResponseInterrupt::default(),
                &mut on_text,
                &mut on_event,
            )
            .await;

        let requests = transport.requests.lock().unwrap();
        let request = requests.first().expect("captured Codex request");
        let raw_body = request.body.as_deref().expect("request body");
        let body_bytes = if request.headers.get("content-encoding").map(String::as_str)
            == Some("zstd")
        {
            zstd::bulk::decompress(raw_body, 10 * 1024 * 1024).expect("decompress Codex request")
        } else {
            raw_body.to_vec()
        };
        let body: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["max_output_tokens"], 16);
        assert!(body.get("instructions").is_none());
        let input = body["input"].as_array().expect("input");
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[0]["content"], "base system");
        assert!(
            input
                .iter()
                .all(|item| item["type"] != "configuration_update")
        );
    }

    struct SseTransport {
        body: String,
    }

    impl ProviderTransport for SseTransport {
        fn send<'a>(
            &'a self,
            _request: ProviderHttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>> {
            let payload = self.body.clone().into_bytes();
            Box::pin(async move {
                let (sender, body) = ProviderResponseBody::channel(1);
                let _ = sender.send(Ok(payload)).await;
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

    #[tokio::test]
    async fn codex_records_withheld_reasoning_and_reports_the_configured_effort() {
        let body = format!(
            "data: {}\n\n",
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "status": "completed",
                    "model": "gpt-5-codex",
                    "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
                    "input_transformations": [
                        {
                            "type": "reasoning",
                            "id": "rs_1",
                            "action": "removed",
                            "reason": "prefix_mismatch"
                        },
                        {
                            "type": "reasoning",
                            "id": "rs_2",
                            "action": "removed",
                            "reason": "turn_boundary"
                        }
                    ]
                }
            })
        );
        let transport: Arc<dyn ProviderTransport> = Arc::new(SseTransport { body });
        let mut record = model_record();
        record.compat = Some(json!({
            "supportsMidConvoSystemMessages": true,
            "supportsAdditionalTools": true,
            "supportsStrictMode": true,
            "supportsMidConvoEffort": true
        }));
        let mut thinking_level_map = BTreeMap::new();
        thinking_level_map.insert("high".to_owned(), Some("high".to_owned()));
        let provider = OpenAiCodexResponsesProvider {
            websockets: WebSocketPool::default(),
            client: Client::new(),
            model: "gpt-5-codex".to_owned(),
            base_url: Some("https://chatgpt.com/backend-api".to_owned()),
            api_key: account_token(),
            model_headers: HeaderMap::new(),
            supports_reasoning: true,
            thinking_level_map: Some(thinking_level_map),
            model_record: Some(record),
        };
        let options = ProviderRequestOptions {
            http_transport: Some(transport),
            transport: Some(super::super::PreferredTransport::Sse),
            reasoning: Some(ThinkingLevel::High),
            max_retries: Some(0),
            ..Default::default()
        };
        let completion = provider
            .complete_with_stream_events(
                &[Message::User("go".to_owned())],
                "base system",
                &[],
                &options,
                &ResponseInterrupt::default(),
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            )
            .await
            .expect("Codex completion");

        assert_eq!(completion.provider_thinking_level.as_deref(), Some("high"));
        assert_eq!(completion.diagnostics.len(), 1);
        assert_eq!(
            completion.diagnostics[0].r#type,
            "openai_input_transformations"
        );
    }
}
