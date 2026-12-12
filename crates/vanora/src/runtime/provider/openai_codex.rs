//! OpenAI Codex's ChatGPT-hosted Responses API adapter.
//!
//! Codex does not use the public OpenAI `/v1/responses` endpoint. It requires
//! the ChatGPT backend route, a bearer token containing the ChatGPT account
//! claim, and Codex-specific request headers.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    error::Error as StdError,
    fmt,
    future::Future,
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use reqwest::{
    Client, Response, Url,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    net::TcpStream,
    sync::Mutex,
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message as WebSocketMessage, client::IntoClientRequest},
};

use super::ServerCompaction;
use super::callbacks::{StreamEventCallback, TextCallback};
use super::responses_common::prepare_responses_messages;
use super::sse::{SseFramer, SseFraming, join_data_lines};
use crate::runtime::tool_sampling::{
    GrammarToolInputBuffer, append_grammar_tool_input_json_delta, close_grammar_tool_input_json,
    resolve_grammar_constrained_sampling, resolve_grammar_tool_input_properties,
};
use crate::runtime::{
    AssistantStreamEvent, CacheRetention, ClientIdentity, ModelSpeed, ProviderCallContext,
    ProviderHttpMethod, ProviderHttpRequest, ProviderHttpResponse, ProviderRequestOptions,
    ProviderResponse, StandardUserAgent, ThinkingLevel, ToolChoice, UserAgentMode,
    model::{
        Completion, Message, PiAssistantContent, PiAssistantMessageDiagnostic, PiTextContent,
        PiThinkingContent, ToolCall, ToolSpec, normalize_tool_call_arguments,
        parse_tool_call_arguments,
    },
};

use super::responses_websocket::{self, Continuation, ResponseInterrupt};

const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api";
const JWT_AUTH_CLAIM: &str = "https://api.openai.com/auth";
const CODEX_WEBSOCKET_BETA: &str = "responses_websockets=2026-02-06";
const CODEX_LITE_METADATA: &str = "ws_request_header_x_openai_internal_codex_responses_lite";
const CODEX_REQUEST_COMPRESSION_ZSTD_LEVEL: i32 = 3;
const CODEX_PREVIOUS_RESPONSE_NOT_FOUND: &str = "previous_response_not_found";
const CODEX_WEBSOCKET_CONNECTION_LIMIT: &str = "websocket_connection_limit_reached";
const NON_VISION_USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const WEBSOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_MAX_RETRIES: u32 = 0;
const BASE_RETRY_DELAY: Duration = Duration::from_secs(1);
const DEFAULT_MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
const WEBSOCKET_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
// The server closes a socket after 60 minutes, even mid-response, and the
// in-flight response is lost. Open a fresh socket after 45 minutes.
const WEBSOCKET_MAX_AGE: Duration = Duration::from_secs(45 * 60);
const WEBSOCKET_CACHE_RETENTION: Duration = Duration::from_secs(5 * 60);
// The Responses API rejects max_output_tokens below 16.
const MIN_OUTPUT_TOKENS: u32 = 16;

type CodexWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct CodexSseResult {
    completion: Completion,
    compaction_items: Vec<Value>,
    output_item_count: usize,
}

#[derive(Default)]
struct CodexWebSocketState {
    session_id: String,
    socket: Option<CodexWebSocket>,
    connected_at: Option<Instant>,
    last_used_at: Option<Instant>,
    continuation: Option<Continuation>,
}

struct CodexWebSocketStateRetention {
    state: Arc<Mutex<CodexWebSocketState>>,
    registered: bool,
    keep: bool,
}

impl Drop for CodexWebSocketStateRetention {
    fn drop(&mut self) {
        if self.registered && !self.keep {
            remove_codex_websocket_state(&self.state);
        }
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum CodexProviderAnchor {
    Heap(usize),
    Instance(usize),
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct CodexWebSocketCacheKey {
    provider_id: u64,
    credential_fingerprint: [u8; 32],
    account_id: String,
    session_id: Option<String>,
}

#[derive(Debug)]
struct CodexApiError {
    code: Option<String>,
    message: String,
}

impl fmt::Display for CodexApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl StdError for CodexApiError {}

struct WebSocketFailure {
    error: anyhow::Error,
    saw_event: bool,
    remember_sse_fallback: bool,
}

static CODEX_SESSION_STATES: OnceLock<
    StdMutex<HashMap<CodexWebSocketCacheKey, Arc<Mutex<CodexWebSocketState>>>>,
> = OnceLock::new();
static CODEX_PROVIDER_IDS: OnceLock<StdMutex<HashMap<CodexProviderAnchor, u64>>> = OnceLock::new();
static NEXT_CODEX_PROVIDER_ID: AtomicU64 = AtomicU64::new(1);
static CODEX_SSE_FALLBACK_SESSIONS: OnceLock<StdMutex<BTreeSet<String>>> = OnceLock::new();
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
    pub client: Client,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key: String,
    pub model_headers: HeaderMap,
    pub supports_reasoning: bool,
    pub thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    pub model_record: Option<crate::runtime::model_catalog::ModelRecord>,
}

struct CompleteWebsocketOrSseParams<'a> {
    endpoint: Url,
    request_body: Value,
    api_key: &'a str,
    account_id: &'a str,
    grammar_tool_input_properties: &'a BTreeMap<String, String>,
    session_id: Option<&'a str>,
    allow_continuation: bool,
    interrupt: &'a ResponseInterrupt,
    assistant_message_index: usize,
    model_headers: &'a HeaderMap,
    options: &'a ProviderRequestOptions,
    call_context: &'a ProviderCallContext,
}

struct CompleteWebsocketParams<'a> {
    endpoint: &'a Url,
    full_body: &'a Value,
    api_key: &'a str,
    account_id: &'a str,
    grammar_tool_input_properties: &'a BTreeMap<String, String>,
    session_id: Option<&'a str>,
    allow_continuation: bool,
    interrupt: &'a ResponseInterrupt,
    assistant_message_index: usize,
    model_headers: &'a HeaderMap,
    options: &'a ProviderRequestOptions,
    call_context: &'a ProviderCallContext,
}

