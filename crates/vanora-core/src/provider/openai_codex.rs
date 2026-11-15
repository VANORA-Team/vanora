//! OpenAI Codex's ChatGPT-hosted Responses API adapter.
//!
//! Codex does not use the public OpenAI `/v1/responses` endpoint. It requires
//! the ChatGPT backend route, a bearer token containing the ChatGPT account
//! claim, and Codex-specific request headers.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    error::Error as StdError,
    fmt,
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Url, header::HeaderMap};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    net::TcpStream,
    sync::Mutex,
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{
        Message as WebSocketMessage,
        client::IntoClientRequest,
        http::{HeaderName, HeaderValue},
    },
};

use crate::{
    CacheRetention, ProviderRequestOptions, ThinkingLevel, ToolChoice,
    model::{Completion, Message, ToolCall, ToolSpec},
};

use super::{check_response, openai_responses_usage, stream_sse};

const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api";
const JWT_AUTH_CLAIM: &str = "https://api.openai.com/auth";
const CODEX_WEBSOCKET_BETA: &str = "responses_websockets=2026-02-06";
const CODEX_PREVIOUS_RESPONSE_NOT_FOUND: &str = "previous_response_not_found";
const CODEX_WEBSOCKET_CONNECTION_LIMIT: &str = "websocket_connection_limit_reached";
const WEBSOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const WEBSOCKET_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const WEBSOCKET_MAX_AGE: Duration = Duration::from_secs(55 * 60);
const WEBSOCKET_CACHE_RETENTION: Duration = Duration::from_secs(5 * 60);

type CodexWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct CodexContinuation {
    request_body: Value,
    response_id: String,
    response_items: Vec<Value>,
}

#[derive(Default)]
struct CodexWebSocketState {
    session_id: String,
    socket: Option<CodexWebSocket>,
    connected_at: Option<Instant>,
    last_used_at: Option<Instant>,
    continuation: Option<CodexContinuation>,
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct CodexWebSocketCacheKey {
    provider_key: usize,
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
        match self.code.as_deref() {
            Some(code) => write!(formatter, "OpenAI Codex error ({code}): {}", self.message),
            None => write!(formatter, "OpenAI Codex error: {}", self.message),
        }
    }
}

impl StdError for CodexApiError {}

struct WebSocketFailure {
    error: anyhow::Error,
    saw_event: bool,
    retry_with_full_context: bool,
}

static CODEX_SESSION_STATES: OnceLock<
    StdMutex<HashMap<CodexWebSocketCacheKey, Arc<Mutex<CodexWebSocketState>>>>,
> = OnceLock::new();
static NEXT_CODEX_SESSION_ID: AtomicU64 = AtomicU64::new(1);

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
}

