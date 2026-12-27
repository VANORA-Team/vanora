//! Unified Vanora Message protocol client (`POST /v1/vanora/messages` and
//! `POST /v1/vanora/messages/:stream_id/control`).
//!
//! Clients send pure business semantics (context, tools, explicit user choices)
//! and consume unified SSE lifecycle events plus opaque `continuationToken`s.
//! Upstream dialect adaptation, account failover, native/fallback compaction,
//! grammar encoding, and Unix-millisecond persistent clock loops stay on the
//! gateway/pool side.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::{
    Client, Response,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use serde_json::{Map, Value, json};

use crate::runtime::{
    AssistantStreamEvent, CacheRetention, CancellationToken, ConstrainedSampling, ModelSpeed,
    ProviderCallContext, ProviderHttpMethod, ProviderHttpRequest, ProviderHttpResponse,
    ProviderRequestOptions, ProviderResponse, ProviderUsage, ProviderUsageCost, StrictSampling,
    ThinkingLevel, ToolChoice,
    model::{
        Completion, Message, PiAssistantContent, PiAssistantMessageDiagnostic, PiTextContent,
        PiThinkingContent, PiToolCall, ResponsesCompactionOutput, ToolCall, ToolSpec,
        is_server_compaction_item, parse_tool_call_arguments, server_compaction_checkpoint,
    },
    provider::{
        SecretString, ServerCompaction,
        callbacks::{StreamEventCallback, TextCallback},
        http_client::await_streaming_response,
        render_mid_convo_update,
        request::apply_on_payload_hook,
    },
};

const MAX_CACHED_CONTINUATIONS: usize = 64;
const MAX_SSE_BUFFER_BYTES: usize = 16 * 1024 * 1024;

static CONTINUATION_TOKENS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn continuation_store() -> std::sync::MutexGuard<'static, HashMap<String, String>> {
    CONTINUATION_TOKENS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn load_continuation_token(session_id: &str) -> Option<String> {
    continuation_store().get(session_id).cloned()
}

fn store_continuation_token(session_id: &str, token: String) {
    let mut store = continuation_store();
    if store.len() >= MAX_CACHED_CONTINUATIONS
        && !store.contains_key(session_id)
        && let Some(evict) = store.keys().next().cloned()
    {
        store.remove(&evict);
    }
    store.insert(session_id.to_owned(), token);
}

fn clear_continuation_token(session_id: &str) {
    continuation_store().remove(session_id);
}

/// Client speaking the gateway-level Vanora Message protocol.
pub(crate) struct VanoraMessageClient {
    pub client: Client,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub inline_compaction_rejected: AtomicBool,
}

impl VanoraMessageClient {
    /// Vanora's gateway adapts server-side compaction uniformly across all models.
    pub(crate) fn supports_server_compaction(&self) -> bool {
        true
    }

    pub(crate) fn supports_inline_compaction(&self) -> bool {
        !self.inline_compaction_rejected.load(Ordering::Relaxed)
    }

    pub(crate) async fn compact_context(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
    ) -> Result<ServerCompaction> {
        let compaction_options = ProviderRequestOptions {
            responses_compaction: Some(crate::runtime::ResponsesCompactionMode::Explicit),
            temperature: None,
            max_tokens: None,
            sampling_params: None,
            tool_choice: None,
            ..options.clone()
        };
        let completion = self
            .complete_with_stream_events(
                messages,
                system,
                tools,
                &compaction_options,
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            )
            .await?;
        if completion.stop_reason.as_deref() != Some("stop") {
            bail!(
                "Vanora Message compaction failed: {}",
                completion
                    .error_message
                    .as_deref()
                    .unwrap_or("response did not complete")
            );
        }
        let checkpoint = completion
            .responses_compaction
            .context("Vanora Message compaction returned no checkpoint")?;
        let response_id = completion
            .response_id
            .context("Vanora Message compaction returned no response ID")?;
        Ok(ServerCompaction {
            compaction_item: checkpoint.item,
            response_id,
            usage: completion.usage,
        })
    }