struct CompleteSseParams<'a> {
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
        input.extend(codex_input(
            messages,
            &grammar_tool_input_properties,
            &self.model,
            supports_images,
            configuration_update_effort.as_deref(),
        )?);
        let supports_strict_mode = model_compat
            .and_then(|compat| compat.get("supportsStrictMode").and_then(Value::as_bool))
            .unwrap_or(true);
        let tool_support = super::openai::responses_tool_support(model_compat);
        let initial_tools = super::initial_tool_loadout(tools, options.mid_convo.as_deref());
        let request_tools = match tool_support {
            super::openai::ResponsesToolSupport::Changes => &[][..],
            super::openai::ResponsesToolSupport::Additions => initial_tools.as_slice(),
            super::openai::ResponsesToolSupport::None => tools,
        };
        let tool_definitions = codex_tool_definitions(
            request_tools,
            supports_strict_mode,
            supports_openai_grammar_tools,
        )?;
        if tool_support == super::openai::ResponsesToolSupport::Changes && !initial_tools.is_empty()
        {
            input.insert(
                0,
                json!({
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": codex_tool_definitions(
                        &initial_tools,
                        supports_strict_mode,
                        supports_openai_grammar_tools,
                    )?
                }),
            );
        }
        if let Some(updates) = options.mid_convo.as_ref() {
            super::openai::append_mid_convo_items(
                &mut input,
                instruction_role,
                &self.model,
                model_compat,
                updates,
                super::openai::ResponsesToolOptions {
                    supports_strict_mode,
                    supports_openai_grammar_tools,
                    default_strict_marker: codex_default_strict_marker(),
                },
            )?;
        }
        let request_effort_baseline =
            codex_request_effort_baseline(&mut input, configuration_update_effort.as_deref());

        let endpoint = codex_endpoint(self.base_url.as_deref())?;
        let prompt_cache_key = codex_prompt_cache_key(options);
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
        if let Some(service_tier) = codex_request_service_tier(options) {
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

        let transport_uses_cached_context = !matches!(
            options.transport,
            Some(super::PreferredTransport::Websocket)
        );
        // The WebSocket path starts the stream when its connection is ready and
        // the SSE path starts it when response headers arrive. A WebSocket can
        // still fall back to SSE before yielding an event, so deduplicate Start
        // here rather than letting both transports emit it.
        let mut stream_started = false;
        let mut emit_stream_event = |event: AssistantStreamEvent| {
            if matches!(event, AssistantStreamEvent::Start) {
                if stream_started {
                    return Ok(());
                }
                stream_started = true;
            }
            on_stream_event(event)
        };
        self.complete_websocket_or_sse(
            CompleteWebsocketOrSseParams {
                endpoint,
                request_body,
                api_key,
                account_id: &account_id,
                grammar_tool_input_properties: &grammar_tool_input_properties,
                session_id: prompt_cache_key.as_deref(),
                interrupt,
                allow_continuation: prompt_cache_key.is_some() && transport_uses_cached_context,
                assistant_message_index: messages.len(),
                model_headers: &self.model_headers,
                options,
                call_context: &call_context,
            },
            on_text,
            &mut emit_stream_event,
        )
        .await
        .map(|mut completion| {
            completion.provider_thinking_level = configuration_update_effort;
            completion
        })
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
        input.extend(codex_input(
            messages,
            &grammar_tool_input_properties,
            &self.model,
            supports_images,
            configuration_update_effort.as_deref(),
        )?);
        let supports_strict_mode = model_compat
            .and_then(|compat| compat.get("supportsStrictMode"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let tool_support = super::openai::responses_tool_support(model_compat);
        let initial_tools = super::initial_tool_loadout(tools, options.mid_convo.as_deref());
        let request_tools = match tool_support {
            super::openai::ResponsesToolSupport::Changes => &[][..],
            super::openai::ResponsesToolSupport::Additions => initial_tools.as_slice(),
            super::openai::ResponsesToolSupport::None => tools,
        };
        let tool_definitions = codex_tool_definitions(
            request_tools,
            supports_strict_mode,
            supports_openai_grammar_tools,
        )?;
        if tool_support == super::openai::ResponsesToolSupport::Changes && !initial_tools.is_empty()
        {
            input.insert(
                0,
                json!({
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": codex_tool_definitions(
                        &initial_tools,
                        supports_strict_mode,
                        supports_openai_grammar_tools,
                    )?
                }),
            );
        }
        if let Some(updates) = options.mid_convo.as_ref() {
            super::openai::append_mid_convo_items(
                &mut input,
                instruction_role,
                &self.model,
                model_compat,
                updates,
                super::openai::ResponsesToolOptions {
                    supports_strict_mode,
                    supports_openai_grammar_tools,
                    default_strict_marker: codex_default_strict_marker(),
                },
            )?;
        }
        let request_effort_baseline =
            codex_request_effort_baseline(&mut input, configuration_update_effort.as_deref());
        // This control is sent only with the compaction request; it is not
        // persisted as part of the compacted transcript.
        input.push(json!({"type": "compaction_trigger"}));
        let prompt_cache_key = codex_prompt_cache_key(options);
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
        if let Some(service_tier) = codex_request_service_tier(options) {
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
                    session_id: prompt_cache_key.as_deref(),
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
        if stream.compaction_items.len() != 1 {
            bail!(
                "OpenAI Codex server compaction expected exactly one compaction output item, got {} from {} output items",
                stream.compaction_items.len(),
                stream.output_item_count
            );
        }
        Ok(ServerCompaction {
            compaction_item: stream.compaction_items.into_iter().next().unwrap(),
            response_id,
            usage: completion.usage,
        })
    }

    async fn complete_websocket_or_sse(
        &self,
        params: CompleteWebsocketOrSseParams<'_>,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        let CompleteWebsocketOrSseParams {
            endpoint,
            request_body,
            api_key,
            account_id,
            grammar_tool_input_properties,
            session_id,
            allow_continuation,
            interrupt,
            assistant_message_index,
            model_headers,
            options,
            call_context,
        } = params;
        if options.transport == Some(super::PreferredTransport::Sse) {
            return self
                .complete_sse(
                    CompleteSseParams {
                        endpoint: &endpoint,
                        request_body: &request_body,
                        api_key,
                        account_id,
                        grammar_tool_input_properties,
                        session_id,
                        model_headers,
                        options,
                        call_context,
                    },
                    on_text,
                    on_stream_event,
                )
                .await;
        }
        if codex_sse_fallback_active(session_id) {
            return self
                .complete_sse(
                    CompleteSseParams {
                        endpoint: &endpoint,
                        request_body: &request_body,
                        api_key,
                        account_id,
                        grammar_tool_input_properties,
                        session_id,
                        model_headers,
                        options,
                        call_context,
                    },
                    on_text,
                    on_stream_event,
                )
                .await;
        }
        // Pi retries a missing WebSocket continuation and a connection-limit
        // failure independently, so each gets its own one-retry budget.
        let mut retried_missing_continuation = false;
        let mut retried_connection_limit = false;
        loop {
            match self
                .complete_websocket(
                    CompleteWebsocketParams {
                        endpoint: &endpoint,
                        full_body: &request_body,
                        api_key,
                        account_id,
                        grammar_tool_input_properties,
                        session_id,
                        allow_continuation,
                        interrupt,
                        assistant_message_index,
                        model_headers,
                        options,
                        call_context,
                    },
                    on_text,
                    on_stream_event,
                )
                .await
            {
                Ok(completion) => return Ok(completion),
                Err(failure) => {
                    let code = failure
                        .error
                        .downcast_ref::<CodexApiError>()
                        .and_then(|error| error.code.as_deref());
                    if code == Some(CODEX_PREVIOUS_RESPONSE_NOT_FOUND)
                        && !retried_missing_continuation
                    {
                        retried_missing_continuation = true;
                        continue;
                    }
                    if code == Some(CODEX_WEBSOCKET_CONNECTION_LIMIT)
                        && !failure.saw_event
                        && !retried_connection_limit
                    {
                        retried_connection_limit = true;
                        continue;
                    }
                    if !failure.saw_event {
                        if options
                            .signal
                            .as_ref()
                            .is_some_and(|signal| signal.is_cancelled())
                        {
                            return Err(failure.error);
                        }
                        record_codex_sse_fallback(session_id);
                        return self
                            .complete_sse(
                                CompleteSseParams {
                                    endpoint: &endpoint,
                                    request_body: &request_body,
                                    api_key,
                                    account_id,
                                    grammar_tool_input_properties,
                                    session_id,
                                    model_headers,
                                    options,
                                    call_context,
                                },
                                on_text,
                                on_stream_event,
                            )
                            .await;
                    }
                    if failure.remember_sse_fallback && !codex_request_cancelled(options) {
                        record_codex_sse_fallback(session_id);
                    }
                    return Err(failure.error);
                }
            }
        }
    }

    async fn complete_websocket(
        &self,
        params: CompleteWebsocketParams<'_>,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> std::result::Result<Completion, WebSocketFailure> {
        let CompleteWebsocketParams {
            endpoint,
            full_body,
            api_key,
            account_id,
            grammar_tool_input_properties,
            session_id,
            allow_continuation,
            interrupt,
            assistant_message_index,
            model_headers,
            options,
            call_context,
        } = params;
        let shared_state = self.shared_websocket_state(api_key, account_id, session_id);
        if codex_request_cancelled(options) {
            return Err(WebSocketFailure {
                error: anyhow::anyhow!("OpenAI Codex request was aborted"),
                saw_event: false,
                remember_sse_fallback: false,
            });
        }

        // Pi opens an uncached socket when the session's cached socket is busy.
        // Do the same instead of holding this request behind the full model turn.
        let mut request_state = None;
        let mut state = match shared_state.try_lock() {
            Ok(state) => state,
            Err(_) => {
                request_state = Some(Arc::new(Mutex::new(CodexWebSocketState {
                    session_id: session_id
                        .map(str::to_owned)
                        .unwrap_or_else(next_codex_session_id),
                    ..CodexWebSocketState::default()
                })));
                request_state
                    .as_ref()
                    .expect("request-local Codex state was just initialized")
                    .lock()
                    .await
            }
        };
        let mut state_retention = CodexWebSocketStateRetention {
            state: shared_state.clone(),
            registered: session_id.is_some() && request_state.is_none(),
            keep: false,
        };
        let now = Instant::now();
        if state.socket.is_some()
            && (state
                .connected_at
                .is_some_and(|created| now.duration_since(created) >= WEBSOCKET_MAX_AGE)
                || state
                    .last_used_at
                    .is_some_and(|used| now.duration_since(used) >= WEBSOCKET_IDLE_TIMEOUT))
        {
            clear_websocket_session(&mut state);
        }

        if state.socket.is_none() {
            state.continuation = None;
            let connect_timeout_ms = options
                .websocket_connect_timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(WEBSOCKET_CONNECT_TIMEOUT);
            match connect_codex_websocket(
                endpoint,
                api_key,
                account_id,
                &state.session_id,
                model_headers,
                options,
                connect_timeout_ms,
            )
            .await
            {
                Ok(socket) => {
                    state.socket = Some(socket);
                    state.connected_at = Some(now);
                }
                Err(error) => {
                    return Err(WebSocketFailure {
                        error,
                        saw_event: false,
                        remember_sse_fallback: true,
                    });
                }
            }
        }

        let request_body = state
            .continuation
            .as_ref()
            .filter(|_| allow_continuation)
            .and_then(|continuation| continuation.incremental_body(full_body))
            .unwrap_or_else(|| full_body.clone());
        let incremental = request_body.get("previous_response_id").is_some();
        let mut frame = request_body;
        frame["type"] = json!("response.create");
        // Negotiate Lite on every create, including continuations. The HTTP
        // fallback must keep the original request without WebSocket metadata.
        let official = endpoint.as_str() == "https://chatgpt.com/backend-api/codex/responses";
        let lite = official
            && frame["model"]
                .as_str()
                .is_some_and(codex_model_uses_responses_lite)
            && frame.get("tools").is_none()
            && ["client_metadata", "reasoning"].iter().all(|key| {
                frame
                    .get(*key)
                    .is_none_or(|value| value.is_object() || value.is_null())
            });
        if lite {
            frame["client_metadata"][CODEX_LITE_METADATA] = json!("true");
            frame["reasoning"]["context"] = json!("all_turns");
            frame["parallel_tool_calls"] = json!(false);
        }
        let Some(socket) = state.socket.as_mut() else {
            return Err(WebSocketFailure {
                error: anyhow::anyhow!("Codex WebSocket connection disappeared"),
                saw_event: false,
                remember_sse_fallback: true,
            });
        };
        let send_result = if let Some(signal) = options.signal.as_ref() {
            tokio::select! {
                biased;
                _ = signal.cancelled() => Err(anyhow::anyhow!("OpenAI Codex request was aborted")),
                result = socket.send(WebSocketMessage::text(frame.to_string())) => result.map_err(anyhow::Error::new),
            }
        } else {
            socket
                .send(WebSocketMessage::text(frame.to_string()))
                .await
                .map_err(anyhow::Error::new)
        };
        if let Err(error) = send_result {
            clear_websocket_session(&mut state);
            return Err(WebSocketFailure {
                error: error.context("send OpenAI Codex WebSocket request"),
                saw_event: false,
                remember_sse_fallback: true,
            });
        }

        // The WebSocket connection is established, so the assistant stream has
        // started even if the first event never arrives or fails to parse.
        if let Err(error) = on_stream_event(AssistantStreamEvent::Start) {
            clear_websocket_session(&mut state);
            return Err(WebSocketFailure {
                error,
                // The Start event reached the callback, so a fallback must not
                // begin a second stream.
                saw_event: true,
                remember_sse_fallback: false,
            });
        }
        let mut accumulator = CodexStreamAccumulator::new(
            grammar_tool_input_properties.clone(),
            &self.model,
            codex_request_service_tier(options),
        );
        accumulator.stream_started = true;
        let mut saw_event = false;
        macro_rules! finish_stream_error {
            ($error:expr) => {{
                let error = $error;
                accumulator.record_stream_error(error, codex_request_cancelled(options));
                clear_websocket_session(&mut state);
                return Ok(accumulator.finish());
            }};
        }
        loop {
            let Some(socket) = state.socket.as_mut() else {
                finish_stream_error!(anyhow::anyhow!("Codex WebSocket disappeared"));
            };
            let id = accumulator
                .response_id
                .as_deref()
                .filter(|_| !accumulator.draining);
            let Some(next) = interrupt
                .receive(id, receive_codex_websocket_message(socket, options))
                .await
            else {
                let id = id.expect("only an identified response can be interrupted");
                // Codex uses a drain for steering. Its non-Lite models finish
                // naturally. Custom Codex endpoints retain their interrupt support.
                accumulator.draining = true;
                if (lite || !official)
                    && let Err(error) = await_codex_future(
                        responses_websocket::send_interrupt(socket, id),
                        options.timeout_ms,
                        options.signal.as_ref(),
                        None,
                    )
                    .await
                {
                    finish_stream_error!(error);
                }
                continue;
            };
            let next = match next {
                Ok(next) => next,
                Err(error) => {
                    if saw_event {
                        finish_stream_error!(error.context("read OpenAI Codex WebSocket stream"));
                    }
                    clear_websocket_session(&mut state);
                    return Err(WebSocketFailure {
                        error: error.context("read OpenAI Codex WebSocket stream"),
                        saw_event,
                        remember_sse_fallback: true,
                    });
                }
            };
            let message = match next {
                Some(message) => message,
                None => {
                    let error =
                        anyhow::anyhow!("OpenAI Codex WebSocket closed before response.completed");
                    if saw_event {
                        finish_stream_error!(error);
                    }
                    clear_websocket_session(&mut state);
                    return Err(WebSocketFailure {
                        error,
                        saw_event,
                        remember_sse_fallback: true,
                    });
                }
            };
            let event_text = match message {
                WebSocketMessage::Text(text) => Some(text.to_string()),
                WebSocketMessage::Binary(bytes) => match String::from_utf8(bytes.to_vec()) {
                    Ok(text) => Some(text),
                    Err(error) => {
                        let error = anyhow::Error::new(error)
                            .context("decode OpenAI Codex WebSocket binary event");
                        if saw_event {
                            finish_stream_error!(error);
                        }
                        clear_websocket_session(&mut state);
                        return Err(WebSocketFailure {
                            error,
                            saw_event,
                            remember_sse_fallback: false,
                        });
                    }
                },
                WebSocketMessage::Ping(payload) => {
                    if let Some(socket) = state.socket.as_mut() {
                        let pong = if let Some(signal) = options.signal.as_ref() {
                            tokio::select! {
                                biased;
                                _ = signal.cancelled() => Err(anyhow::anyhow!("OpenAI Codex request was aborted")),
                                result = socket.send(WebSocketMessage::Pong(payload)) => result.map_err(anyhow::Error::new),
                            }
                        } else {
                            socket
                                .send(WebSocketMessage::Pong(payload))
                                .await
                                .map_err(anyhow::Error::new)
                        };
                        if let Err(error) = pong {
                            if saw_event {
                                finish_stream_error!(
                                    error.context("reply to OpenAI Codex WebSocket ping")
                                );
                            }
                            clear_websocket_session(&mut state);
                            return Err(WebSocketFailure {
                                error: error.context("reply to OpenAI Codex WebSocket ping"),
                                saw_event,
                                remember_sse_fallback: true,
                            });
                        }
                    }
                    continue;
                }
                WebSocketMessage::Pong(_) | WebSocketMessage::Frame(_) => continue,
                WebSocketMessage::Close(frame) => {
                    let error = anyhow::anyhow!(
                        "OpenAI Codex WebSocket closed{}",
                        frame
                            .map(|frame| format!(" ({}: {})", u16::from(frame.code), frame.reason))
                            .unwrap_or_default()
                    );
                    if saw_event {
                        finish_stream_error!(error);
                    }
                    clear_websocket_session(&mut state);
                    return Err(WebSocketFailure {
                        error,
                        saw_event,
                        remember_sse_fallback: true,
                    });
                }
            };
            let Some(event_text) = event_text else {
                continue;
            };
            let payload: Value = match serde_json::from_str(&event_text) {
                Ok(payload) => payload,
                Err(error) => {
                    // Pi treats malformed WebSocket JSON as a protocol error and does
                    // not try SSE, even when it was the first received frame.
                    finish_stream_error!(
                        anyhow::Error::from(error).context("parse OpenAI Codex WebSocket event")
                    );
                }
            };
            if let Some(hook) = options.on_provider_stream_event.as_ref()
                && let Err(error) = await_codex_future(
                    hook(&payload, call_context),
                    None,
                    options.signal.as_ref(),
                    None,
                )
                .await
            {
                clear_websocket_session(&mut state);
                return Err(WebSocketFailure {
                    error: error.context("OpenAI Codex stream event hook"),
                    saw_event: true,
                    remember_sse_fallback: false,
                });
            }
            if accumulator.draining {
                if let Err(error) = accumulator.drain(payload) {
                    finish_stream_error!(error);
                }
                if accumulator.saw_terminal_response {
                    break;
                }
                continue;
            }
            if let Some(mut error) = codex_api_error(&payload) {
                if incremental
                    && !saw_event
                    && responses_websocket::rejects_continuation(
                        payload
                            .get("error")
                            .or_else(|| payload.pointer("/response/error"))
                            .unwrap_or(&payload),
                    )
                {
                    error.code = Some(CODEX_PREVIOUS_RESPONSE_NOT_FOUND.to_owned());
                }
                // Pi's output-start wrapper sees yielded events only. A first
                // websocket_connection_limit_reached error is thrown before yield,
                // so it can retry with full context and later fall back to SSE.
                let retry_connection_limit =
                    error.code.as_deref() == Some(CODEX_WEBSOCKET_CONNECTION_LIMIT) && !saw_event;
                let retry_with_full_context = match error.code.as_deref() {
                    Some(CODEX_PREVIOUS_RESPONSE_NOT_FOUND) => true,
                    Some(CODEX_WEBSOCKET_CONNECTION_LIMIT) => !saw_event,
                    _ => false,
                };
                if retry_connection_limit || retry_with_full_context {
                    if !retry_connection_limit {
                        saw_event = true;
                    }
                    let error = anyhow::Error::new(error);
                    clear_websocket_session(&mut state);
                    return Err(WebSocketFailure {
                        error,
                        saw_event,
                        remember_sse_fallback: false,
                    });
                }
            }
            // Pi skips JSON objects without a string `type` without starting the
            // output stream. Typed events, including unknown event types, do start it.
            saw_event |= payload.get("type").and_then(Value::as_str).is_some();
            if let Err(error) = accumulator.consume(payload, on_text, on_stream_event) {
                finish_stream_error!(error);
            }
            if accumulator.saw_terminal_response {
                break;
            }
        }

        if codex_request_cancelled(options) {
            accumulator.record_error("OpenAI Codex request was aborted".to_owned(), true);
        }
        let drained_items = accumulator
            .draining
            .then_some(accumulator.completed_indexes.len());
        let completion = accumulator.finish();
        if matches!(completion.stop_reason.as_deref(), Some("error" | "aborted")) {
            clear_websocket_session(&mut state);
            return Ok(completion);
        }
        let response_items = assistant_response_items(
            &completion,
            assistant_message_index,
            grammar_tool_input_properties,
            &self.model,
        );
        // Never omit a server prefix if any drained output could not be replayed.
        state.continuation = if allow_continuation
            && drained_items.is_none_or(|count| count == response_items.len())
        {
            completion
                .response_id
                .as_ref()
                .map(|response_id| Continuation {
                    request_body: full_body.clone(),
                    response_id: response_id.clone(),
                    response_items,
                })
        } else {
            None
        };
        if session_id.is_some() && request_state.is_none() {
            state.last_used_at = Some(Instant::now());
            state_retention.keep = true;
            schedule_websocket_expiry(Arc::downgrade(&shared_state));
        } else {
            clear_websocket_session(&mut state);
        }
        Ok(completion)
    }

    async fn complete_sse(
        &self,
        params: CompleteSseParams<'_>,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        let CompleteSseParams {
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
        self.request_sse(
            RequestSseParams {
                endpoint,
                request_body,
                api_key,
                account_id,
                grammar_tool_input_properties,
                session_id,
                model_headers,
                options,
                call_context,
            },
            on_text,
            on_stream_event,
        )
        .await
        .map(|stream| stream.completion)
    }

    async fn request_sse(
        &self,
        params: RequestSseParams<'_>,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<CodexSseResult> {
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
            let mut accumulator = CodexStreamAccumulator::new(
                grammar_tool_input_properties.clone(),
                &self.model,
                codex_request_service_tier(options),
            );
            accumulator.stream_started = true;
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
                    if accumulator.saw_terminal_response {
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
            return Ok(accumulator.finish_with_compaction_items());
        }

        bail!("OpenAI Codex SSE request exhausted retries")
    }

    fn instance_anchor(&self) -> CodexProviderAnchor {
        // Prefer an owned heap buffer whose address stays stable across moves
        // and never aliases empty-string dangling pointers.
        if self.model.capacity() > 0 {
            CodexProviderAnchor::Heap(self.model.as_ptr() as usize)
        } else if self.api_key.capacity() > 0 {
            CodexProviderAnchor::Heap(self.api_key.as_ptr() as usize)
        } else if let Some(base_url) = self.base_url.as_ref().filter(|url| url.capacity() > 0) {
            CodexProviderAnchor::Heap(base_url.as_ptr() as usize)
        } else {
            CodexProviderAnchor::Instance(std::ptr::from_ref(self) as usize)
        }
    }

    fn provider_instance_id(&self) -> u64 {
        let anchor = self.instance_anchor();
        let ids = CODEX_PROVIDER_IDS.get_or_init(|| StdMutex::new(HashMap::new()));
        let mut ids = ids.lock().unwrap_or_else(|poison| poison.into_inner());
        *ids.entry(anchor)
            .or_insert_with(|| NEXT_CODEX_PROVIDER_ID.fetch_add(1, Ordering::Relaxed))
    }

    fn shared_websocket_state(
        &self,
        api_key: &str,
        account_id: &str,
        session_id: Option<&str>,
    ) -> Arc<Mutex<CodexWebSocketState>> {
        // Pi only caches a WebSocket when the caller supplied a session ID.
        // Without one it creates a fresh request ID and closes that socket at
        // the end of the call; sharing the `None` cache entry would accidentally
        // reuse both the connection and its request ID across unrelated calls.
        if session_id.is_none() {
            return Arc::new(Mutex::new(CodexWebSocketState {
                session_id: next_codex_session_id(),
                ..CodexWebSocketState::default()
            }));
        }

        let key = CodexWebSocketCacheKey {
            provider_id: self.provider_instance_id(),
            credential_fingerprint: Sha256::digest(api_key.as_bytes()).into(),
            account_id: account_id.to_owned(),
            session_id: session_id.map(str::to_owned),
        };
        let states = CODEX_SESSION_STATES.get_or_init(|| StdMutex::new(HashMap::new()));
        let mut states = states.lock().unwrap_or_else(|poison| poison.into_inner());
        states
            .entry(key.clone())
            .or_insert_with(|| {
                Arc::new(Mutex::new(CodexWebSocketState {
                    session_id: key.session_id.unwrap_or_else(next_codex_session_id),
                    ..CodexWebSocketState::default()
                }))
            })
            .clone()
    }
}