impl OpenAiCodexResponsesProvider {
    pub(crate) async fn complete<F>(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut F,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
    {
        let api_key = options
            .api_key
            .as_ref()
            .map(|api_key| api_key.expose_secret())
            .unwrap_or(&self.api_key);
        if api_key.trim().is_empty() {
            bail!("OpenAI Codex requires an explicit ChatGPT access token");
        }
        // The per-call credential must still identify a ChatGPT account. A
        // generic OpenAI API key is not valid for the Codex backend.
        let account_id = extract_account_id(api_key)?;
        let input = codex_input(messages)?;
        let tool_definitions = tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                    "strict": null
                })
            })
            .collect::<Vec<_>>();

        let endpoint = codex_endpoint(self.base_url.as_deref())?;
        let prompt_cache_key = codex_prompt_cache_key(options);
        let mut request_body = json!({
            "model": self.model,
            "store": false,
            "stream": true,
            "instructions": if system.is_empty() { "You are a helpful assistant." } else { system },
            "input": input,
            "text": {"verbosity": "low"},
            "include": ["reasoning.encrypted_content"],
            "tool_choice": "auto",
            "parallel_tool_calls": true
        });
        if let Some(prompt_cache_key) = prompt_cache_key.as_deref() {
            request_body["prompt_cache_key"] = json!(prompt_cache_key);
        }
        if !tool_definitions.is_empty() {
            request_body["tools"] = json!(tool_definitions);
        }
        apply_codex_generation_options(
            &mut request_body,
            !tool_definitions.is_empty(),
            self.supports_reasoning,
            self.thinking_level_map.as_ref(),
            options,
        )?;

        self.complete_websocket_or_sse(
            endpoint,
            request_body,
            api_key,
            &account_id,
            prompt_cache_key.as_deref(),
            prompt_cache_key.is_some(),
            messages.len(),
            &self.model_headers,
            on_text,
        )
        .await
    }

    async fn complete_websocket_or_sse<F>(
        &self,
        endpoint: Url,
        request_body: Value,
        api_key: &str,
        account_id: &str,
        session_id: Option<&str>,
        allow_continuation: bool,
        assistant_message_index: usize,
        model_headers: &HeaderMap,
        on_text: &mut F,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
    {
        for attempt in 0..2 {
            match self
                .complete_websocket(
                    &endpoint,
                    &request_body,
                    api_key,
                    account_id,
                    session_id,
                    allow_continuation,
                    assistant_message_index,
                    model_headers,
                    on_text,
                )
                .await
            {
                Ok(completion) => return Ok(completion),
                Err(failure) if failure.retry_with_full_context && attempt == 0 => continue,
                Err(failure) if !failure.saw_event => {
                    return self
                        .complete_sse(
                            &endpoint,
                            &request_body,
                            api_key,
                            account_id,
                            session_id,
                            on_text,
                        )
                        .await;
                }
                Err(failure) => return Err(failure.error),
            }
        }
        self.complete_sse(
            &endpoint,
            &request_body,
            api_key,
            account_id,
            session_id,
            on_text,
        )
        .await
    }

    async fn complete_websocket<F>(
        &self,
        endpoint: &Url,
        full_body: &Value,
        api_key: &str,
        account_id: &str,
        session_id: Option<&str>,
        allow_continuation: bool,
        assistant_message_index: usize,
        model_headers: &HeaderMap,
        on_text: &mut F,
    ) -> std::result::Result<Completion, WebSocketFailure>
    where
        F: FnMut(&str) -> Result<()>,
    {
        let shared_state = self.shared_websocket_state(api_key, account_id, session_id);
        let mut state = shared_state.lock().await;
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
            match connect_codex_websocket(
                endpoint,
                api_key,
                account_id,
                &state.session_id,
                model_headers,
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
                        retry_with_full_context: false,
                    });
                }
            }
        }

        let request_body = state
            .continuation
            .as_ref()
            .filter(|_| allow_continuation)
            .and_then(|continuation| cached_websocket_body(full_body, continuation))
            .unwrap_or_else(|| full_body.clone());
        let mut frame = request_body;
        frame["type"] = json!("response.create");
        let Some(socket) = state.socket.as_mut() else {
            return Err(WebSocketFailure {
                error: anyhow::anyhow!("Codex WebSocket connection disappeared"),
                saw_event: false,
                retry_with_full_context: false,
            });
        };
        if let Err(error) = socket.send(WebSocketMessage::text(frame.to_string())).await {
            clear_websocket_session(&mut state);
            return Err(WebSocketFailure {
                error: anyhow::Error::new(error).context("send OpenAI Codex WebSocket request"),
                saw_event: false,
                retry_with_full_context: false,
            });
        }

        let mut accumulator = CodexStreamAccumulator::default();
        let mut saw_event = false;
        loop {
            let next = match state.socket.as_mut() {
                Some(socket) => socket.next().await,
                None => None,
            };
            let message = match next {
                Some(Ok(message)) => message,
                Some(Err(error)) => {
                    clear_websocket_session(&mut state);
                    return Err(WebSocketFailure {
                        error: anyhow::Error::new(error)
                            .context("read OpenAI Codex WebSocket stream"),
                        saw_event,
                        retry_with_full_context: false,
                    });
                }
                None => {
                    clear_websocket_session(&mut state);
                    return Err(WebSocketFailure {
                        error: anyhow::anyhow!(
                            "OpenAI Codex WebSocket closed before response.completed"
                        ),
                        saw_event,
                        retry_with_full_context: false,
                    });
                }
            };
            let event_text = match message {
                WebSocketMessage::Text(text) => Some(text.to_string()),
                WebSocketMessage::Binary(bytes) => Some(
                    String::from_utf8(bytes.to_vec())
                        .context("decode OpenAI Codex WebSocket binary event")
                        .map_err(|error| WebSocketFailure {
                            error,
                            saw_event,
                            retry_with_full_context: false,
                        })?,
                ),
                WebSocketMessage::Ping(payload) => {
                    if let Some(socket) = state.socket.as_mut() {
                        if let Err(error) = socket.send(WebSocketMessage::Pong(payload)).await {
                            clear_websocket_session(&mut state);
                            return Err(WebSocketFailure {
                                error: anyhow::Error::new(error)
                                    .context("reply to OpenAI Codex WebSocket ping"),
                                saw_event,
                                retry_with_full_context: false,
                            });
                        }
                    }
                    continue;
                }
                WebSocketMessage::Pong(_) | WebSocketMessage::Frame(_) => continue,
                WebSocketMessage::Close(frame) => {
                    clear_websocket_session(&mut state);
                    return Err(WebSocketFailure {
                        error: anyhow::anyhow!(
                            "OpenAI Codex WebSocket closed{}",
                            frame
                                .map(|frame| format!(
                                    " ({}: {})",
                                    u16::from(frame.code),
                                    frame.reason
                                ))
                                .unwrap_or_default()
                        ),
                        saw_event,
                        retry_with_full_context: false,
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
                    saw_event = true;
                    clear_websocket_session(&mut state);
                    return Err(WebSocketFailure {
                        error: error.context("parse OpenAI Codex WebSocket event"),
                        saw_event,
                        retry_with_full_context: false,
                    });
                }
            };
            if let Some(error) = codex_api_error(&payload) {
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
                if !retry_connection_limit {
                    // Other API errors are non-transport errors in Pi and must not
                    // be converted to an SSE fallback, even before a yielded event.
                    saw_event = true;
                }
                let error = anyhow::Error::new(error);
                clear_websocket_session(&mut state);
                return Err(WebSocketFailure {
                    error,
                    saw_event,
                    retry_with_full_context,
                });
            }
            // Pi skips JSON objects without a string `type` without starting the
            // output stream. Typed events, including unknown event types, do start it.
            saw_event |= payload.get("type").and_then(Value::as_str).is_some();
            if let Err(error) = accumulator.consume(payload, on_text) {
                clear_websocket_session(&mut state);
                return Err(WebSocketFailure {
                    error,
                    saw_event,
                    retry_with_full_context: false,
                });
            }
            if accumulator.saw_terminal_response {
                break;
            }
        }

        let completion = match accumulator.finish() {
            Ok(completion) => completion,
            Err(error) => {
                clear_websocket_session(&mut state);
                return Err(WebSocketFailure {
                    error,
                    saw_event,
                    retry_with_full_context: false,
                });
            }
        };
        let response_items = assistant_response_items(&completion, assistant_message_index);
        state.continuation = if allow_continuation {
            completion
                .response_id
                .as_ref()
                .map(|response_id| CodexContinuation {
                    request_body: full_body.clone(),
                    response_id: response_id.clone(),
                    response_items,
                })
        } else {
            None
        };
        state.last_used_at = Some(Instant::now());
        schedule_websocket_expiry(Arc::downgrade(&shared_state));
        Ok(completion)
    }

    async fn complete_sse<F>(
        &self,
        endpoint: &Url,
        request_body: &Value,
        api_key: &str,
        account_id: &str,
        session_id: Option<&str>,
        on_text: &mut F,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
    {
        let response = self
            .client
            .post(endpoint.clone())
            .bearer_auth(api_key)
            .header("chatgpt-account-id", account_id)
            .header("originator", "pi")
            .header("OpenAI-Beta", "responses=experimental")
            .header("accept", "text/event-stream")
            .header("content-type", "application/json")
            .json(request_body);
        let request = if let Some(session_id) = session_id {
            response
                .header("session-id", session_id)
                .header("x-client-request-id", session_id)
        } else {
            response
        };
        let response = request
            .send()
            .await
            .context("send OpenAI Codex Responses SSE request")?;
        let response = check_response(response).await?;
        let mut accumulator = CodexStreamAccumulator::default();
        stream_sse(response, |event| {
            if event == "[DONE]" {
                return Ok(());
            }
            let payload: Value =
                serde_json::from_str(event).context("parse OpenAI Codex Responses stream event")?;
            if let Some(error) = codex_api_error(&payload) {
                return Err(anyhow::Error::new(error));
            }
            accumulator.consume(payload, on_text)
        })
        .await?;
        accumulator.finish()
    }

    fn shared_websocket_state(
        &self,
        api_key: &str,
        account_id: &str,
        session_id: Option<&str>,
    ) -> Arc<Mutex<CodexWebSocketState>> {
        let key = CodexWebSocketCacheKey {
            provider_key: self.api_key.as_ptr() as usize,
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

impl Drop for OpenAiCodexResponsesProvider {
    fn drop(&mut self) {
        let provider_key = self.api_key.as_ptr() as usize;
        if let Some(states) = CODEX_SESSION_STATES.get() {
            states
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .retain(|key, _| key.provider_key != provider_key);
        }
    }
}

fn codex_prompt_cache_key(options: &ProviderRequestOptions) -> Option<String> {
    if options.cache_retention == Some(CacheRetention::None) {
        return None;
    }
    options
        .session_id
        .as_deref()
        .map(|session_id| session_id.chars().take(64).collect())
}

fn apply_codex_generation_options(
    request_body: &mut Value,
    has_tools: bool,
    supports_reasoning: bool,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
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
            ToolChoice::Required => json!("required"),
            ToolChoice::Function { name } => {
                bail!("OpenAI Codex does not support named function tool choice ({name})")
            }
        };
    }
    if matches!(&options.tool_choice, Some(ToolChoice::Required)) && !has_tools {
        bail!("OpenAI Codex cannot require a tool when no tools are available");
    }

    if let Some(requested) = options.reasoning {
        if let Some(effort) =
            clamp_codex_reasoning(requested, supports_reasoning, thinking_level_map)
        {
            request_body["reasoning"] = json!({ "effort": effort, "summary": "auto" });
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
    text_delta_indexes: BTreeSet<usize>,
    text_callback_indexes: BTreeSet<usize>,
    calls: BTreeMap<usize, ToolCall>,
    saw_terminal_response: bool,
    usage: Option<crate::ProviderUsage>,
    stop_reason: Option<String>,
    response_id: Option<String>,
}

impl CodexStreamAccumulator {
    fn consume<F>(&mut self, payload: Value, on_text: &mut F) -> Result<()>
    where
        F: FnMut(&str) -> Result<()>,
    {
        match payload.get("type").and_then(Value::as_str) {
            Some("response.created") => {
                self.response_id = payload
                    .get("response")
                    .and_then(|response| response.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            Some("response.output_text.delta") | Some("response.refusal.delta") => {
                if let Some(delta) = payload.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        let index = output_index(&payload)?;
                        self.text_by_index.entry(index).or_default().push_str(delta);
                        self.text_delta_indexes.insert(index);
                        on_text(delta)?;
                    }
                }
            }
            Some("response.output_item.done") => {
                let index = output_index(&payload)?;
                if let Some(item) = payload.get("item") {
                    match item.get("type").and_then(Value::as_str) {
                        Some("function_call") => {
                            self.calls.insert(index, response_tool_call(item)?);
                        }
                        Some("message") => {
                            let final_text = response_message_text(item);
                            if !self.text_delta_indexes.contains(&index)
                                && self.text_callback_indexes.insert(index)
                                && !final_text.is_empty()
                            {
                                on_text(&final_text)?;
                            }
                            self.text_by_index.insert(index, final_text);
                        }
                        _ => {}
                    }
                }
            }
            Some("response.done") | Some("response.completed") | Some("response.incomplete") => {
                let response = payload
                    .get("response")
                    .context("Codex terminal event is missing its response")?;
                validate_terminal_response(&payload, response)?;
                if let Some(output) = response.get("output").and_then(Value::as_array) {
                    for (index, item) in output.iter().enumerate() {
                        match item.get("type").and_then(Value::as_str) {
                            Some("function_call") => {
                                self.calls.insert(index, response_tool_call(item)?);
                            }
                            Some("message") => {
                                let final_text = response_message_text(item);
                                if !self.text_delta_indexes.contains(&index)
                                    && self.text_callback_indexes.insert(index)
                                    && !final_text.is_empty()
                                {
                                    on_text(&final_text)?;
                                }
                                self.text_by_index.insert(index, final_text);
                            }
                            _ => {}
                        }
                    }
                }
                self.usage = response.get("usage").and_then(codex_responses_usage);
                let status = response.get("status").and_then(Value::as_str);
                let incomplete_reason = response
                    .get("incomplete_details")
                    .and_then(|details| details.get("reason"))
                    .and_then(Value::as_str);
                let mapped_reason = map_terminal_stop_reason(status, incomplete_reason)?;
                self.stop_reason = Some(if mapped_reason == "stop" && !self.calls.is_empty() {
                    "toolUse".to_owned()
                } else {
                    mapped_reason.to_owned()
                });
                if let Some(id) = response.get("id").and_then(Value::as_str) {
                    self.response_id = Some(id.to_owned());
                }
                self.saw_terminal_response = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self) -> Result<Completion> {
        if !self.saw_terminal_response {
            bail!("OpenAI Codex Responses stream ended before a terminal response event");
        }
        Ok(Completion {
            text: self.text_by_index.into_values().collect(),
            tool_calls: self.calls.into_values().collect(),
            usage: self.usage,
            stop_reason: self.stop_reason,
            response_id: self.response_id,
        })
    }
}

fn codex_api_error(payload: &Value) -> Option<CodexApiError> {
    let event_type = payload.get("type").and_then(Value::as_str)?;
    let error = match event_type {
        "error" => payload
            .get("error")
            .filter(|value| value.is_object())
            .unwrap_or(payload),
        "response.failed" | "response.cancelled" => payload
            .get("response")
            .unwrap_or(payload)
            .get("error")
            .unwrap_or(payload),
        _ => return None,
    };
    Some(CodexApiError {
        code: payload
            .get("code")
            .and_then(Value::as_str)
            .or_else(|| error.get("code").and_then(Value::as_str))
            .map(str::to_owned),
        message: payload
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| error.get("message").and_then(Value::as_str))
            .map(str::to_owned)
            .unwrap_or_else(|| payload.to_string()),
    })
}

fn cached_websocket_body(full_body: &Value, continuation: &CodexContinuation) -> Option<Value> {
    let mut current_without_input = full_body.clone();
    let current_input = current_without_input
        .as_object_mut()?
        .remove("input")?
        .as_array()?
        .clone();
    let mut prior_without_input = continuation.request_body.clone();
    let prior_input = prior_without_input
        .as_object_mut()?
        .remove("input")?
        .as_array()?
        .clone();
    if current_without_input != prior_without_input {
        return None;
    }

    let mut baseline = prior_input;
    baseline.extend(continuation.response_items.iter().cloned());
    if current_input.len() < baseline.len() || current_input[..baseline.len()] != baseline[..] {
        return None;
    }

    let mut body = full_body.clone();
    body["input"] = json!(current_input[baseline.len()..]);
    body["previous_response_id"] = json!(continuation.response_id);
    Some(body)
}

fn assistant_response_items(completion: &Completion, message_index: usize) -> Vec<Value> {
    let message = Message::Assistant {
        text: completion.text.clone(),
        tool_calls: completion.tool_calls.clone(),
        usage: completion.usage.clone(),
        stop_reason: completion.stop_reason.clone(),
        response_id: completion.response_id.clone(),
    };
    codex_input_message(message_index, &message).unwrap_or_default()
}

fn clear_websocket_session(state: &mut CodexWebSocketState) {
    state.socket = None;
    state.connected_at = None;
    state.last_used_at = None;
    state.continuation = None;
}

fn next_codex_session_id() -> String {
    let serial = NEXT_CODEX_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    format!("vanora-{}-{serial}", std::process::id())
}

fn schedule_websocket_expiry(state: std::sync::Weak<Mutex<CodexWebSocketState>>) {
    tokio::spawn(async move {
        sleep(WEBSOCKET_CACHE_RETENTION).await;
        let Some(state) = state.upgrade() else {
            return;
        };
        let mut state = state.lock().await;
        if state
            .last_used_at
            .is_some_and(|last_used| last_used.elapsed() >= WEBSOCKET_CACHE_RETENTION)
        {
            clear_websocket_session(&mut state);
        }
    });
}

async fn connect_codex_websocket(
    endpoint: &Url,
    api_key: &str,
    account_id: &str,
    session_id: &str,
    model_headers: &HeaderMap,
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
    let headers = request.headers_mut();
    for (name, value) in model_headers {
        let name = HeaderName::from_bytes(name.as_str().as_bytes())
            .context("encode Codex model header name")?;
        let value =
            HeaderValue::from_bytes(value.as_bytes()).context("encode Codex model header value")?;
        headers.insert(name, value);
    }
    // Pi removes HTTP-only defaults before building the WebSocket handshake.
    headers.remove("accept");
    headers.remove("content-type");
    headers.remove("openai-beta");
    headers.insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {api_key}"))
            .context("encode Codex WebSocket authorization header")?,
    );
    headers.insert(
        "chatgpt-account-id",
        HeaderValue::from_str(account_id).context("encode Codex account ID header")?,
    );
    headers.insert("originator", HeaderValue::from_static("pi"));
    headers.insert(
        "openai-beta",
        HeaderValue::from_static(CODEX_WEBSOCKET_BETA),
    );
    headers.insert(
        "session-id",
        HeaderValue::from_str(session_id).context("encode Codex session ID header")?,
    );
    headers.insert(
        "x-client-request-id",
        HeaderValue::from_str(session_id).context("encode Codex request ID header")?,
    );

    let (socket, _) = timeout(WEBSOCKET_CONNECT_TIMEOUT, connect_async(request))
        .await
        .map_err(|_| anyhow::anyhow!("Codex WebSocket connection timed out"))?
        .context("connect to OpenAI Codex WebSocket endpoint")?;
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

fn extract_account_id(token: &str) -> Result<String> {
    let mut parts = token.split('.');
    let _header = parts.next().context("Codex token is not a JWT")?;
    let payload = parts.next().context("Codex token is not a JWT")?;
    let _signature = parts.next().context("Codex token is not a JWT")?;
    if parts.next().is_some() {
        bail!("Failed to extract accountId from token");
    }
    let payload = decode_base64_url(payload).context("Failed to extract accountId from token")?;
    let payload: Value = serde_json::from_slice(&payload)
        .context("Failed to parse account claims from Codex token")?;
    payload
        .get(JWT_AUTH_CLAIM)
        .and_then(|claim| claim.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .filter(|account_id| !account_id.is_empty())
        .map(str::to_owned)
        .context("Codex token is missing the ChatGPT account ID claim")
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

fn codex_input(messages: &[Message]) -> Result<Vec<Value>> {
    let mut input = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        input.extend(codex_input_message(message_index, message)?);
    }
    Ok(input)
}

fn codex_input_message(message_index: usize, message: &Message) -> Result<Vec<Value>> {
    let mut input = Vec::new();
    match message {
        Message::User(content) => input.push(json!({
            "role": "user",
            "content": [{"type": "input_text", "text": content}]
        })),
        Message::UserWithImages { text, images } => {
            let mut content = Vec::with_capacity(images.len() + usize::from(!text.is_empty()));
            if !text.is_empty() {
                content.push(json!({"type": "input_text", "text": text}));
            }
            content.extend(images.iter().map(|image| {
                json!({
                    "type": "input_image",
                    "detail": "auto",
                    "image_url": image.data_url()
                })
            }));
            input.push(json!({"role": "user", "content": content}));
        }
        Message::Assistant {
            text, tool_calls, ..
        } => {
            if !text.is_empty() {
                input.push(json!({
                    "type": "message",
                    "id": format!("msg_pi_{message_index}"),
                    "role": "assistant",
                    "status": "completed",
                    "content": [{
                        "type": "output_text",
                        "text": text,
                        "annotations": []
                    }]
                }));
            }
            for call in tool_calls {
                let (call_id, item_id) = split_tool_call_id(&call.id);
                let mut item = json!({
                    "type": "function_call",
                    "call_id": normalize_call_id(call_id),
                    "name": call.name,
                    "arguments": call.input.to_string()
                });
                if let Some(item_id) = item_id {
                    item["id"] = json!(normalize_item_id(item_id));
                }
                input.push(item);
            }
        }
        Message::ToolResult { id, content, .. } => {
            let (call_id, _) = split_tool_call_id(id);
            input.push(json!({
                "type": "function_call_output",
                "call_id": normalize_call_id(call_id),
                "output": content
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

fn normalize_item_id(id: &str) -> String {
    let id = id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .take(64)
        .collect::<String>();
    let id = id.trim_end_matches('_');
    if id.starts_with("fc_") {
        id.to_owned()
    } else {
        format!("fc_{id}").chars().take(64).collect()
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

fn validate_terminal_response(event: &Value, response: &Value) -> Result<()> {
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    let status = response.get("status").and_then(Value::as_str);
    let incomplete_reason = response
        .get("incomplete_details")
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str);

    match status {
        Some("completed" | "queued" | "in_progress") | None => Ok(()),
        Some("incomplete") if incomplete_reason == Some("max_output_tokens") => Ok(()),
        Some("incomplete") => bail!(
            "OpenAI Codex response was incomplete{}",
            incomplete_reason
                .map(|reason| format!(": {reason}"))
                .unwrap_or_default()
        ),
        Some("failed" | "cancelled") => bail!(
            "OpenAI Codex response ended with status {:?}: {}",
            status.unwrap_or_default(),
            response
                .get("error")
                .map(Value::to_string)
                .unwrap_or_else(|| "no error details".to_owned())
        ),
        Some(other) => bail!("unknown OpenAI Codex response status {other:?} in {event_type}"),
    }
}

fn map_terminal_stop_reason(
    status: Option<&str>,
    incomplete_reason: Option<&str>,
) -> Result<&'static str> {
    match status {
        Some("completed" | "queued" | "in_progress") | None => Ok("stop"),
        Some("incomplete") if incomplete_reason == Some("max_output_tokens") => Ok("length"),
        Some("incomplete") => bail!(
            "OpenAI Codex response was incomplete{}",
            incomplete_reason
                .map(|reason| format!(": {reason}"))
                .unwrap_or_default()
        ),
        Some("failed" | "cancelled") => {
            bail!("OpenAI Codex response ended with status {status:?}")
        }
        Some(other) => bail!("unknown OpenAI Codex response status {other:?}"),
    }
}

fn codex_responses_usage(value: &Value) -> Option<crate::ProviderUsage> {
    let mut usage = openai_responses_usage(value)?;
    let input_tokens = value.get("input_tokens")?.as_u64()?;
    let details = value.get("input_tokens_details");
    let cache_read_tokens = details
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_default();
    if let Some(cache_write_tokens) = details
        .and_then(|details| details.get("cache_write_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| {
            details
                .and_then(|details| details.get("cache_creation_tokens"))
                .and_then(Value::as_u64)
        })
    {
        usage.cache_write_tokens = cache_write_tokens;
        usage.input_tokens = input_tokens
            .saturating_sub(cache_read_tokens)
            .saturating_sub(cache_write_tokens);
    }
    Some(usage)
}

fn response_tool_call(item: &Value) -> Result<ToolCall> {
    let call_id = item
        .get("call_id")
        .and_then(Value::as_str)
        .context("Codex function call is missing call_id")?;
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .context("Codex function call is missing name")?;
    let arguments = item
        .get("arguments")
        .context("Codex function call is missing arguments")?;
    let input = match arguments {
        Value::String(arguments) if arguments.trim().is_empty() => json!({}),
        Value::String(arguments) => {
            serde_json::from_str(arguments).context("parse Codex Responses tool arguments")?
        }
        Value::Object(_) | Value::Array(_) => arguments.clone(),
        Value::Null => json!({}),
        other => bail!("unsupported Codex function call arguments: {other}"),
    };
    let id = match item.get("id").and_then(Value::as_str) {
        Some(item_id) if !item_id.is_empty() => {
            format!("{call_id}|{}", normalize_item_id(item_id))
        }
        _ => call_id.to_owned(),
    };
    Ok(ToolCall {
        id,
        name: name.to_owned(),
        input,
    })
}

fn response_message_text(item: &Value) -> String {
    item.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| {
            block
                .get("text")
                .or_else(|| block.get("refusal"))
                .and_then(Value::as_str)
        })
        .collect::<Vec<_>>()
        .join("")
}