    pub(crate) async fn complete_with_stream_events(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        request_options: &ProviderRequestOptions,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        let api_key = request_options
            .api_key
            .as_ref()
            .map(SecretString::expose_secret)
            .unwrap_or(&self.api_key);
        if api_key.is_empty() {
            bail!("No API key provided for provider \"{}\"", self.provider);
        }

        let endpoint = format!("{}/vanora/messages", self.base_url.trim_end_matches('/'));
        let session_id = request_options
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let continuation_token = if request_options.disable_continuation == Some(true) {
            None
        } else {
            session_id.and_then(load_continuation_token)
        };

        let mut request_body = build_request_payload(
            &self.provider,
            &self.model,
            messages,
            system,
            tools,
            request_options,
            continuation_token.as_deref(),
            self.supports_inline_compaction(),
        );
        let call_context = ProviderCallContext {
            provider: self.provider.clone(),
            api: "vanora-message".to_owned(),
            model: self.model.clone(),
        };
        apply_on_payload_hook(
            request_options.on_payload.as_ref(),
            &mut request_body,
            &call_context,
        )
        .await?;

        let headers = build_headers(request_options.headers.as_ref(), api_key)?;
        let timeout = request_options.timeout_ms.map(Duration::from_millis);

        let response = loop {
            let body =
                serde_json::to_vec(&request_body).context("encode Vanora Message request")?;
            let mut response = if let Some(transport) = request_options.http_transport.as_ref() {
                let mut wire_headers = BTreeMap::new();
                for (name, value) in &headers {
                    wire_headers.insert(
                        name.as_str().to_owned(),
                        value
                            .to_str()
                            .with_context(|| format!("invalid Vanora Message header {name}"))?
                            .to_owned(),
                    );
                }
                let send = transport.send(ProviderHttpRequest {
                    method: ProviderHttpMethod::Post,
                    url: endpoint.clone(),
                    headers: wire_headers,
                    body: Some(body),
                    timeout_ms: request_options.timeout_ms,
                });
                let send = async {
                    if let Some(timeout) = timeout {
                        tokio::time::timeout(timeout, send)
                            .await
                            .context("Vanora Message request timed out")?
                    } else {
                        send.await
                    }
                };
                let response = if let Some(signal) = request_options.signal.as_ref() {
                    tokio::select! {
                        biased;
                        response = send => response?,
                        _ = signal.cancelled() => bail!("Vanora Message request was cancelled"),
                    }
                } else {
                    send.await?
                };
                StreamResponse::Injected(response)
            } else {
                let request = self
                    .client
                    .post(&endpoint)
                    .headers(headers.clone())
                    .body(body);
                let send = await_streaming_response(request.send(), timeout, "Vanora Message");
                let response = if let Some(signal) = request_options.signal.as_ref() {
                    tokio::select! {
                        biased;
                        response = send => response,
                        _ = signal.cancelled() => bail!("Vanora Message request was cancelled"),
                    }
                } else {
                    send.await
                };
                StreamResponse::Reqwest(response.map_err(|(error, _)| error)?)
            };

            let response_metadata = response.metadata();
            if (200..300).contains(&response_metadata.status) {
                if let Some(hook) = request_options.on_response.as_ref() {
                    hook(&response_metadata, &call_context).await?;
                }
                break response;
            }
            let body = response
                .read_all_body(request_options.signal.as_ref())
                .await?;
            if matches!(
                request_options.responses_compaction,
                Some(crate::runtime::ResponsesCompactionMode::Inline { .. })
            ) && matches!(response_metadata.status, 400 | 422)
                && body.contains("compaction")
                && request_body
                    .pointer_mut("/options")
                    .and_then(Value::as_object_mut)
                    .and_then(|opts| opts.remove("compaction"))
                    .is_some()
            {
                // A gateway deployment that rejects inline compaction can still handle
                // the request normally once the option is dropped.
                self.inline_compaction_rejected
                    .store(true, Ordering::Relaxed);
                continue;
            }
            if let Some(hook) = request_options.on_response.as_ref() {
                hook(&response_metadata, &call_context).await?;
            }
            if response_metadata.status == 409
                && let Some(sid) = session_id
            {
                clear_continuation_token(sid);
            }
            return Ok(http_error_completion(&response_metadata, &body));
        };

        on_stream_event(AssistantStreamEvent::Start)?;

        let mut state = StreamAccumulator::default();
        let mut reader = VanoraSseReader::new(response);
        while let Some((event_name, raw_data)) =
            reader.next_event(request_options.signal.as_ref()).await?
        {
            if raw_data == "[DONE]" {
                continue;
            }
            let payload: Value =
                serde_json::from_str(&raw_data).context("parse Vanora Message SSE payload")?;
            if let Some(hook) = request_options.on_provider_stream_event.as_ref() {
                hook(&payload, &call_context).await?;
            }
            let kind = event_name
                .as_deref()
                .filter(|name| !name.is_empty())
                .or_else(|| payload.get("type").and_then(Value::as_str))
                .unwrap_or_default();

            state.handle_event(kind, &payload, session_id, on_text, on_stream_event)?;
            if state.terminal {
                break;
            }
        }

        if !state.terminal {
            bail!("Vanora Message stream ended without a terminal done or error event");
        }
        Ok(state.into_completion())
    }
}

/// Sends a mid-turn control action (`steer`, `interrupt`, or `resume`) to an
/// active Vanora Message stream.
#[allow(dead_code)]
pub(crate) async fn send_stream_control(
    client: &Client,
    base_url: &str,
    api_key: &str,
    stream_id: &str,
    action: &str,
    messages: Option<Value>,
) -> Result<()> {
    let url = format!(
        "{}/vanora/messages/{}/control",
        base_url.trim_end_matches('/'),
        stream_id.trim()
    );
    let mut payload = json!({ "action": action });
    if let Some(messages) = messages {
        payload["messages"] = messages;
    }
    let response = client
        .post(&url)
        .bearer_auth(api_key)
        .json(&payload)
        .send()
        .await
        .with_context(|| format!("send Vanora Message control action {action:?}"))?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        bail!("Vanora Message control returned {status}: {body}");
    }
    Ok(())
}

fn build_headers(
    custom_headers: Option<&crate::runtime::ProviderHeaders>,
    api_key: &str,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    let auth_value = HeaderValue::from_str(&format!("Bearer {api_key}"))
        .context("invalid Vanora Message bearer credential")?;
    headers.insert(AUTHORIZATION, auth_value);
    if let Some(extra) = custom_headers {
        for (name, value) in extra {
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid header name {name:?}"))?;
            if let Some(val) = value {
                let header_value = HeaderValue::from_str(val)
                    .with_context(|| format!("invalid header value for {name:?}"))?;
                headers.insert(header_name, header_value);
            } else {
                headers.remove(header_name);
            }
        }
    }
    Ok(headers)
}