enum CodexHttpResponse {
    Reqwest(Response),
    Injected {
        response: ProviderHttpResponse,
        deadline: Option<(tokio::time::Instant, u64)>,
    },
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
            Self::Injected { response, .. } => response.metadata.clone(),
        }
    }

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Reqwest(response) => response
                .chunk()
                .await
                .context("read OpenAI Codex SSE stream")
                .map(|chunk| chunk.map(|chunk| chunk.to_vec())),
            Self::Injected { response, deadline } => {
                if let Some((deadline, timeout_ms)) = *deadline {
                    match tokio::time::timeout_at(deadline, response.body.next_chunk()).await {
                        Ok(chunk) => chunk
                            .transpose()
                            .context("read injected OpenAI Codex SSE stream"),
                        Err(_) => {
                            bail!("OpenAI Codex SSE stream timed out after {timeout_ms}ms")
                        }
                    }
                } else {
                    response
                        .body
                        .next_chunk()
                        .await
                        .transpose()
                        .context("read injected OpenAI Codex SSE stream")
                }
            }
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
        let deadline = options
            .timeout_ms
            .filter(|timeout_ms| *timeout_ms > 0)
            .map(|timeout_ms| {
                (
                    tokio::time::Instant::now() + Duration::from_millis(timeout_ms),
                    timeout_ms,
                )
            });
        return Ok(CodexHttpResponse::Injected { response, deadline });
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