#[allow(clippy::too_many_arguments)]
fn build_request_payload(
    provider_id: &str,
    model: &str,
    messages: &[Message],
    system: &str,
    tools: &[ToolSpec],
    options: &ProviderRequestOptions,
    continuation_token: Option<&str>,
    supports_inline_compaction: bool,
) -> Value {
    let mut system_blocks = Vec::new();
    if !system.trim().is_empty() {
        system_blocks.push(json!({ "type": "text", "text": system }));
    }
    if let Some(updates) = options.mid_convo.as_deref() {
        for update in updates {
            let rendered = render_mid_convo_update(update);
            if !rendered.trim().is_empty() {
                system_blocks.push(json!({ "type": "text", "text": rendered }));
            }
        }
    }

    let mut compaction_checkpoint: Option<Value> = None;
    let mut semantic_messages = Vec::with_capacity(messages.len());
    for message in messages {
        let materialized;
        let message = match message {
            Message::Archived(archived) => {
                // Archived compaction checkpoints must be materialized before
                // `server_compaction_checkpoint` can recognize them.
                let should_load = archived.has_flag(
                    crate::runtime::storage::transcript::index::msg_flags::IS_LOCAL_CHECKPOINT
                        | crate::runtime::storage::transcript::index::msg_flags::IS_SERVER_CHECKPOINT,
                );
                if should_load && let Ok(loaded) = archived.load_message() {
                    materialized = loaded;
                    &materialized
                } else {
                    continue;
                }
            }
            other => other,
        };
        if let Some(checkpoint) = server_compaction_checkpoint(message) {
            if checkpoint.provider == provider_id
                && checkpoint.api == "vanora-message"
                && checkpoint.model == model
                && let Some(wire) = decode_vanora_checkpoint_wire(&checkpoint.compaction_item)
            {
                compaction_checkpoint = Some(wire);
            }
            continue;
        }
        if let Some(semantic) = message_to_semantic(message) {
            semantic_messages.push(semantic);
        }
    }
    let semantic_tools = tools.iter().map(tool_to_semantic).collect::<Vec<_>>();

    let mut context = Map::new();
    if !system_blocks.is_empty() {
        context.insert("system".to_owned(), Value::Array(system_blocks));
    }
    if let Some(checkpoint) = compaction_checkpoint {
        context.insert("compactionCheckpoint".to_owned(), checkpoint);
    }
    context.insert("messages".to_owned(), Value::Array(semantic_messages));
    if !semantic_tools.is_empty() {
        context.insert("tools".to_owned(), Value::Array(semantic_tools));
    }

    let mut opts = Map::new();
    if let Some(max_tokens) = options.max_tokens {
        opts.insert("maxTokens".to_owned(), json!(max_tokens));
    }
    if let Some(temperature) = options.temperature {
        opts.insert("temperature".to_owned(), json!(temperature));
    }
    if let Some(reasoning) = options.reasoning {
        opts.insert(
            "reasoning".to_owned(),
            Value::String(thinking_level_wire(reasoning).to_owned()),
        );
    }
    let is_fast = options.model_speed == Some(ModelSpeed::Fast)
        || options
            .service_tier
            .as_deref()
            .is_some_and(|tier| tier.eq_ignore_ascii_case("priority"));
    if is_fast {
        opts.insert("speed".to_owned(), Value::String("fast".to_owned()));
    }
    if let Some(tool_choice) = &options.tool_choice {
        let choice_val = match tool_choice {
            ToolChoice::Auto => json!("auto"),
            ToolChoice::None => json!("none"),
            ToolChoice::Any | ToolChoice::Required => json!("required"),
            ToolChoice::Function { name } => json!({ "type": "function", "name": name }),
        };
        opts.insert("toolChoice".to_owned(), choice_val);
    }
    if options.cache_retention == Some(CacheRetention::Long) {
        opts.insert(
            "promptCacheRetention".to_owned(),
            Value::String("24h".to_owned()),
        );
    }
    if let Some(session_id) = options
        .session_id
        .as_deref()
        .or(options.prompt_cache_key.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        opts.insert("sessionId".to_owned(), Value::String(session_id.to_owned()));
    }
    if let Some(token) = continuation_token {
        opts.insert(
            "continuationToken".to_owned(),
            Value::String(token.to_owned()),
        );
    }
    match options.responses_compaction {
        Some(crate::runtime::ResponsesCompactionMode::Inline { threshold })
            if supports_inline_compaction =>
        {
            opts.insert(
                "compaction".to_owned(),
                json!({ "enabled": true, "mode": "inline", "triggerTokens": threshold }),
            );
        }
        Some(crate::runtime::ResponsesCompactionMode::Explicit) => {
            opts.insert(
                "compaction".to_owned(),
                json!({ "enabled": true, "mode": "explicit" }),
            );
        }
        _ => {}
    }

    json!({
        "model": model,
        "context": Value::Object(context),
        "options": Value::Object(opts),
    })
}

fn encode_vanora_checkpoint_item(raw: &Value) -> Option<Value> {
    let mut obj = raw.as_object()?.clone();
    if obj.get("type").and_then(Value::as_str) == Some("compaction")
        && obj
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    {
        let mut wrapped = Map::new();
        wrapped.insert(
            "type".to_owned(),
            Value::String("vanora_checkpoint".to_owned()),
        );
        wrapped.insert("opaquePayload".to_owned(), Value::Object(obj));
        return Some(Value::Object(wrapped));
    }
    obj.insert(
        "type".to_owned(),
        Value::String("vanora_checkpoint".to_owned()),
    );
    let item = Value::Object(obj);
    is_server_compaction_item(&item).then_some(item)
}