async fn receive_codex_websocket_message(
    socket: &mut CodexWebSocket,
    options: &ProviderRequestOptions,
) -> Result<Option<WebSocketMessage>> {
    let idle_timeout_ms = options.timeout_ms;
    let receive = async {
        let next = if let Some(timeout_ms) = idle_timeout_ms.filter(|timeout_ms| *timeout_ms > 0) {
            tokio::time::timeout(Duration::from_millis(timeout_ms), socket.next())
                .await
                .map_err(|_| {
                    anyhow::anyhow!("OpenAI Codex WebSocket idle timeout after {timeout_ms}ms")
                })?
        } else {
            socket.next().await
        };
        next.transpose()
            .context("read OpenAI Codex WebSocket stream")
    };
    if let Some(signal) = options.signal.as_ref() {
        tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("OpenAI Codex request was aborted"),
            result = receive => result,
        }
    } else {
        receive.await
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

fn codex_user_agent(identity: Option<&ClientIdentity>) -> String {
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

fn codex_sse_fallback_active(session_id: Option<&str>) -> bool {
    let Some(session_id) = session_id else {
        return false;
    };
    CODEX_SSE_FALLBACK_SESSIONS
        .get_or_init(|| StdMutex::new(BTreeSet::new()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .contains(session_id)
}

fn record_codex_sse_fallback(session_id: Option<&str>) {
    let Some(session_id) = session_id else {
        return;
    };
    CODEX_SSE_FALLBACK_SESSIONS
        .get_or_init(|| StdMutex::new(BTreeSet::new()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(session_id.to_owned());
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

impl Drop for OpenAiCodexResponsesProvider {
    fn drop(&mut self) {
        let anchor = self.instance_anchor();
        let provider_id = CODEX_PROVIDER_IDS.get().and_then(|ids| {
            ids.lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&anchor)
        });
        if let (Some(provider_id), Some(states)) = (provider_id, CODEX_SESSION_STATES.get()) {
            states
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .retain(|key, _| key.provider_id != provider_id);
        }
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

fn codex_prompt_cache_key(options: &ProviderRequestOptions) -> Option<String> {
    if options.cache_retention == Some(CacheRetention::None) {
        return None;
    }
    options
        .session_id
        .as_deref()
        .filter(|session_id| !session_id.is_empty())
        .map(|session_id| session_id.chars().take(64).collect())
}

fn codex_configuration_update_effort(
    compat: Option<&Value>,
    supports_reasoning: bool,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
    options: &ProviderRequestOptions,
) -> Option<String> {
    if !supports_reasoning
        || compat
            .and_then(|compat| compat.get("supportsMidConvoEffort"))
            .and_then(Value::as_bool)
            != Some(true)
    {
        return None;
    }
    match options.reasoning {
        Some(level) => clamp_codex_reasoning(level, true, thinking_level_map),
        None => match thinking_level_map.and_then(|map| map.get("off")) {
            Some(None) => None,
            Some(Some(effort)) => Some(effort.clone()),
            None => Some("none".to_owned()),
        },
    }
}

fn codex_request_effort_baseline(input: &mut Vec<Value>, effort: Option<&str>) -> Option<String> {
    let effort = effort?;
    input.push(json!({
        "type": "configuration_update",
        "reasoning": {"effort": effort}
    }));
    // Codex can apply less reasoning if the first effort is sent as an update.
    // Match Pi's initial baseline and keep only subsequent changes in the input.
    let mut baseline = None;
    let mut previous = None;
    input.retain(|item| {
        if item["type"] != "configuration_update" {
            return true;
        }
        let Some(effort) = item["reasoning"]["effort"].as_str() else {
            return true;
        };
        if previous.as_deref() == Some(effort) {
            return false;
        }
        previous = Some(effort.to_owned());
        if baseline.is_none() {
            baseline.clone_from(&previous);
            return false;
        }
        true
    });
    baseline
}

fn apply_codex_generation_options(
    request_body: &mut Value,
    supports_reasoning: bool,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
    request_effort_baseline: Option<&str>,
    options: &ProviderRequestOptions,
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

    if let Some(effort) = request_effort_baseline {
        request_body["reasoning"] = json!({
            "effort": effort,
            "summary": codex_reasoning_summary(options)?
        });
    } else if let Some(requested) = options.reasoning {
        if let Some(effort) =
            clamp_codex_reasoning(requested, supports_reasoning, thinking_level_map)
        {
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
) -> Option<String> {
    if !supports_reasoning {
        return None;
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
    }
}

#[derive(Default)]
struct CodexStreamAccumulator {
    text_by_index: BTreeMap<usize, String>,
    content_by_index: BTreeMap<usize, PiAssistantContent>,
    message_output_indexes: BTreeSet<usize>,
    text_delta_indexes: BTreeSet<usize>,
    text_callback_indexes: BTreeSet<usize>,
    started_tool_indexes: BTreeSet<usize>,
    calls: BTreeMap<usize, ToolCall>,
    partial_calls: BTreeMap<usize, CodexPartialToolCall>,
    compaction_items: Vec<Value>,
    completed_indexes: BTreeSet<usize>,
    draining: bool,
    grammar_tool_input_properties: BTreeMap<String, String>,
    saw_terminal_response: bool,
    usage: Option<crate::runtime::ProviderUsage>,
    model: String,
    request_service_tier: Option<String>,
    cost_multiplier: Option<f64>,
    stop_reason: Option<String>,
    response_id: Option<String>,
    response_model: Option<String>,
    raw_stop_reason: Option<String>,
    error_message: Option<String>,
    stream_error: Option<anyhow::Error>,
    end_turn: Option<bool>,
    diagnostics: Vec<PiAssistantMessageDiagnostic>,
    stream_started: bool,
}

#[derive(Default)]
struct CodexPartialToolCall {
    call_id: String,
    item_id: String,
    name: String,
    arguments: String,
    is_custom: bool,
    grammar_input: Option<GrammarToolInputBuffer>,
}

fn emit_codex_tool_call_start(
    content_index: usize,
    partial: &CodexPartialToolCall,
    started_indexes: &mut BTreeSet<usize>,
    on_stream_event: &mut StreamEventCallback<'_>,
) -> Result<()> {
    if partial.call_id.is_empty()
        || partial.name.is_empty()
        || !started_indexes.insert(content_index)
    {
        return Ok(());
    }
    let id = if partial.item_id.is_empty() {
        partial.call_id.clone()
    } else {
        format!("{}|{}", partial.call_id, partial.item_id)
    };
    on_stream_event(AssistantStreamEvent::ToolCallStart {
        content_index,
        id,
        name: partial.name.clone(),
        arguments: partial.arguments.clone(),
    })
}

impl CodexStreamAccumulator {
    fn new(
        grammar_tool_input_properties: BTreeMap<String, String>,
        model: &str,
        request_service_tier: Option<&str>,
    ) -> Self {
        Self {
            grammar_tool_input_properties,
            model: model.to_owned(),
            request_service_tier: request_service_tier.map(str::to_owned),
            ..Self::default()
        }
    }

    fn record_error(&mut self, message: String, aborted: bool) {
        self.error_message = Some(message);
        self.stop_reason = Some(if aborted { "aborted" } else { "error" }.to_owned());
        self.saw_terminal_response = true;
    }

    fn record_stream_error(&mut self, error: anyhow::Error, aborted: bool) {
        self.record_error(format!("{error:#}"), aborted);
        self.stream_error = Some(error);
    }

    /// Steering is settled by the original response's terminal event, even
    /// when the service rejects the interrupt or sends no acknowledgement.
    fn drain(&mut self, payload: Value) -> Result<()> {
        let id = self.response_id.as_deref().context("missing response ID")?;
        if payload.get("response_id").is_some_and(|value| value != id) {
            bail!("Codex drain received an event for a different response");
        }
        match payload["type"].as_str() {
            Some("response.output_item.done") => {}
            Some("response.completed" | "response.done" | "response.incomplete") => {
                let response = &payload["response"];
                let interrupted = response["status"] == "incomplete"
                    && response["incomplete_details"]["reason"] == "interrupted";
                if response["id"] != id || !(interrupted || response["status"] == "completed") {
                    bail!("Codex drain did not settle the active response");
                }
                // The accumulator also holds streamed drafts. Only a finished
                // output item belongs to the server's continuation prefix.
                self.partial_calls.clear();
                self.text_by_index
                    .retain(|index, _| self.completed_indexes.contains(index));
                self.content_by_index
                    .retain(|index, _| self.completed_indexes.contains(index));
                if let Some(output) = response["output"].as_array()
                    && output.len() > self.completed_indexes.len()
                {
                    bail!("Codex drain is missing completed output items");
                }
            }
            Some("response.created" | "response.failed" | "response.cancelled" | "error") => {
                bail!("Codex drain ended without a reusable response");
            }
            _ => return Ok(()),
        }
        self.consume(payload, &mut |_| Ok(()), &mut |_| Ok(()))
    }

    fn consume(
        &mut self,
        payload: Value,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<()> {
        if payload.get("type").and_then(Value::as_str).is_some() && !self.stream_started {
            on_stream_event(AssistantStreamEvent::Start)?;
            self.stream_started = true;
        }
        match payload.get("type").and_then(Value::as_str) {
            Some("response.created") => {
                if let Some(response) = payload.get("response") {
                    self.response_id = response
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    self.response_model = response
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
            }
            Some("response.output_item.added") => {
                if let Some(item) = payload.get("item") {
                    match item.get("type").and_then(Value::as_str) {
                        Some("function_call" | "custom_tool_call") => {
                            let index = output_index(&payload)?;
                            let partial = self.partial_calls.entry(index).or_default();
                            codex_merge_partial_tool_call(
                                partial,
                                item,
                                &self.grammar_tool_input_properties,
                            )?;
                            emit_codex_tool_call_start(
                                index,
                                partial,
                                &mut self.started_tool_indexes,
                                on_stream_event,
                            )?;
                        }
                        Some("message") => {
                            let index = output_index(&payload)?;
                            self.message_output_indexes.insert(index);
                            on_stream_event(AssistantStreamEvent::TextStart {
                                content_index: index,
                            })?;
                            self.content_by_index.entry(index).or_insert_with(|| {
                                PiAssistantContent::Text(PiTextContent {
                                    text: String::new(),
                                    text_signature: None,
                                })
                            });
                        }
                        Some("reasoning") => {
                            let index = output_index(&payload)?;
                            on_stream_event(AssistantStreamEvent::ThinkingStart {
                                content_index: index,
                            })?;
                            self.content_by_index.entry(index).or_insert_with(|| {
                                PiAssistantContent::Thinking(PiThinkingContent {
                                    thinking: String::new(),
                                    thinking_signature: None,
                                    redacted: None,
                                })
                            });
                        }
                        _ => {}
                    }
                }
            }
            Some("response.reasoning_summary_text.delta")
            | Some("response.reasoning_text.delta") => {
                let index = output_index(&payload)?;
                if let (Some(delta), Some(PiAssistantContent::Thinking(block))) = (
                    payload.get("delta").and_then(Value::as_str),
                    self.content_by_index.get_mut(&index),
                ) {
                    block.thinking.push_str(delta);
                    if let Some(delta) = payload.get("delta").and_then(Value::as_str)
                        && !delta.is_empty()
                    {
                        on_stream_event(AssistantStreamEvent::ThinkingDelta {
                            content_index: index,
                            delta: delta.to_owned(),
                        })?;
                    }
                }
            }
            Some("response.reasoning_summary_part.done") => {
                let index = output_index(&payload)?;
                if let Some(PiAssistantContent::Thinking(block)) =
                    self.content_by_index.get_mut(&index)
                {
                    block.thinking.push_str("\n\n");
                    on_stream_event(AssistantStreamEvent::ThinkingDelta {
                        content_index: index,
                        delta: "\n\n".to_owned(),
                    })?;
                }
            }
            Some("response.function_call_arguments.delta") => {
                let index = output_index(&payload)?;
                let delta = payload
                    .get("delta")
                    .and_then(Value::as_str)
                    .context("Codex Responses tool argument delta is missing delta")?;
                if let Some(partial) = self.partial_calls.get_mut(&index)
                    && !partial.is_custom
                {
                    emit_codex_tool_call_start(
                        index,
                        partial,
                        &mut self.started_tool_indexes,
                        on_stream_event,
                    )?;
                    partial.arguments.push_str(delta);
                    on_stream_event(AssistantStreamEvent::ToolCallDelta {
                        content_index: index,
                        delta: delta.to_owned(),
                    })?;
                }
            }
            Some("response.function_call_arguments.done") => {
                let index = output_index(&payload)?;
                let arguments = payload
                    .get("arguments")
                    .and_then(Value::as_str)
                    .context("Codex Responses completed tool arguments are missing")?;
                if let Some(partial) = self.partial_calls.get_mut(&index)
                    && !partial.is_custom
                {
                    partial.arguments = arguments.to_owned();
                }
            }
            Some("response.custom_tool_call_input.delta") => {
                let index = output_index(&payload)?;
                if let Some(partial) = self
                    .partial_calls
                    .get_mut(&index)
                    .filter(|partial| partial.is_custom && !partial.name.is_empty())
                {
                    let delta = payload
                        .get("delta")
                        .and_then(Value::as_str)
                        .context("Codex Responses custom tool input delta is missing delta")?;
                    let input_property = self
                        .grammar_tool_input_properties
                        .get(&partial.name)
                        .map(String::as_str)
                        .unwrap_or("input");
                    let buffer = partial.grammar_input.get_or_insert_default();
                    if let Some(json_delta) =
                        append_grammar_tool_input_json_delta(buffer, input_property, delta)?
                    {
                        emit_codex_tool_call_start(
                            index,
                            partial,
                            &mut self.started_tool_indexes,
                            on_stream_event,
                        )?;
                        partial.arguments.push_str(&json_delta);
                        on_stream_event(AssistantStreamEvent::ToolCallDelta {
                            content_index: index,
                            delta: json_delta,
                        })?;
                    }
                }
            }
            Some("response.custom_tool_call_input.done") => {
                let index = output_index(&payload)?;
                if let Some(partial) = self
                    .partial_calls
                    .get_mut(&index)
                    .filter(|partial| partial.is_custom && !partial.name.is_empty())
                {
                    let final_input = payload.get("input").and_then(Value::as_str);
                    let input_property = self
                        .grammar_tool_input_properties
                        .get(&partial.name)
                        .map(String::as_str)
                        .unwrap_or("input");
                    let buffer = partial.grammar_input.get_or_insert_default();
                    if let Some(json_delta) =
                        close_grammar_tool_input_json(buffer, input_property, final_input)?
                    {
                        emit_codex_tool_call_start(
                            index,
                            partial,
                            &mut self.started_tool_indexes,
                            on_stream_event,
                        )?;
                        partial.arguments.push_str(&json_delta);
                        on_stream_event(AssistantStreamEvent::ToolCallDelta {
                            content_index: index,
                            delta: json_delta,
                        })?;
                    }
                }
            }
            Some("response.output_text.delta") | Some("response.refusal.delta") => {
                if let Some(delta) = payload.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    let index = output_index(&payload)?;
                    if !self.message_output_indexes.contains(&index) {
                        return Ok(());
                    }
                    self.text_by_index.entry(index).or_default().push_str(delta);
                    self.text_delta_indexes.insert(index);
                    if let Some(PiAssistantContent::Text(block)) =
                        self.content_by_index.get_mut(&index)
                    {
                        block.text.push_str(delta);
                    }
                    on_text(delta)?;
                    on_stream_event(AssistantStreamEvent::TextDelta {
                        content_index: index,
                        delta: delta.to_owned(),
                    })?;
                }
            }
            Some("response.output_item.done") => {
                let index = output_index(&payload)?;
                self.completed_indexes.insert(index);
                if let Some(item) = payload.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("compaction") {
                        self.compaction_items.push(item.clone());
                    }
                    match item.get("type").and_then(Value::as_str) {
                        Some("function_call" | "custom_tool_call") => {
                            let partial = self.partial_calls.remove(&index);
                            let call = match response_tool_call(
                                item,
                                partial.as_ref(),
                                &self.grammar_tool_input_properties,
                            ) {
                                Ok(call) => call,
                                Err(error) => {
                                    if let Some(partial) = partial {
                                        self.partial_calls.insert(index, partial);
                                    }
                                    return Err(error);
                                }
                            };
                            emit_codex_tool_call_start(
                                index,
                                &CodexPartialToolCall {
                                    call_id: call.id.clone(),
                                    name: call.name.clone(),
                                    arguments: String::new(),
                                    ..CodexPartialToolCall::default()
                                },
                                &mut self.started_tool_indexes,
                                on_stream_event,
                            )?;
                            on_stream_event(AssistantStreamEvent::ToolCallEnd {
                                content_index: index,
                                id: call.id.clone(),
                                name: call.name.clone(),
                                arguments: call.input.clone(),
                                arguments_error: call.arguments_error.clone(),
                            })?;
                            self.content_by_index
                                .insert(index, super::openai::response_tool_content(&call, item));
                            self.calls.insert(index, call);
                        }
                        Some("message") => {
                            let final_text = response_message_text(item);
                            if !self.text_delta_indexes.contains(&index)
                                && self.text_callback_indexes.insert(index)
                                && !final_text.is_empty()
                            {
                                on_text(&final_text)?;
                            }
                            on_stream_event(AssistantStreamEvent::TextEnd {
                                content_index: index,
                                content: final_text.clone(),
                            })?;
                            self.text_by_index.insert(index, final_text.clone());
                            self.content_by_index.insert(
                                index,
                                super::openai::response_text_content(item, final_text),
                            );
                        }
                        Some("reasoning") => {
                            let fallback = match self.content_by_index.get(&index) {
                                Some(PiAssistantContent::Thinking(block)) => {
                                    block.thinking.as_str()
                                }
                                _ => "",
                            };
                            self.content_by_index.insert(
                                index,
                                super::openai::response_thinking_content(item, fallback)?,
                            );
                            if let Some(PiAssistantContent::Thinking(block)) =
                                self.content_by_index.get(&index)
                            {
                                on_stream_event(AssistantStreamEvent::ThinkingEnd {
                                    content_index: index,
                                    content: block.thinking.clone(),
                                })?;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some("response.done") | Some("response.completed") | Some("response.incomplete") => {
                let response = payload
                    .get("response")
                    .context("Codex terminal event is missing its response")?;
                self.usage = response.get("usage").and_then(codex_responses_usage);
                let response_service_tier = response.get("service_tier").and_then(Value::as_str);
                self.cost_multiplier = codex_service_tier_cost_multiplier(
                    &self.model,
                    resolve_codex_service_tier(
                        response_service_tier,
                        self.request_service_tier.as_deref(),
                    ),
                );
                let status = response.get("status").and_then(Value::as_str);
                let incomplete_reason = response
                    .get("incomplete_details")
                    .and_then(|details| details.get("reason"))
                    .and_then(Value::as_str);
                if let Some(model) = response.get("model").and_then(Value::as_str) {
                    self.response_model = Some(model.to_owned());
                }
                self.raw_stop_reason = super::openai::raw_responses_stop_reason(
                    normalized_codex_status(status),
                    incomplete_reason,
                );
                self.end_turn = response.get("end_turn").and_then(Value::as_bool);
                let reason = if self.draining {
                    Ok(if self.content_by_index.is_empty() {
                        "steered"
                    } else {
                        "stop"
                    })
                } else {
                    map_terminal_stop_reason(status, incomplete_reason)
                };
                match reason {
                    Ok(mapped_reason) => {
                        self.stop_reason = Some(
                            if mapped_reason == "stop"
                                && (!self.calls.is_empty() || !self.partial_calls.is_empty())
                            {
                                "toolUse".to_owned()
                            } else {
                                mapped_reason.to_owned()
                            },
                        );
                    }
                    Err(error) => self.record_error(format!("{error:#}"), false),
                }
                if let Some(id) = response.get("id").and_then(Value::as_str) {
                    self.response_id = Some(id.to_owned());
                }
                super::openai::backfill_response_reasoning_signatures(
                    &mut self.content_by_index,
                    response,
                );
                self.diagnostics
                    .extend(super::openai::responses_input_transformation_diagnostics(
                        response.get("input_transformations"),
                    ));
                self.saw_terminal_response = true;
            }
            Some("response.failed") | Some("error") => {
                if let Some(response) = payload.get("response") {
                    if let Some(status) = response.get("status").and_then(Value::as_str) {
                        self.raw_stop_reason = Some(status.to_owned());
                    }
                    if let Some(id) = response.get("id").and_then(Value::as_str) {
                        self.response_id = Some(id.to_owned());
                    }
                    if let Some(model) = response.get("model").and_then(Value::as_str) {
                        self.response_model = Some(model.to_owned());
                    }
                    self.usage = response.get("usage").and_then(codex_responses_usage);
                    let response_service_tier =
                        response.get("service_tier").and_then(Value::as_str);
                    self.cost_multiplier = codex_service_tier_cost_multiplier(
                        &self.model,
                        resolve_codex_service_tier(
                            response_service_tier,
                            self.request_service_tier.as_deref(),
                        ),
                    );
                }
                let error = codex_api_error(&payload)
                    .map(|error| error.message)
                    .unwrap_or_else(|| "An unknown error occurred".to_owned());
                self.record_error(error, false);
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self) -> Completion {
        self.finish_with_compaction_items().completion
    }

    fn finish_with_compaction_items(mut self) -> CodexSseResult {
        if !self.saw_terminal_response {
            self.record_error(
                "OpenAI Codex Responses stream ended before a terminal response event".to_owned(),
                false,
            );
        }
        if self.stop_reason.as_deref() == Some("toolUse")
            && let Some((index, partial)) = self.partial_calls.first_key_value()
        {
            let message = format!(
                "OpenAI Codex Responses stream completed with an unfinished tool call: {} at output index {index}",
                if partial.name.is_empty() {
                    "<unknown>"
                } else {
                    &partial.name
                }
            );
            self.record_error(message, false);
        }
        if self.error_message.is_some() {
            self.finish_partial_tool_calls();
        }
        CodexSseResult {
            completion: Completion {
                text: self.text_by_index.into_values().collect(),
                tool_calls: self.calls.into_values().collect(),
                usage: self.usage,
                cost_multiplier: self.cost_multiplier,
                stop_reason: self.stop_reason,
                response_id: self.response_id,
                content: self.content_by_index.into_values().collect(),
                response_model: self.response_model,
                raw_stop_reason: self.raw_stop_reason,
                error_message: self.error_message,
                stream_error: self.stream_error,
                end_turn: self.end_turn,
                diagnostics: self.diagnostics,
                ..Completion::default()
            },
            compaction_items: self.compaction_items,
            output_item_count: self.completed_indexes.len(),
        }
    }

    fn finish_partial_tool_calls(&mut self) {
        for (index, partial) in std::mem::take(&mut self.partial_calls) {
            if partial.call_id.is_empty() || partial.name.is_empty() {
                continue;
            }
            let item_type = if partial.is_custom {
                "custom_tool_call"
            } else {
                "function_call"
            };
            let item = json!({
                "type": item_type,
                "id": partial.item_id.as_str(),
                "call_id": partial.call_id.as_str(),
                "name": partial.name.as_str(),
                "arguments": ""
            });
            let Ok(call) =
                response_tool_call(&item, Some(&partial), &self.grammar_tool_input_properties)
            else {
                continue;
            };
            self.content_by_index
                .insert(index, super::openai::response_tool_content(&call, &item));
            self.calls.insert(index, call);
        }
    }
}

fn codex_request_service_tier(options: &ProviderRequestOptions) -> Option<&str> {
    match options.model_speed {
        Some(ModelSpeed::Standard) => Some("default"),
        Some(ModelSpeed::Fast) => Some("priority"),
        None => options
            .service_tier
            .as_deref()
            .filter(|tier| !tier.is_empty()),
    }
}

fn resolve_codex_service_tier<'a>(
    response_tier: Option<&'a str>,
    request_tier: Option<&'a str>,
) -> Option<&'a str> {
    if response_tier == Some("default") && matches!(request_tier, Some("flex" | "priority")) {
        return request_tier;
    }
    response_tier.or(request_tier)
}

fn codex_service_tier_cost_multiplier(model: &str, service_tier: Option<&str>) -> Option<f64> {
    match service_tier {
        Some("flex") => Some(0.5),
        Some("priority" | "fast") if model == "gpt-5.5" => Some(2.5),
        Some("priority" | "fast") => Some(2.0),
        _ => None,
    }
}

fn codex_api_error(payload: &Value) -> Option<CodexApiError> {
    let event_type = payload.get("type").and_then(Value::as_str)?;
    if event_type == "response.failed" {
        let error = payload
            .get("response")
            .and_then(|response| response.get("error"));
        return Some(CodexApiError {
            code: error
                .and_then(|error| error.get("code"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            message: error
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .filter(|message| !message.is_empty())
                .unwrap_or("Codex response failed")
                .to_owned(),
        });
    }
    match event_type {
        "error" => {
            let error = payload
                .get("error")
                .filter(|value| value.is_object())
                .unwrap_or(payload);
            let code = payload
                .get("code")
                .and_then(Value::as_str)
                .or_else(|| error.get("code").and_then(Value::as_str));
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.get("message").and_then(Value::as_str))
                .filter(|message| !message.is_empty())
                .or_else(|| code.filter(|code| !code.is_empty()))
                .map(str::to_owned)
                .unwrap_or_else(|| payload.to_string());
            Some(CodexApiError {
                code: code.map(str::to_owned),
                message: format!("Codex error: {message}"),
            })
        }
        _ => None,
    }
}

fn assistant_response_items(
    completion: &Completion,
    message_index: usize,
    grammar_tool_input_properties: &BTreeMap<String, String>,
    model: &str,
) -> Vec<Value> {
    let replay = completion.to_pi_assistant_message(
        "openai-codex",
        "openai-codex-responses",
        model,
        None,
        &completion.text,
        0,
        None,
    );
    let message = Message::Assistant {
        text: replay.text_projection(),
        tool_calls: replay.tool_call_projection(),
        usage: completion.usage.clone(),
        stop_reason: completion.stop_reason.clone(),
        response_id: completion.response_id.clone(),
        replay: Some(replay),
    };
    codex_input_message(
        message_index,
        &message,
        grammar_tool_input_properties,
        &BTreeSet::new(),
        model,
        false,
    )
    .unwrap_or_default()
}

fn clear_websocket_session(state: &mut CodexWebSocketState) {
    state.socket = None;
    state.connected_at = None;
    state.last_used_at = None;
    state.continuation = None;
}

fn remove_codex_websocket_state(state: &Arc<Mutex<CodexWebSocketState>>) {
    let Some(states) = CODEX_SESSION_STATES.get() else {
        return;
    };
    states
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .retain(|_, cached| !Arc::ptr_eq(cached, state));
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

fn schedule_websocket_expiry(state: std::sync::Weak<Mutex<CodexWebSocketState>>) {
    tokio::spawn(async move {
        sleep(WEBSOCKET_CACHE_RETENTION).await;
        let Some(shared_state) = state.upgrade() else {
            return;
        };
        let mut state = shared_state.lock().await;
        if state
            .last_used_at
            .is_some_and(|last_used| last_used.elapsed() >= WEBSOCKET_CACHE_RETENTION)
        {
            clear_websocket_session(&mut state);
            remove_codex_websocket_state(&shared_state);
        }
    });
}

async fn connect_codex_websocket(
    endpoint: &Url,
    api_key: &str,
    account_id: &str,
    session_id: &str,
    model_headers: &HeaderMap,
    options: &ProviderRequestOptions,
    connect_timeout: Duration,
) -> Result<CodexWebSocket> {
    let mut endpoint = endpoint.clone();
    let websocket_scheme = match endpoint.scheme() {
        "https" => "wss",
        "http" => "ws",
        other => bail!("unsupported Codex WebSocket URL scheme {other:?}"),
    };
    endpoint
        .set_scheme(websocket_scheme)
        .map_err(|()| anyhow::anyhow!("cannot set Codex WebSocket URL scheme"))?;
    let mut request = endpoint
        .as_str()
        .into_client_request()
        .context("build OpenAI Codex WebSocket handshake")?;
    // Keep the upgrade headers and fresh WebSocket key from IntoClientRequest.
    request.headers_mut().extend(codex_request_headers(
        model_headers,
        options,
        api_key,
        account_id,
        Some(session_id),
        true,
    )?);

    let connect = async move {
        let connected = if connect_timeout.is_zero() {
            connect_async(request).await.map_err(anyhow::Error::from)
        } else {
            timeout(connect_timeout, connect_async(request))
                .await
                .map_err(|_| anyhow::anyhow!("Codex WebSocket connection timed out"))?
                .map_err(anyhow::Error::from)
        }?;
        Ok(connected.0)
    };
    let socket = await_codex_future(
        connect,
        None,
        options.signal.as_ref(),
        Some("OpenAI Codex request was aborted"),
    )
    .await?;
    Ok(socket)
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
            if configuration_update_effort.is_some()
                && let Message::Assistant {
                    replay: Some(replay),
                    ..
                } = message
                && replay.provider == "openai-codex"
                && replay.api == "openai-codex-responses"
                && replay.model == model
                && let Some(previous_effort) = replay.provider_thinking_level.as_deref()
            {
                input.push(json!({
                    "type": "configuration_update",
                    "reasoning": {"effort": previous_effort}
                }));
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

fn codex_tool_definitions(
    tools: &[ToolSpec],
    supports_strict_mode: bool,
    supports_openai_grammar_tools: bool,
) -> Result<Vec<Value>> {
    tools
        .iter()
        .map(|tool| {
            let (parameters, strict) = super::openai::resolve_json_schema_tool_sampling(
                tool,
                supports_strict_mode,
                codex_default_strict_marker(),
            )?;
            if let Some(grammar) =
                resolve_grammar_constrained_sampling(tool, supports_openai_grammar_tools)?
            {
                return Ok(json!({
                    "type": "custom",
                    "name": tool.name,
                    "description": tool.description,
                    "format": {
                        "type": "grammar",
                        "syntax": grammar.syntax,
                        "definition": grammar.definition
                    }
                }));
            }
            let mut definition = json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": parameters
            });
            if let Some(strict) = strict {
                definition["strict"] = strict;
            }
            Ok(definition)
        })
        .collect()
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
                replay: replay.as_ref(),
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
                    replay.as_ref(),
                    supports_images,
                )
            }));
        }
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

fn output_index(payload: &Value) -> Result<usize> {
    payload
        .get("output_index")
        .and_then(Value::as_u64)
        .map(|index| index as usize)
        .context("Codex output item is missing its index")
}

fn map_terminal_stop_reason(
    status: Option<&str>,
    incomplete_reason: Option<&str>,
) -> Result<&'static str> {
    let status = normalized_codex_status(status);
    match status {
        Some("completed" | "queued" | "in_progress") | None => Ok("stop"),
        Some("incomplete") if incomplete_reason == Some("max_output_tokens") => Ok("length"),
        Some("incomplete") => bail!("{}", codex_incomplete_error(incomplete_reason)),
        Some("failed" | "cancelled") => bail!("An unknown error occurred"),
        Some(other) => bail!("unknown OpenAI Codex response status {other:?}"),
    }
}

fn codex_incomplete_error(reason: Option<&str>) -> String {
    match reason {
        Some(reason) => format!("Response incomplete: {reason}"),
        None => "Response incomplete without a provider reason".to_owned(),
    }
}

fn normalized_codex_status(status: Option<&str>) -> Option<&str> {
    match status {
        Some("completed" | "incomplete" | "failed" | "cancelled" | "queued" | "in_progress") => {
            status
        }
        _ => None,
    }
}

fn codex_responses_usage(value: &Value) -> Option<crate::runtime::ProviderUsage> {
    if !value.is_object() {
        return None;
    }
    let input_tokens = value
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let output_tokens = value
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let details = value.get("input_tokens_details");
    let cache_read_tokens = details
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let cache_write_tokens = details
        .and_then(|details| details.get("cache_write_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_default();
    Some(crate::runtime::ProviderUsage {
        input_tokens: input_tokens
            .saturating_sub(cache_read_tokens)
            .saturating_sub(cache_write_tokens),
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cost: None,
        cache_write_1h_tokens: None,
        reasoning_tokens: Some(
            value
                .get("output_tokens_details")
                .and_then(|details| details.get("reasoning_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or_default(),
        ),
        total_tokens: value
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
    })
}

fn codex_merge_partial_tool_call(
    partial: &mut CodexPartialToolCall,
    item: &Value,
    grammar_tool_input_properties: &BTreeMap<String, String>,
) -> Result<()> {
    if let Some(value) = item.get("call_id").and_then(Value::as_str) {
        partial.call_id = value.to_owned();
    }
    if let Some(value) = item.get("id").and_then(Value::as_str) {
        partial.item_id = value.to_owned();
    }
    if let Some(value) = item.get("name").and_then(Value::as_str) {
        partial.name = value.to_owned();
    }
    match item.get("type").and_then(Value::as_str) {
        Some("custom_tool_call") => {
            partial.is_custom = true;
            if partial.grammar_input.is_none() {
                let input_property = grammar_tool_input_properties
                    .get(&partial.name)
                    .map(String::as_str)
                    .unwrap_or("input");
                let initial_input = match item.get("input") {
                    Some(Value::String(input)) => input.as_str(),
                    Some(Value::Null) | None => "",
                    Some(other) => {
                        bail!("Codex Responses custom tool input must be a string, got {other}")
                    }
                };
                let mut buffer = GrammarToolInputBuffer::default();
                if let Some(json_delta) = append_grammar_tool_input_json_delta(
                    &mut buffer,
                    input_property,
                    initial_input,
                )? {
                    partial.arguments.push_str(&json_delta);
                }
                partial.grammar_input = Some(buffer);
            }
        }
        Some("function_call") => {
            if let Some(value) = item.get("arguments").and_then(Value::as_str)
                && !value.is_empty()
            {
                partial.arguments = value.to_owned();
            }
        }
        _ => {}
    }
    Ok(())
}

fn response_tool_call(
    item: &Value,
    partial: Option<&CodexPartialToolCall>,
    grammar_tool_input_properties: &BTreeMap<String, String>,
) -> Result<ToolCall> {
    let is_custom = item.get("type").and_then(Value::as_str) == Some("custom_tool_call")
        || partial.is_some_and(|partial| partial.is_custom);
    let call_id = item
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|call_id| !call_id.is_empty())
        .or_else(|| {
            partial
                .map(|partial| partial.call_id.as_str())
                .filter(|id| !id.is_empty())
        })
        .with_context(|| {
            if is_custom {
                "Codex custom tool call is missing call_id"
            } else {
                "Codex function call is missing call_id"
            }
        })?;
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            partial
                .map(|partial| partial.name.as_str())
                .filter(|name| !name.is_empty())
        })
        .with_context(|| {
            if is_custom {
                "Codex custom tool call is missing name"
            } else {
                "Codex function call is missing name"
            }
        })?;
    if is_custom {
        let input_property = grammar_tool_input_properties
            .get(name)
            .map(String::as_str)
            .unwrap_or("input");
        let final_input = match item.get("input") {
            Some(Value::String(input)) => Some(input.as_str()),
            Some(Value::Null) | None => None,
            Some(other) => bail!("Codex Responses custom tool input must be a string, got {other}"),
        };
        let mut buffer = partial
            .and_then(|partial| partial.grammar_input.clone())
            .unwrap_or_default();
        let mut serialized_arguments = partial
            .map(|partial| partial.arguments.clone())
            .unwrap_or_default();
        if let Some(json_delta) =
            close_grammar_tool_input_json(&mut buffer, input_property, final_input)?
        {
            serialized_arguments.push_str(&json_delta);
        }
        let (input, arguments_error) = if serialized_arguments.is_empty() {
            (json!({(input_property): buffer.input()}), None)
        } else {
            parse_tool_call_arguments(&serialized_arguments)
        };
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .or_else(|| {
                partial
                    .map(|partial| partial.item_id.as_str())
                    .filter(|id| !id.is_empty())
            });
        let id = item_id.map_or_else(
            || call_id.to_owned(),
            |item_id| format!("{call_id}|{item_id}"),
        );
        return Ok(ToolCall {
            id,
            name: name.to_owned(),
            input,
            arguments_error,
        });
    }
    let arguments = item
        .get("arguments")
        .filter(|arguments| !arguments.is_null());
    let (input, arguments_error) = match arguments {
        Some(Value::String(arguments)) if !arguments.trim().is_empty() => {
            parse_tool_call_arguments(arguments)
        }
        Some(Value::Object(_) | Value::Array(_))
        | Some(Value::Bool(_))
        | Some(Value::Number(_)) => {
            normalize_tool_call_arguments(arguments.expect("matched Some").clone())
        }
        Some(Value::String(_)) | Some(Value::Null) | None => {
            if let Some(arguments) = partial.map(|partial| partial.arguments.as_str())
                && !arguments.trim().is_empty()
            {
                parse_tool_call_arguments(arguments)
            } else {
                (json!({}), None)
            }
        }
    };
    let id = match item.get("id").and_then(Value::as_str) {
        Some(item_id) if !item_id.is_empty() => format!("{call_id}|{item_id}"),
        _ => call_id.to_owned(),
    };
    Ok(ToolCall {
        id,
        name: name.to_owned(),
        input,
        arguments_error,
    })
}

fn response_message_text(item: &Value) -> String {
    item.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| {
            let content = if block.get("type").and_then(Value::as_str) == Some("output_text") {
                block.get("text")
            } else {
                block.get("refusal")
            };
            content.and_then(Value::as_str)
        })
        .collect::<Vec<_>>()
        .join("")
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
    use serde_json::json;

    use super::*;
    use crate::runtime::{
        AssistantStreamEvent, ProviderHttpRequest, ProviderHttpResponse, ProviderResponse,
        ProviderResponseBody, ProviderTransport,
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
                replay: Some(replay),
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

            let input = codex_input(&messages, &BTreeMap::new(), model, false, None).unwrap();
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
        for (base_url, model, lite) in [
            (DEFAULT_CODEX_BASE_URL, "gpt-6.2-sol", true),
            (DEFAULT_CODEX_BASE_URL, "gpt-5.5", false),
            ("https://example.test/backend-api", "gpt-6.2-sol", false),
        ] {
            let provider = OpenAiCodexResponsesProvider {
                client: Client::new(),
                model: model.into(),
                base_url: Some(base_url.into()),
                api_key: account_token(),
                model_headers: HeaderMap::new(),
                supports_reasoning: true,
                thinking_level_map: None,
                model_record: crate::runtime::model_catalog::find_model("openai-codex", model),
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
            let state = provider.shared_websocket_state(
                &provider.api_key,
                "account-1",
                options.session_id.as_deref(),
            );
            state.lock().await.socket = Some(socket);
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
            cache_retention: Some(CacheRetention::Short),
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
            let provider = make_provider();
            let options = ProviderRequestOptions {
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
                assert_eq!(request_json(request)["service_tier"], expected);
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
        let definitions = codex_tool_definitions(&builtins, true, true).expect("built-in tools");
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