fn decode_vanora_checkpoint_wire(item: &Value) -> Option<Value> {
    let mut obj = item.as_object()?.clone();
    obj.remove("type");
    (!obj.is_empty()).then_some(Value::Object(obj))
}

fn thinking_level_wire(level: ThinkingLevel) -> &'static str {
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

fn message_to_semantic(message: &Message) -> Option<Value> {
    if let Message::Archived(archived) = message {
        return archived
            .load_message()
            .ok()
            .and_then(|loaded| message_to_semantic(&loaded));
    }
    match message {
        Message::User(text) | Message::UserAt { text, .. } => Some(json!({
            "role": "user",
            "content": [{ "type": "text", "text": text }],
        })),
        Message::UserWithImages { text, images, .. } => {
            let mut content = Vec::with_capacity(images.len() + 1);
            if !text.is_empty() {
                content.push(json!({ "type": "text", "text": text }));
            }
            for image in images {
                content.push(json!({
                    "type": "image",
                    "mediaType": image.mime_type,
                    "data": image.data,
                }));
            }
            Some(json!({ "role": "user", "content": content }))
        }
        Message::Developer { text, .. } | Message::Notification { text, .. } => Some(json!({
            "role": "user",
            "content": [{ "type": "text", "text": text }],
        })),
        Message::Assistant {
            text,
            tool_calls,
            replay,
            ..
        } => {
            let mut content = Vec::new();
            if let Some(replay_msg) = replay
                && !replay_msg.content.is_empty()
            {
                for block in &replay_msg.content {
                    match block {
                        PiAssistantContent::Text(t) => {
                            content.push(json!({ "type": "text", "text": t.text }));
                        }
                        PiAssistantContent::Thinking(th) => {
                            content.push(json!({
                                "type": "thinking",
                                "summary": th.thinking,
                            }));
                        }
                        PiAssistantContent::ToolCall(tc) => {
                            let args = serde_json::to_string(&tc.arguments)
                                .unwrap_or_else(|_| "{}".to_owned());
                            content.push(json!({
                                "type": "tool_call",
                                "id": tc.id,
                                "name": tc.name,
                                "arguments": args,
                            }));
                        }
                    }
                }
            } else {
                if !text.is_empty() {
                    content.push(json!({ "type": "text", "text": text }));
                }
                for tc in tool_calls {
                    let args = serde_json::to_string(&tc.input).unwrap_or_else(|_| "{}".to_owned());
                    content.push(json!({
                        "type": "tool_call",
                        "id": tc.id,
                        "name": tc.name,
                        "arguments": args,
                    }));
                }
            }
            (!content.is_empty()).then(|| json!({ "role": "assistant", "content": content }))
        }
        Message::ToolResult {
            id,
            content,
            is_error,
            ..
        } => Some(json!({
            "role": "tool_result",
            "toolCallId": id,
            "isError": is_error,
            "content": [{ "type": "text", "text": content }],
        })),
        Message::Archived(_) => None,
    }
}

fn tool_to_semantic(tool: &ToolSpec) -> Value {
    let mut obj = Map::new();
    obj.insert("name".to_owned(), Value::String(tool.name.clone()));
    if !tool.description.is_empty() {
        obj.insert(
            "description".to_owned(),
            Value::String(tool.description.clone()),
        );
    }
    obj.insert("parameters".to_owned(), tool.input_schema.clone());
    if let Some(constrained) = &tool.constrained_sampling {
        match constrained {
            ConstrainedSampling::JsonSchema { strict } => {
                let wire = match strict {
                    StrictSampling::Prefer => "prefer",
                    StrictSampling::Require => "require",
                };
                obj.insert("strict".to_owned(), Value::String(wire.to_owned()));
            }
            ConstrainedSampling::Grammar {
                openai_lark,
                openai_regex,
            } => {
                if let Some(def) = openai_lark {
                    obj.insert(
                        "grammar".to_owned(),
                        json!({ "syntax": "lark", "definition": def }),
                    );
                } else if let Some(def) = openai_regex {
                    obj.insert(
                        "grammar".to_owned(),
                        json!({ "syntax": "regex", "definition": def }),
                    );
                }
            }
        }
    }
    Value::Object(obj)
}

#[derive(Default)]
struct PartialTool {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct StreamAccumulator {
    text_blocks: BTreeMap<usize, String>,
    tool_calls: BTreeMap<usize, ToolCall>,
    partial_tools: BTreeMap<usize, PartialTool>,
    rich_content: BTreeMap<usize, PiAssistantContent>,
    next_content_index: usize,
    active_text_index: Option<usize>,
    active_thinking_index: Option<usize>,
    usage: Option<ProviderUsage>,
    stop_reason: Option<String>,
    raw_stop_reason: Option<String>,
    error_message: Option<String>,
    response_id: Option<String>,
    provider_thinking_level: Option<String>,
    diagnostics: Vec<PiAssistantMessageDiagnostic>,
    compaction_output: Option<ResponsesCompactionOutput>,
    terminal: bool,
}

impl StreamAccumulator {
    fn alloc_index(&mut self, payload: &Value) -> usize {
        if let Some(idx) = payload
            .get("contentIndex")
            .or_else(|| payload.get("index"))
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            && !self.rich_content.contains_key(&idx)
        {
            self.next_content_index = self.next_content_index.max(idx + 1);
            return idx;
        }
        let idx = self.next_content_index;
        self.next_content_index += 1;
        idx
    }

    fn handle_event(
        &mut self,
        kind: &str,
        payload: &Value,
        session_id: Option<&str>,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<()> {
        match kind {
            "start" => {
                if self.response_id.is_none() {
                    self.response_id = payload
                        .get("requestId")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned);
                }
            }
            "reasoning_deadline" | "clock" => {
                if let Some(deadline_ms) = payload.get("deadlineMs").and_then(Value::as_u64)
                    && deadline_ms > 0
                {
                    on_stream_event(AssistantStreamEvent::ReasoningDeadline { deadline_ms })?;
                }
            }
            "thinking_start" => {
                let idx = self.alloc_index(payload);
                self.active_thinking_index = Some(idx);
                self.rich_content.insert(
                    idx,
                    PiAssistantContent::Thinking(PiThinkingContent {
                        thinking: String::new(),
                        thinking_signature: None,
                        redacted: None,
                    }),
                );
                on_stream_event(AssistantStreamEvent::ThinkingStart { content_index: idx })?;
            }
            "thinking_delta" => {
                let idx = match self.active_thinking_index {
                    Some(idx) => idx,
                    None => {
                        let idx = self.alloc_index(payload);
                        self.active_thinking_index = Some(idx);
                        self.rich_content.insert(
                            idx,
                            PiAssistantContent::Thinking(PiThinkingContent {
                                thinking: String::new(),
                                thinking_signature: None,
                                redacted: None,
                            }),
                        );
                        on_stream_event(AssistantStreamEvent::ThinkingStart {
                            content_index: idx,
                        })?;
                        idx
                    }
                };
                let delta = payload
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some(PiAssistantContent::Thinking(block)) = self.rich_content.get_mut(&idx) {
                    block.thinking.push_str(delta);
                }
                on_stream_event(AssistantStreamEvent::ThinkingDelta {
                    content_index: idx,
                    delta: delta.to_owned(),
                })?;
            }
            "thinking_end" => {
                if let Some(idx) = self.active_thinking_index.take() {
                    let content = match self.rich_content.get(&idx) {
                        Some(PiAssistantContent::Thinking(block)) => block.thinking.clone(),
                        _ => String::new(),
                    };
                    on_stream_event(AssistantStreamEvent::ThinkingEnd {
                        content_index: idx,
                        content,
                    })?;
                }
            }
            "text_start" => {
                let idx = self.alloc_index(payload);
                self.active_text_index = Some(idx);
                self.text_blocks.insert(idx, String::new());
                self.rich_content.insert(
                    idx,
                    PiAssistantContent::Text(PiTextContent {
                        text: String::new(),
                        text_signature: None,
                    }),
                );
                on_stream_event(AssistantStreamEvent::TextStart { content_index: idx })?;
            }
            "text_delta" => {
                let idx = match self.active_text_index {
                    Some(idx) => idx,
                    None => {
                        let idx = self.alloc_index(payload);
                        self.active_text_index = Some(idx);
                        self.text_blocks.insert(idx, String::new());
                        self.rich_content.insert(
                            idx,
                            PiAssistantContent::Text(PiTextContent {
                                text: String::new(),
                                text_signature: None,
                            }),
                        );
                        on_stream_event(AssistantStreamEvent::TextStart { content_index: idx })?;
                        idx
                    }
                };
                let delta = payload
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some(text) = self.text_blocks.get_mut(&idx) {
                    text.push_str(delta);
                }
                if let Some(PiAssistantContent::Text(block)) = self.rich_content.get_mut(&idx) {
                    block.text.push_str(delta);
                }
                if !delta.is_empty() {
                    on_text(delta)?;
                }
                on_stream_event(AssistantStreamEvent::TextDelta {
                    content_index: idx,
                    delta: delta.to_owned(),
                })?;
            }
            "text_end" => {
                if let Some(idx) = self.active_text_index.take() {
                    let content = self.text_blocks.get(&idx).cloned().unwrap_or_default();
                    on_stream_event(AssistantStreamEvent::TextEnd {
                        content_index: idx,
                        content,
                    })?;
                }
            }
            "toolcall_start" => {
                let idx = self.alloc_index(payload);
                let id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                self.partial_tools.insert(
                    idx,
                    PartialTool {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: String::new(),
                    },
                );
                on_stream_event(AssistantStreamEvent::ToolCallStart {
                    content_index: idx,
                    id,
                    name,
                    arguments: String::new(),
                })?;
            }
            "toolcall_delta" => {
                let delta = payload
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some((&idx, partial)) = self.find_partial_tool_mut(payload) {
                    partial.arguments.push_str(delta);
                    on_stream_event(AssistantStreamEvent::ToolCallDelta {
                        content_index: idx,
                        delta: delta.to_owned(),
                    })?;
                }
            }
            "toolcall_end" => {
                let target_idx = self.find_partial_tool_index(payload);
                if let Some(idx) = target_idx
                    && let Some(mut partial) = self.partial_tools.remove(&idx)
                {
                    if let Some(args) = payload.get("arguments").and_then(Value::as_str)
                        && !args.is_empty()
                    {
                        partial.arguments = args.to_owned();
                    }
                    let (input, arguments_error) =
                        parse_tool_call_arguments(&partial.name, &partial.arguments);
                    let arguments_map = input.as_object().cloned().unwrap_or_default();
                    self.tool_calls.insert(
                        idx,
                        ToolCall {
                            id: partial.id.clone(),
                            name: partial.name.clone(),
                            input: input.clone(),
                            arguments_error: arguments_error.clone(),
                        },
                    );
                    self.rich_content.insert(
                        idx,
                        PiAssistantContent::ToolCall(PiToolCall {
                            id: partial.id.clone(),
                            name: partial.name.clone(),
                            arguments: arguments_map,
                            thought_signature: None,
                            namespace: None,
                            arguments_error: arguments_error.clone(),
                        }),
                    );
                    on_stream_event(AssistantStreamEvent::ToolCallEnd {
                        content_index: idx,
                        id: partial.id,
                        name: partial.name,
                        arguments: input,
                        arguments_error,
                    })?;
                }
            }
            "interrupt" => {
                self.raw_stop_reason = Some("interrupted".to_owned());
            }
            "compaction_end" => {
                self.active_thinking_index = None;
                self.active_text_index = None;
                if let Some(item) = payload
                    .get("checkpoint")
                    .and_then(encode_vanora_checkpoint_item)
                {
                    self.compaction_output = Some(ResponsesCompactionOutput {
                        item,
                        preceding_assistant_blocks: self.rich_content.len(),
                        preceding_timing_items: 0,
                    });
                }
            }
            "compaction_start" | "steer" | "resume" => {}
            "done" => {
                self.finish_open_tools();
                self.stop_reason = payload
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .map(normalize_stop_reason);
                if let Some(id) = payload
                    .get("responseId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    self.response_id = Some(id.to_owned());
                }
                self.provider_thinking_level = payload
                    .get("providerThinkingLevel")
                    .and_then(Value::as_str)
                    .filter(|level| !level.is_empty())
                    .map(str::to_owned);
                if let Some(token) = payload
                    .get("continuationToken")
                    .and_then(Value::as_str)
                    .filter(|tok| !tok.is_empty())
                    && let Some(sid) = session_id
                {
                    store_continuation_token(sid, token.to_owned());
                }
                if self.compaction_output.is_none()
                    && let Some(item) = payload
                        .get("checkpoint")
                        .and_then(encode_vanora_checkpoint_item)
                {
                    self.compaction_output = Some(ResponsesCompactionOutput {
                        item,
                        preceding_assistant_blocks: 0,
                        preceding_timing_items: 0,
                    });
                }
                self.usage = payload.get("usage").map(parse_vanora_usage);
                on_stream_event(AssistantStreamEvent::Done {
                    stop_reason: self.stop_reason.clone(),
                    usage: self.usage.clone(),
                })?;
                self.terminal = true;
            }
            "error" => {
                self.finish_open_tools();
                let code = payload
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                let message = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Vanora Message stream failed");
                if code == "state_incompatible"
                    && let Some(sid) = session_id
                {
                    clear_continuation_token(sid);
                }
                let formatted = format!("{message} ({code})");
                self.stop_reason = Some("error".to_owned());
                self.raw_stop_reason = Some(code.to_owned());
                self.error_message = Some(formatted.clone());
                on_stream_event(AssistantStreamEvent::Error {
                    reason: code.to_owned(),
                    message: formatted,
                })?;
                self.terminal = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn find_partial_tool_index(&self, payload: &Value) -> Option<usize> {
        if let Some(id) = payload.get("id").and_then(Value::as_str)
            && !id.is_empty()
            && let Some((&idx, _)) = self.partial_tools.iter().find(|(_, p)| p.id == id)
        {
            return Some(idx);
        }
        self.partial_tools.keys().next_back().copied()
    }

    fn find_partial_tool_mut(&mut self, payload: &Value) -> Option<(&usize, &mut PartialTool)> {
        let idx = self.find_partial_tool_index(payload)?;
        self.partial_tools.iter_mut().find(|(k, _)| **k == idx)
    }

    fn finish_open_tools(&mut self) {
        for (idx, partial) in std::mem::take(&mut self.partial_tools) {
            let (input, arguments_error) =
                parse_tool_call_arguments(&partial.name, &partial.arguments);
            let arguments = input.as_object().cloned().unwrap_or_default();
            self.tool_calls.insert(
                idx,
                ToolCall {
                    id: partial.id.clone(),
                    name: partial.name.clone(),
                    input,
                    arguments_error: arguments_error.clone(),
                },
            );
            self.rich_content.insert(
                idx,
                PiAssistantContent::ToolCall(PiToolCall {
                    id: partial.id,
                    name: partial.name,
                    arguments,
                    thought_signature: None,
                    namespace: None,
                    arguments_error,
                }),
            );
        }
    }

    fn into_completion(self) -> Completion {
        Completion {
            text: self.text_blocks.into_values().collect(),
            tool_calls: self.tool_calls.into_values().collect(),
            usage: self.usage,
            cost_multiplier: None,
            stop_reason: self.stop_reason,
            response_id: self.response_id,
            content: self.rich_content.into_values().collect(),
            raw_stop_reason: self.raw_stop_reason,
            error_message: self.error_message,
            provider_thinking_level: self.provider_thinking_level,
            diagnostics: self.diagnostics,
            responses_compaction: self.compaction_output,
            ..Completion::default()
        }
    }
}

fn normalize_stop_reason(raw: &str) -> String {
    match raw {
        "tool_use" | "toolUse" => "toolUse".to_owned(),
        "interrupted" => "aborted".to_owned(),
        other => other.to_owned(),
    }
}

fn parse_vanora_usage(v: &Value) -> ProviderUsage {
    let input_tokens = v.get("inputTokens").and_then(Value::as_u64).unwrap_or(0);
    let output_tokens = v.get("outputTokens").and_then(Value::as_u64).unwrap_or(0);
    let reasoning_tokens = v
        .get("reasoningTokens")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0);
    let cache_read_tokens = v
        .get("cacheReadTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write_tokens = v
        .get("cacheWriteTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = v
        .get("totalTokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    ProviderUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        reasoning_tokens,
        total_tokens,
        cost: Some(ProviderUsageCost::default()),
        ..ProviderUsage::default()
    }
}

fn http_error_completion(response: &ProviderResponse, body: &str) -> Completion {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let err_obj = parsed.as_ref().and_then(|v| v.get("error"));
    let code = err_obj
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("http_error");
    let message = err_obj
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| body.trim());
    let status_text = response
        .status_text
        .as_deref()
        .or_else(|| {
            reqwest::StatusCode::from_u16(response.status)
                .ok()
                .and_then(|s| s.canonical_reason())
        })
        .unwrap_or_default();
    Completion {
        usage: Some(ProviderUsage {
            cost: Some(ProviderUsageCost::default()),
            ..ProviderUsage::default()
        }),
        stop_reason: Some("error".to_owned()),
        raw_stop_reason: Some(code.to_owned()),
        error_message: Some(format!(
            "{} {status_text}: {message} ({code})",
            response.status
        )),
        ..Completion::default()
    }
}

enum StreamResponse {
    Reqwest(Response),
    Injected(ProviderHttpResponse),
}

impl StreamResponse {
    fn metadata(&self) -> ProviderResponse {
        match self {
            Self::Injected(response) => response.metadata.clone(),
            Self::Reqwest(response) => {
                let mut headers = BTreeMap::new();
                for (name, value) in response.headers() {
                    if let Ok(text) = value.to_str() {
                        headers.insert(name.as_str().to_owned(), text.to_owned());
                    }
                }
                ProviderResponse {
                    status: response.status().as_u16(),
                    status_text: response.status().canonical_reason().map(str::to_owned),
                    headers,
                }
            }
        }
    }

    async fn next_chunk(&mut self, signal: Option<&CancellationToken>) -> Result<Option<Vec<u8>>> {
        let next = async {
            match self {
                Self::Reqwest(response) => response
                    .chunk()
                    .await
                    .context("read Vanora Message stream")
                    .map(|chunk| chunk.map(|bytes| bytes.to_vec())),
                Self::Injected(response) => {
                    response.body.next_streamed_chunk("Vanora Message").await
                }
            }
        };
        if let Some(signal) = signal {
            tokio::select! {
                biased;
                _ = signal.cancelled() => bail!("Vanora Message request was cancelled"),
                chunk = next => chunk,
            }
        } else {
            next.await
        }
    }

    async fn read_all_body(&mut self, signal: Option<&CancellationToken>) -> Result<String> {
        let mut buf = Vec::new();
        while let Some(chunk) = self.next_chunk(signal).await? {
            buf.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&buf);
        Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
    }
}

struct VanoraSseReader {
    response: StreamResponse,
    buffer: Vec<u8>,
    eof: bool,
}

impl VanoraSseReader {
    fn new(response: StreamResponse) -> Self {
        Self {
            response,
            buffer: Vec::new(),
            eof: false,
        }
    }

    async fn next_event(
        &mut self,
        signal: Option<&CancellationToken>,
    ) -> Result<Option<(Option<String>, String)>> {
        loop {
            if let Some(frame) = self.take_frame() {
                if let Some(parsed) = parse_sse_frame(&frame) {
                    return Ok(Some(parsed));
                }
                continue;
            }
            if self.eof {
                return Ok(None);
            }
            match self.response.next_chunk(signal).await? {
                Some(chunk) => {
                    if self.buffer.len().saturating_add(chunk.len()) > MAX_SSE_BUFFER_BYTES {
                        bail!("Vanora Message SSE frame exceeded maximum buffer size");
                    }
                    self.buffer.extend_from_slice(&chunk);
                }
                None => {
                    self.eof = true;
                    if !self.buffer.is_empty() {
                        let tail = std::mem::take(&mut self.buffer);
                        let frame = String::from_utf8_lossy(&tail).into_owned();
                        if let Some(parsed) = parse_sse_frame(&frame) {
                            return Ok(Some(parsed));
                        }
                    }
                    return Ok(None);
                }
            }
        }
    }

    fn take_frame(&mut self) -> Option<String> {
        let len = self.buffer.len();
        let mut i = 0;
        while i + 1 < len {
            if self.buffer[i] == b'\n' && self.buffer[i + 1] == b'\n' {
                let frame = String::from_utf8_lossy(&self.buffer[..i]).into_owned();
                self.buffer.drain(..i + 2);
                return Some(frame);
            }
            if i + 3 < len
                && self.buffer[i] == b'\r'
                && self.buffer[i + 1] == b'\n'
                && self.buffer[i + 2] == b'\r'
                && self.buffer[i + 3] == b'\n'
            {
                let frame = String::from_utf8_lossy(&self.buffer[..i]).into_owned();
                self.buffer.drain(..i + 4);
                return Some(frame);
            }
            i += 1;
        }
        None
    }
}

fn parse_sse_frame(frame: &str) -> Option<(Option<String>, String)> {
    let mut event_name: Option<String> = None;
    let mut data_lines = Vec::new();
    for raw_line in frame.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("event:") {
            event_name = Some(rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    Some((event_name, data_lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::Pin,
        sync::{Arc, Mutex},
    };

    use super::*;
    use crate::runtime::{ProviderResponseBody, ProviderTransport};

    struct MockTransport {
        requests: Mutex<Vec<ProviderHttpRequest>>,
        response_status: u16,
        response_body: String,
    }

    impl ProviderTransport for MockTransport {
        fn send(
            &self,
            request: ProviderHttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + '_>> {
            self.requests
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request);
            let status = self.response_status;
            let body = self.response_body.clone().into_bytes();
            Box::pin(async move {
                let (sender, response_body) = ProviderResponseBody::channel(1);
                let _ = sender.send(Ok(body)).await;
                drop(sender);
                Ok(ProviderHttpResponse {
                    metadata: ProviderResponse {
                        status,
                        status_text: None,
                        headers: BTreeMap::new(),
                    },
                    body: response_body,
                })
            })
        }
    }

    #[tokio::test]
    async fn vanora_message_streams_unified_events_and_roundtrips_continuation_token() {
        let sse = concat!(
            "event: start\ndata: {\"streamId\":\"vstr_1\",\"model\":\"gpt-5.4\"}\n\n",
            "event: reasoning_deadline\ndata: {\"deadlineMs\":1798397178000,\"remainingMs\":86400000}\n\n",
            "event: thinking_start\ndata: {\"index\":0}\n\n",
            "event: thinking_delta\ndata: {\"delta\":\"planning\"}\n\n",
            "event: thinking_end\ndata: {\"index\":0}\n\n",
            "event: text_start\ndata: {\"index\":1}\n\n",
            "event: text_delta\ndata: {\"delta\":\"Hello \"}\n\n",
            "event: text_delta\ndata: {\"delta\":\"Vanora\"}\n\n",
            "event: text_end\ndata: {\"index\":1}\n\n",
            "event: done\ndata: {\"stopReason\":\"stop\",\"responseId\":\"resp_1\",\"providerThinkingLevel\":\"persistent\",\"continuationToken\":\"vct_opaque_tok_1\",\"usage\":{\"inputTokens\":10,\"outputTokens\":5,\"totalTokens\":15}}\n\n",
        );
        let transport = Arc::new(MockTransport {
            requests: Mutex::new(Vec::new()),
            response_status: 200,
            response_body: sse.to_owned(),
        });
        let client = VanoraMessageClient {
            client: Client::new(),
            provider: "vanora".to_owned(),
            model: "gpt-5.4".to_owned(),
            base_url: "https://vanora.dev/v1".to_owned(),
            api_key: "sk-test".to_owned(),
            inline_compaction_rejected: AtomicBool::new(false),
        };
        let session_id = "test-vanora-msg-session-1".to_owned();
        clear_continuation_token(&session_id);

        let options = ProviderRequestOptions {
            http_transport: Some(transport.clone()),
            reasoning: Some(ThinkingLevel::Persistent),
            model_speed: Some(ModelSpeed::Fast),
            session_id: Some(session_id.clone()),
            ..Default::default()
        };

        let mut streamed_text = String::new();
        let mut saw_deadline = None;
        let mut on_text = |chunk: &str| {
            streamed_text.push_str(chunk);
            Ok(())
        };
        let mut on_event = |event: AssistantStreamEvent| {
            if let AssistantStreamEvent::ReasoningDeadline { deadline_ms } = event {
                saw_deadline = Some(deadline_ms);
            }
            Ok(())
        };

        let completion = client
            .complete_with_stream_events(
                &[Message::User("hi".to_owned())],
                "system prompt",
                &[],
                &options,
                &mut on_text,
                &mut on_event,
            )
            .await
            .unwrap();

        assert_eq!(completion.text, "Hello Vanora");
        assert_eq!(streamed_text, "Hello Vanora");
        assert_eq!(saw_deadline, Some(1_798_397_178_000));
        assert_eq!(completion.response_id.as_deref(), Some("resp_1"));
        assert_eq!(
            completion.provider_thinking_level.as_deref(),
            Some("persistent")
        );
        assert_eq!(completion.usage.as_ref().unwrap().total_tokens, 15);

        // Second turn must automatically echo the opaque continuationToken.
        let mut noop_text = |_: &str| Ok(());
        let mut noop_event = |_: AssistantStreamEvent| Ok(());
        let _ = client
            .complete_with_stream_events(
                &[Message::User("next".to_owned())],
                "system prompt",
                &[],
                &options,
                &mut noop_text,
                &mut noop_event,
            )
            .await
            .unwrap();

        let requests = transport
            .requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].url, "https://vanora.dev/v1/vanora/messages");
        let first_body: Value =
            serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(first_body["options"]["reasoning"], "persistent");
        assert_eq!(first_body["options"]["speed"], "fast");
        assert!(first_body["options"].get("continuationToken").is_none());

        let second_body: Value =
            serde_json::from_slice(requests[1].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            second_body["options"]["continuationToken"],
            "vct_opaque_tok_1"
        );
        clear_continuation_token(&session_id);
    }
}
