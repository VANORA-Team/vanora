//! Anthropic Messages streaming adapter.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use reqwest::{
    Client, Response,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde::{
    Serialize, Serializer,
    ser::{SerializeMap, SerializeSeq},
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::callbacks::{StreamEventCallback, TextCallback};
use super::retry;
use super::sse::{self, SseFramer, SseFraming};

const ANTHROPIC_ABORTED: &str = "Anthropic request was aborted";
use super::{AnthropicThinkingDisplay, estimate};

use crate::runtime::{
    AssistantStreamEvent, CacheRetention, ClientIdentity, ConstrainedSampling, ProviderCallContext,
    ProviderHttpMethod, ProviderHttpRequest, ProviderHttpResponse, ProviderRequestOptions,
    ProviderResponse, ProviderUsage, StandardUserAgent, StrictSampling, ThinkingBudgets,
    ThinkingLevel, ToolChoice, UserAgentMode,
    codemode_declarations::{render_compact_input_shape, resolve_schema_ref},
    make_strict_json_schema,
    model::{
        Completion, Message, PiAssistantContent, PiAssistantMessageDiagnostic, PiImageContent,
        PiInputContent, PiTextContent, PiThinkingContent, PiToolCall, ToolCall,
        ToolCallArgumentsStream, ToolSpec,
    },
};

use super::strict_tool_limits::{
    has_exceeded as has_exceeded_strict_tool_limits,
    mark_exceeded as mark_strict_tool_limits_exceeded,
};

const ANTHROPIC_VERSION: &str = "2023-06-01";
// Pi pins @anthropic-ai/sdk 0.129.0. Its credential resolver uses
// Client.getUserAgent() for federation exchanges, independent of app headers.
const ANTHROPIC_SDK_USER_AGENT: &str = "Anthropic/JS 0.129.0";
const CLAUDE_CODE_VERSION: &str = "2.1.322";
const UNKNOWN_MODEL_MAX_TOKENS: u64 = 8192;
const DEFAULT_MAX_RETRY_DELAY_MS: u64 = 60_000;
const ANTHROPIC_DEFAULT_TIMEOUT_MS: u64 = 10 * 60 * 1000;
const OAUTH_BETAS: &str = "claude-code-20250219,oauth-2025-04-20";
const FINE_GRAINED_TOOL_STREAMING_BETA: &str = "fine-grained-tool-streaming-2025-05-14";
const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
const SERVER_SIDE_FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const MID_CONVERSATION_OUTPUT_CONFIG_BETA: &str = "mid-conversation-output-config-2026-07-01";
const THINKING_BINDING_CONTROLS_BETA: &str = "thinking-binding-controls-2026-08-01";
const INLINE_TOOLS_BETA: &str = "inline-tools-2026-09-15";
const MESSAGE_THREADS_BETA: &str = "message-threads-2026-08-12";

/// Stable deferred tool declared whenever native tool changes are in use. It
/// keeps Anthropic's hidden mid-conversation tool scaffolding in the cached
/// prefix and is never activated.
fn deferred_tool_placeholder() -> Value {
    json!({
        "name": "__pi_deferred_placeholder__",
        "description": "Reserved placeholder. Never available. Never call this.",
        "input_schema": {"type": "object", "properties": {}, "required": []},
        "defer_loading": true
    })
}
const MAX_THREAD_STATE_ENTRIES: usize = 10_000;
const ANTHROPIC_MESSAGE_EVENTS: &[&str] = &[
    "message_start",
    "message_delta",
    "message_stop",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
];

pub(crate) struct AnthropicProvider {
    pub client: Client,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub model_headers: HeaderMap,
    pub max_output_tokens: Option<u64>,
    pub thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    pub compat: Option<Value>,
    pub model_record: Option<crate::runtime::model_catalog::ModelRecord>,
}

struct AnthropicFederationConfig {
    base_url: String,
    rule_id: String,
    organization_id: String,
    service_account_id: Option<String>,
    workspace_id: Option<String>,
    identity_token_file: String,
}

#[derive(Clone)]
struct AnthropicThreadEntry {
    prefix_count: usize,
    prefix_hash: String,
    reply_id: String,
}

#[derive(Clone)]
enum AnthropicThreadState {
    Entry(AnthropicThreadEntry),
    Off,
}

/// A message-thread request prepared for one session.
///
/// The full payload is the caller's request body; it is not copied here.
struct PreparedAnthropicThread {
    session_id: String,
    /// Suffix payload for a `continue` request. `None` creates a thread by
    /// sending the full request body with `"thread": {"type": "create"}`.
    continuation: Option<Value>,
    beta_features: Vec<String>,
}

/// The payload a request sends.
#[derive(Clone, Copy)]
enum AnthropicRequestBody<'a> {
    /// A body sent unchanged: a request without a thread, or a continuation.
    AsIs(&'a Value),
    /// The full request body plus `"thread": {"type": "create"}`, serialized
    /// without copying the body.
    CreateThread(&'a Value),
}

fn anthropic_request_body<'a>(
    request_body: &'a Value,
    thread: Option<&'a PreparedAnthropicThread>,
) -> AnthropicRequestBody<'a> {
    match thread {
        None => AnthropicRequestBody::AsIs(request_body),
        Some(PreparedAnthropicThread {
            continuation: Some(continuation),
            ..
        }) => AnthropicRequestBody::AsIs(continuation),
        Some(_) => AnthropicRequestBody::CreateThread(request_body),
    }
}

impl Serialize for AnthropicRequestBody<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let body = match *self {
            Self::AsIs(body) => return body.serialize(serializer),
            Self::CreateThread(body) => body,
        };
        // A thread is only prepared for an object payload.
        let Value::Object(fields) = body else {
            return body.serialize(serializer);
        };
        // Matches `body["thread"] = …` on a copy: an existing `thread` key is
        // replaced in place, otherwise the key is appended.
        let thread = json!({"type": "create"});
        let has_thread = fields.contains_key("thread");
        let mut map = serializer.serialize_map(Some(fields.len() + usize::from(!has_thread)))?;
        for (key, value) in fields {
            if key == "thread" {
                map.serialize_entry(key, &thread)?;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        if !has_thread {
            map.serialize_entry("thread", &thread)?;
        }
        map.end()
    }
}

enum AnthropicThreadFallback {
    StartNew,
    Disable,
}

static ANTHROPIC_THREAD_STATE: OnceLock<Mutex<IndexMap<String, AnthropicThreadState>>> =
    OnceLock::new();
fn anthropic_thread_state() -> &'static Mutex<IndexMap<String, AnthropicThreadState>> {
    ANTHROPIC_THREAD_STATE.get_or_init(|| Mutex::new(IndexMap::new()))
}

fn set_anthropic_thread_state(session_id: &str, state: AnthropicThreadState) {
    let mut states = anthropic_thread_state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    states.shift_remove(session_id);
    states.insert(session_id.to_owned(), state);
    if states.len() > MAX_THREAD_STATE_ENTRIES {
        states.shift_remove_index(0);
    }
}

fn anthropic_supports_message_threads(base_url: &str, compat: Option<&Value>) -> bool {
    compat
        .and_then(|compat| compat.get("supportsMessageThreads"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| base_url.contains("api.anthropic.com"))
}

fn prepare_anthropic_thread_request(
    session_id: &str,
    provider: &str,
    endpoint: &str,
    full_body: &Value,
    beta_features: &[String],
) -> Result<Option<PreparedAnthropicThread>> {
    let messages = full_body
        .get("messages")
        .and_then(Value::as_array)
        .context("Anthropic request messages must be an array")?;
    // Hashing a long transcript takes a while, so the process-wide state lock
    // is only held to read the session's state and to claim a continuation.
    loop {
        let state = anthropic_thread_state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned();
        let entry = match state {
            Some(AnthropicThreadState::Off) => return Ok(None),
            Some(AnthropicThreadState::Entry(entry)) if messages.len() > entry.prefix_count => {
                entry
            }
            _ => break,
        };
        let prefix_hash = hash_anthropic_thread_prefix(
            provider,
            endpoint,
            full_body,
            beta_features,
            &messages[..entry.prefix_count],
            None,
        )?;
        if prefix_hash != entry.prefix_hash {
            break;
        }
        let mut states = anthropic_thread_state()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let unchanged = matches!(
            states.get(session_id),
            Some(AnthropicThreadState::Entry(current))
                if current.reply_id == entry.reply_id
                    && current.prefix_count == entry.prefix_count
                    && current.prefix_hash == entry.prefix_hash
        );
        if !unchanged {
            // Another request changed the session while the prefix was hashed;
            // decide again from the state it left behind.
            continue;
        }
        // Anthropic consumes a continuation exactly once. Remove it before sending so
        // simultaneous requests cannot both continue the same server-side reply.
        states.shift_remove(session_id);
        drop(states);
        return Ok(Some(PreparedAnthropicThread {
            session_id: session_id.to_owned(),
            continuation: Some(anthropic_continuation_body(
                full_body,
                &messages[entry.prefix_count..],
                &entry.reply_id,
            )?),
            beta_features: beta_features.to_vec(),
        }));
    }
    Ok(Some(PreparedAnthropicThread {
        session_id: session_id.to_owned(),
        continuation: None,
        beta_features: beta_features.to_vec(),
    }))
}

/// Build a `continue` payload from the full body without copying the
/// transcript prefix, system prompt, or tools the server already holds.
///
/// The key order matches the previous construction: clone the body, remove
/// `system` and `tools` (a swap removal under serde_json's `preserve_order`),
/// then insert `messages` and `thread`, which keep an existing key's position.
fn anthropic_continuation_body(
    full_body: &Value,
    suffix: &[Value],
    reply_id: &str,
) -> Result<Value> {
    let fields = full_body
        .as_object()
        .context("Anthropic request payload must be an object")?;
    let mut entries = fields.iter().collect::<Vec<_>>();
    for removed in ["system", "tools"] {
        if let Some(position) = entries.iter().position(|(key, _)| key.as_str() == removed) {
            entries.swap_remove(position);
        }
    }
    let thread = json!({"type":"continue", "previous_message_id":reply_id});
    let mut body = Map::with_capacity(entries.len() + 1);
    for (key, value) in entries {
        let value = match key.as_str() {
            "messages" => Value::Array(suffix.to_vec()),
            "thread" => thread.clone(),
            _ => value.clone(),
        };
        body.insert(key.clone(), value);
    }
    if !body.contains_key("messages") {
        body.insert("messages".to_owned(), Value::Array(suffix.to_vec()));
    }
    if !body.contains_key("thread") {
        body.insert("thread".to_owned(), thread);
    }
    Ok(Value::Object(body))
}

/// Fingerprint the settings and transcript prefix a thread continues from.
///
/// The value is the SHA-256 of the compact JSON encoding of
/// `[provider, endpoint, settings, messages]` after normalization (see
/// [`NormalizedThreadValue`]). It is serialized straight into the hasher, so
/// neither a normalized copy nor the encoded bytes are materialized. `reply`
/// appends one message after `messages` when a finished turn is recorded.
fn hash_anthropic_thread_prefix(
    provider: &str,
    endpoint: &str,
    full_body: &Value,
    beta_features: &[String],
    messages: &[Value],
    reply: Option<&Value>,
) -> Result<String> {
    let mut hasher = Sha256::new();
    serde_json::to_writer(
        Sha256Writer(&mut hasher),
        &AnthropicThreadPrefix {
            provider,
            endpoint,
            full_body,
            beta_features,
            messages,
            reply,
        },
    )
    .context("encode Anthropic thread prefix")?;
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Feeds serialized bytes straight into a SHA-256 hasher.
struct Sha256Writer<'a>(&'a mut Sha256);

impl std::io::Write for Sha256Writer<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Request fields whose values, in this order, make up the thread settings.
const ANTHROPIC_THREAD_SETTING_FIELDS: [&str; 6] = [
    "model",
    "system",
    "tools",
    "thinking",
    "output_config",
    "tool_choice",
];

static JSON_NULL: Value = Value::Null;

/// `[provider, endpoint, settings, messages]`, the thread fingerprint input.
struct AnthropicThreadPrefix<'a> {
    provider: &'a str,
    endpoint: &'a str,
    full_body: &'a Value,
    beta_features: &'a [String],
    messages: &'a [Value],
    reply: Option<&'a Value>,
}

impl Serialize for AnthropicThreadPrefix<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut prefix = serializer.serialize_seq(Some(4))?;
        prefix.serialize_element(self.provider)?;
        prefix.serialize_element(self.endpoint)?;
        prefix.serialize_element(&AnthropicThreadSettings {
            full_body: self.full_body,
            beta_features: self.beta_features,
        })?;
        prefix.serialize_element(&AnthropicThreadMessages {
            messages: self.messages,
            reply: self.reply,
        })?;
        prefix.end()
    }
}

/// The request settings a continuation must not change, followed by the beta
/// features and fallback models.
struct AnthropicThreadSettings<'a> {
    full_body: &'a Value,
    beta_features: &'a [String],
}

impl Serialize for AnthropicThreadSettings<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let field = |name: &str| NormalizedThreadValue {
            value: self.full_body.get(name).unwrap_or(&JSON_NULL),
            key: None,
        };
        let mut settings =
            serializer.serialize_seq(Some(ANTHROPIC_THREAD_SETTING_FIELDS.len() + 2))?;
        for name in ANTHROPIC_THREAD_SETTING_FIELDS {
            settings.serialize_element(&field(name))?;
        }
        settings.serialize_element(self.beta_features)?;
        settings.serialize_element(&field("fallbacks"))?;
        settings.end()
    }
}

struct AnthropicThreadMessages<'a> {
    messages: &'a [Value],
    reply: Option<&'a Value>,
}

impl Serialize for AnthropicThreadMessages<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.messages
                .iter()
                .chain(self.reply)
                .map(|value| NormalizedThreadValue { value, key: None }),
        )
    }
}

/// Serializes a value the way the thread fingerprint normalizes it:
/// `cache_control` keys are dropped and a string `content` field becomes a
/// single text block, so moving cache breakpoints or using the content
/// shorthand does not change the fingerprint.
struct NormalizedThreadValue<'a> {
    value: &'a Value,
    /// The object key this value is stored under, if any.
    key: Option<&'a str>,
}

impl Serialize for NormalizedThreadValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        if self.key == Some("content")
            && let Value::String(text) = self.value
        {
            let mut blocks = serializer.serialize_seq(Some(1))?;
            blocks.serialize_element(&ThreadTextBlock { text })?;
            return blocks.end();
        }
        match self.value {
            Value::Array(values) => serializer.collect_seq(
                values
                    .iter()
                    .map(|value| NormalizedThreadValue { value, key: None }),
            ),
            Value::Object(values) => serializer.collect_map(
                values
                    .iter()
                    .filter(|(key, _)| key.as_str() != "cache_control")
                    .map(|(key, value)| {
                        (
                            key,
                            NormalizedThreadValue {
                                value,
                                key: Some(key.as_str()),
                            },
                        )
                    }),
            ),
            value => value.serialize(serializer),
        }
    }
}

/// `{"type": "text", "text": text}` without building a JSON value.
struct ThreadTextBlock<'a> {
    text: &'a str,
}

impl Serialize for ThreadTextBlock<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut block = serializer.serialize_map(Some(2))?;
        block.serialize_entry("type", "text")?;
        block.serialize_entry("text", self.text)?;
        block.end()
    }
}

fn anthropic_beta_features(headers: &HeaderMap) -> Result<Vec<String>> {
    let Some(value) = headers.get("anthropic-beta") else {
        return Ok(Vec::new());
    };
    let value = value.to_str().context("invalid Anthropic beta header")?;
    let mut features = Vec::<String>::new();
    for feature in value
        .split(',')
        .map(anthropic_js_trim)
        .filter(|feature| !feature.is_empty())
    {
        if !features.iter().any(|existing| existing.as_str() == feature) {
            features.push(feature.to_owned());
        }
    }
    Ok(features)
}

fn anthropic_thread_fallback(status: u16, body: &str) -> Option<AnthropicThreadFallback> {
    let payload = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
    let error = payload.get("error");
    let error_code = error
        .and_then(|error| error.get("details"))
        .and_then(|details| details.get("error_code"))
        .and_then(Value::as_str);
    match error_code {
        Some(
            "thread_not_found"
            | "thread_already_continued"
            | "thread_continue_in_flight"
            | "thread_fingerprint_mismatch",
        ) => return Some(AnthropicThreadFallback::StartNew),
        Some("thread_unsupported_request") => return Some(AnthropicThreadFallback::Disable),
        _ => {}
    }
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(body);
    (status == 400 && message.contains("thread")).then_some(AnthropicThreadFallback::Disable)
}

fn anthropic_http_error_message(status: u16, body: &str) -> String {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let fallback_message = parsed
        .as_ref()
        .filter(|value| !anthropic_js_truthy(value))
        .map(|_| body)
        .or_else(|| parsed.is_none().then_some(body))
        .filter(|message| !message.is_empty());
    let sdk_message = parsed
        .as_ref()
        .and_then(|value| match value {
            Value::Object(object) => object
                .get("message")
                .filter(|message| anthropic_js_truthy(message))
                .map(|message| match message {
                    Value::String(message) => message.clone(),
                    message => message.to_string(),
                }),
            _ => None,
        })
        .or_else(|| {
            parsed
                .as_ref()
                .filter(|value| anthropic_js_truthy(value))
                .map(Value::to_string)
        })
        .or_else(|| fallback_message.map(str::to_owned));
    match sdk_message {
        Some(message) if !message.is_empty() => format!("{status} {message}"),
        _ => format!("{status} status code (no body)"),
    }
}

fn anthropic_js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_none_or(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn anthropic_reply_message(
    completion: &Completion,
    provider: &str,
    model: &str,
    is_oauth_token: bool,
    allow_empty_signature: bool,
) -> Option<Value> {
    let replay = completion.to_pi_assistant_message(
        provider,
        "anthropic-messages",
        model,
        None,
        "",
        0,
        None,
    );
    let reply = Message::Assistant {
        text: completion.text.clone(),
        tool_calls: completion.tool_calls.clone(),
        usage: completion.usage.clone(),
        stop_reason: completion.stop_reason.clone(),
        response_id: completion.response_id.clone(),
        replay: Some(replay),
    };
    anthropic_messages(
        &[reply],
        is_oauth_token,
        provider,
        model,
        allow_empty_signature,
        true,
        None,
    )
    .into_iter()
    .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
}

struct RecordAnthropicThreadReplyParams<'a> {
    session_id: &'a str,
    provider: &'a str,
    model: &'a str,
    endpoint: &'a str,
    /// The full request payload the thread was created or continued from.
    request_body: &'a Value,
    beta_features: &'a [String],
    completion: &'a Completion,
    is_oauth_token: bool,
    allow_empty_signature: bool,
}

fn record_anthropic_thread_reply(params: RecordAnthropicThreadReplyParams<'_>) -> Result<()> {
    let RecordAnthropicThreadReplyParams {
        session_id,
        provider,
        model,
        endpoint,
        request_body,
        beta_features,
        completion,
        is_oauth_token,
        allow_empty_signature,
    } = params;
    let Some(reply_id) = completion.response_id.as_deref() else {
        return Ok(());
    };
    let messages = request_body
        .get("messages")
        .and_then(Value::as_array)
        .context("Anthropic request messages must be an array")?;
    let Some(reply_message) = anthropic_reply_message(
        completion,
        provider,
        model,
        is_oauth_token,
        allow_empty_signature,
    ) else {
        return Ok(());
    };
    // The next prefix is the request's messages followed by this reply; hash
    // them in place instead of copying the transcript to append the reply.
    let prefix_hash = hash_anthropic_thread_prefix(
        provider,
        endpoint,
        request_body,
        beta_features,
        messages,
        Some(&reply_message),
    )?;
    set_anthropic_thread_state(
        session_id,
        AnthropicThreadState::Entry(AnthropicThreadEntry {
            prefix_count: messages.len() + 1,
            prefix_hash,
            reply_id: reply_id.to_owned(),
        }),
    );
    Ok(())
}

async fn send_anthropic_body(
    client: &Client,
    endpoint: &str,
    request_headers: &HeaderMap,
    timeout_ms: u64,
    request_body: AnthropicRequestBody<'_>,
    options: &ProviderRequestOptions,
    federation: Option<&AnthropicFederationConfig>,
) -> Result<AnthropicResponse> {
    let body = serde_json::to_vec(&request_body).context("encode Anthropic request")?;
    let timeout = Duration::from_millis(timeout_ms);
    let max_retries = options.max_retries.unwrap_or_default();
    let mut retry_index = 0;
    loop {
        if options
            .signal
            .as_ref()
            .is_some_and(crate::runtime::CancellationToken::is_cancelled)
        {
            bail!("Anthropic request was aborted");
        }

        let mut attempt_headers = request_headers.clone();
        let mut federation_cache_key = None;
        // Request headers are already merged, but an explicit null
        // Authorization has been removed from that map. Consult the original
        // options as well so it cannot be reintroduced by federation.
        let explicit_authorization =
            has_explicit_authorization_header(request_headers, options.headers.as_ref());
        if let Some(federation) = federation {
            if !explicit_authorization {
                let (token, key) = super::credentials::resolve_anthropic_federation_token(
                    client,
                    &federation.base_url,
                    &federation.rule_id,
                    &federation.organization_id,
                    federation.service_account_id.as_deref(),
                    federation.workspace_id.as_deref(),
                    &federation.identity_token_file,
                    ANTHROPIC_SDK_USER_AGENT,
                    options.http_transport.clone(),
                    timeout,
                    options.signal.as_ref(),
                )
                .await?;
                let authorization = HeaderValue::from_str(&format!("Bearer {token}"))
                    .context("invalid Anthropic federation access token")?;
                attempt_headers.insert(reqwest::header::AUTHORIZATION, authorization);
                federation_cache_key = Some(key);
            }
            append_anthropic_beta(&mut attempt_headers, "oauth-2025-04-20")?;
        }
        let wire_headers = anthropic_wire_headers(&attempt_headers)?;

        let attempt = if let Some(transport) = options.http_transport.as_ref() {
            let deadline = tokio::time::Instant::now() + timeout;
            let send = transport.send(ProviderHttpRequest {
                method: ProviderHttpMethod::Post,
                url: endpoint.to_owned(),
                headers: wire_headers.clone(),
                body: Some(body.clone()),
                timeout_ms: Some(timeout_ms),
            });
            let result = match options.signal.as_ref() {
                Some(signal) => tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("Anthropic request was aborted"),
                    result = tokio::time::timeout_at(deadline, send) => result,
                },
                None => tokio::time::timeout_at(deadline, send).await,
            };
            match result {
                Ok(Ok(response)) => Ok(AnthropicResponse::Injected { response, deadline }),
                Ok(Err(error)) => Err((error, true)),
                Err(_) => Err((anyhow::anyhow!("Anthropic request timed out"), true)),
            }
        } else {
            let send = client
                .post(endpoint)
                .headers(attempt_headers)
                .body(body.clone())
                .timeout(timeout)
                .send();
            let result = match options.signal.as_ref() {
                Some(signal) => tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("Anthropic request was aborted"),
                    result = send => result,
                },
                None => send.await,
            };
            match result {
                Ok(response) => Ok(AnthropicResponse::Reqwest(response)),
                Err(error) => {
                    let retryable = !error.is_builder();
                    Err((
                        anyhow::Error::new(error).context("send Anthropic request"),
                        retryable,
                    ))
                }
            }
        };

        match attempt {
            Ok(response) if response.status() == 401 && federation_cache_key.is_some() => {
                if let Some(key) = federation_cache_key.as_deref() {
                    super::credentials::invalidate_anthropic_federation_token(key).await;
                }
                return Ok(response);
            }
            Ok(mut response) if response.is_retryable() && retry_index < max_retries => {
                let status = response.status();
                let error_body = response.read_all_body(options.signal.as_ref()).await?;
                let provider_error = anthropic_http_error_message(status, &error_body);
                let delay =
                    anthropic_retry_delay(&response, retry_index, options, &provider_error)?;
                retry_index += 1;
                retry::sleep_unless_aborted(delay, options.signal.as_ref(), ANTHROPIC_ABORTED)
                    .await?;
            }
            Ok(response) => return Ok(response),
            Err((_, true)) if retry_index < max_retries => {
                let delay = retry::backoff_delay(retry_index);
                retry_index += 1;
                retry::sleep_unless_aborted(delay, options.signal.as_ref(), ANTHROPIC_ABORTED)
                    .await?;
            }
            Err((error, _)) => return Err(error),
        }
    }
}

impl AnthropicProvider {
    /// Rates Pi uses when the response came from an allowed fallback model.
    ///
    /// `anthropic-messages.ts:954-976` swaps the cost model for the matching
    /// `compat.allowedFallbackModels` entry so a fallback reply is priced by the
    /// model that actually answered.
    pub(crate) fn fallback_cost(
        &self,
        response_model: &str,
    ) -> Option<crate::runtime::model_catalog::ModelCost> {
        if response_model == self.model {
            return None;
        }
        self.compat
            .as_ref()?
            .get("allowedFallbackModels")?
            .as_array()?
            .iter()
            .find(|fallback| {
                fallback.get("provider").and_then(Value::as_str) == Some(self.provider.as_str())
                    && fallback.get("model").and_then(Value::as_str) == Some(response_model)
            })
            .and_then(|fallback| fallback.get("cost"))
            .and_then(|cost| serde_json::from_value(cost.clone()).ok())
    }

    pub(crate) async fn complete_with_stream_events(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        self.complete_request(messages, system, tools, options, on_text, on_stream_event)
            .await
    }

    async fn complete_request(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        let api_key = options
            .api_key
            .as_ref()
            .map(|api_key| api_key.expose_secret())
            .unwrap_or(&self.api_key);
        let is_copilot = self.provider == "github-copilot";
        // Pi handles Copilot before the regular Anthropic OAuth path: its token
        // is an authToken (Bearer), even if its contents resemble an Anthropic
        // OAuth token.
        let uses_gateway_bearer = is_copilot || self.provider == super::vanora_api::ID;
        let is_oauth_token = !uses_gateway_bearer && api_key.contains("sk-ant-oat");
        let anthropic_auth_token = if self.provider == "anthropic" && api_key.is_empty() {
            provider_env_value(options, "ANTHROPIC_AUTH_TOKEN")
        } else {
            None
        };
        let federation = if self.provider == "anthropic"
            && api_key.is_empty()
            && anthropic_auth_token.is_none()
            && !has_auth_header(options.headers.as_ref())
        {
            anthropic_federation_config(&self.base_url, options)
        } else {
            None
        };
        let allow_empty_signature = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("allowEmptySignature"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let supports_images = self.model_record.as_ref().is_none_or(|model| {
            model
                .capabilities
                .input_modalities
                .iter()
                .any(|modality| modality == "image")
        });
        let supports_mid_conversation_effort = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("supportsMidConvoEffort"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut request_messages = anthropic_messages(
            messages,
            is_oauth_token,
            &self.provider,
            &self.model,
            allow_empty_signature,
            supports_images,
            supports_mid_conversation_effort
                .then_some(self.thinking_level_map.as_ref())
                .flatten(),
        );
        let cache_control = prompt_cache_control(self.compat.as_ref(), options);
        add_conversation_cache_control(&mut request_messages, cache_control.as_ref());
        // Later system messages only reach this point when the catalog model accepts them
        // natively; every other model receives them folded into the leading prompt.
        // Added and removed tools ride the same message as inline tool blocks
        // (anthropic-messages.ts:1640-1665).
        let supports_native_tool_changes = self.compat.as_ref().is_some_and(|compat| {
            compat
                .get("supportsMidConvoSystemMessages")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && compat
                    .get("supportsMidConvoToolChanges")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
        });
        let initial_tools = super::initial_tool_loadout(tools, options.mid_convo.as_deref());
        // Anthropic rejects a tool list where every tool is deferred, so native
        // changes require an initially active tool to anchor the placeholder.
        let native_tool_changes = supports_native_tool_changes && !initial_tools.is_empty();
        let supports_strict_tools = anthropic_supports_strict_tools(self.compat.as_ref());
        let supports_eager_tool_input_streaming =
            anthropic_supports_eager_tool_input_streaming(self.compat.as_ref());
        let disable_preferred_strict_tools =
            has_exceeded_strict_tool_limits(options.session_id.as_deref());
        let mut has_preferred_strict_tools = false;
        if let Some(updates) = options.mid_convo.as_ref() {
            for update in updates {
                let mut blocks = Vec::new();
                let text = super::render_mid_convo_update(update);
                if !text.is_empty() {
                    blocks.push(json!({"type": "text", "text": text}));
                }
                if native_tool_changes {
                    let redefined = update
                        .tools_added
                        .iter()
                        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
                        .collect::<Vec<_>>();
                    for removed in &update.tools_removed {
                        // A new definition under the same name replaces the old one.
                        if redefined.contains(&removed.as_str()) {
                            continue;
                        }
                        let name = if is_oauth_token {
                            claude_code_tool_name(removed)
                        } else {
                            removed.clone()
                        };
                        blocks.push(json!({
                            "type": "tool_removal",
                            "tool": {"type": "tool_reference", "name": name}
                        }));
                    }
                    for declaration in &update.tools_added {
                        let tool = super::tool_spec_from_declaration(declaration)?;
                        let (definition, can_fallback) = anthropic_tool_definition(
                            &tool,
                            is_oauth_token,
                            supports_strict_tools,
                            supports_eager_tool_input_streaming,
                            disable_preferred_strict_tools,
                        )?;
                        has_preferred_strict_tools |= can_fallback;
                        blocks.push(json!({
                            "type": "tool_addition",
                            "tool": {"type": "tool_definition", "definition": definition}
                        }));
                    }
                }
                if !blocks.is_empty() {
                    request_messages.push(json!({"role": "system", "content": blocks}));
                }
            }
        }
        // Native tool changes keep the request-level list fixed at the initial
        // loadout so the cached prefix survives every later tool change.
        let request_tools = if native_tool_changes {
            initial_tools.as_slice()
        } else {
            tools
        };
        let mut preferred_fallback_schemas = Vec::with_capacity(request_tools.len());
        let mut tool_definitions = Vec::with_capacity(request_tools.len());
        for tool in request_tools {
            let (definition, can_fallback) = anthropic_tool_definition(
                tool,
                is_oauth_token,
                supports_strict_tools,
                supports_eager_tool_input_streaming,
                disable_preferred_strict_tools,
            )?;
            has_preferred_strict_tools |= can_fallback;
            preferred_fallback_schemas.push(can_fallback.then(|| {
                (
                    if is_oauth_token {
                        claude_code_tool_name(&tool.name)
                    } else {
                        tool.name.to_owned()
                    },
                    anthropic_tool_schema(&tool.input_schema),
                )
            }));
            tool_definitions.push(definition);
        }
        let supports_cache_control_on_tools = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("supportsCacheControlOnTools"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if let (Some(last_tool), Some(cache_control)) = (
            tool_definitions
                .last_mut()
                .filter(|_| supports_cache_control_on_tools),
            &cache_control,
        ) {
            last_tool["cache_control"] = cache_control.clone();
        }
        if native_tool_changes {
            tool_definitions.push(deferred_tool_placeholder());
        }
        let model_max_tokens = self.max_output_tokens.unwrap_or(UNKNOWN_MODEL_MAX_TOKENS);
        let mut request_body = json!({
            "model": self.model,
            "messages": request_messages,
            "max_tokens": options
                .max_tokens
                .map(|max_tokens| u64::from(max_tokens.max(1)))
                .unwrap_or(model_max_tokens),
            "stream": true
        });
        let model_supports_reasoning = self
            .model_record
            .as_ref()
            .map(|model| model.capabilities.reasoning)
            // Custom, unlisted models have no capability metadata. Preserve the
            // existing explicit-reasoning behavior for those model IDs.
            .unwrap_or(true);
        let allowed_fallbacks = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("allowedFallbackModels"))
            .and_then(Value::as_array)
            .map(|fallbacks| {
                fallbacks
                    .iter()
                    .filter_map(|fallback| {
                        fallback
                            .get("model")
                            .and_then(Value::as_str)
                            .map(|model| json!({"model": model}))
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|fallbacks| !fallbacks.is_empty());
        if let Some(fallbacks) = &allowed_fallbacks {
            request_body["fallbacks"] = json!(fallbacks);
        }
        // Pi fits the thinking-adjusted ceiling into the context window a second time
        // (anthropic-messages.ts:1244), so the clamp needs the window and the input
        // estimate the base options were already fitted with. A window of 0 means the
        // catalog has no record for the model, where Pi's `model.contextWindow <= 0`
        // branch makes the clamp a no-op.
        let model_context_window = self
            .model_record
            .as_ref()
            .map_or(0, |model| model.context_window);
        let context_tokens = if model_context_window > 0 {
            estimate::estimate_context_tokens(messages, system, tools)
        } else {
            0
        };
        apply_generation_options(ApplyGenerationOptionsParams {
            request_body: &mut request_body,
            model_max_tokens,
            model_context_window,
            context_tokens,
            compat: self.compat.as_ref(),
            thinking_level_map: self.thinking_level_map.as_ref(),
            model_supports_reasoning,
            options,
        })?;
        if is_oauth_token || !system.is_empty() {
            let mut system_blocks = Vec::new();
            if is_oauth_token {
                let mut block = json!({
                    "type": "text",
                    "text": "You are Claude Code, Anthropic's official CLI for Claude."
                });
                if let Some(cache_control) = &cache_control {
                    block["cache_control"] = cache_control.clone();
                }
                system_blocks.push(block);
            }
            if !system.is_empty() {
                let mut block = json!({
                    "type": "text",
                    "text": system
                });
                if let Some(cache_control) = &cache_control {
                    block["cache_control"] = cache_control.clone();
                }
                system_blocks.push(block);
            }
            request_body["system"] = Value::Array(system_blocks);
        }
        if !tool_definitions.is_empty() {
            request_body["tools"] = Value::Array(tool_definitions);
        }
        if let Some(tool_choice) = &options.tool_choice {
            request_body["tool_choice"] = anthropic_tool_choice(tool_choice);
        }

        if let Some(user_id) = options
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("user_id"))
            .filter(|user_id| user_id.is_string())
        {
            request_body["metadata"] = json!({"user_id": user_id});
        }
        // Only a request offering a preferred strict tool can retry with the
        // non-strict fallback, so only then keep a copy of the pre-hook body.
        let request_body_before_payload_hook =
            has_preferred_strict_tools.then(|| request_body.clone());

        let call_context = ProviderCallContext {
            provider: self.provider.clone(),
            api: "anthropic-messages".to_owned(),
            model: self.model.clone(),
        };
        if options
            .signal
            .as_ref()
            .is_some_and(crate::runtime::CancellationToken::is_cancelled)
        {
            bail!("Anthropic request was aborted");
        }
        super::request::apply_on_payload_hook(
            options.on_payload.as_ref(),
            &mut request_body,
            &call_context,
        )
        .await?;
        super::cache_trace::request(options, &call_context, &request_body);
        // Pi's Anthropic adapter always sends a streaming request, including when
        // an onPayload hook returns a replacement payload.
        request_body["stream"] = json!(true);

        let endpoint = format!(
            "{}/messages",
            super::resolve_cloudflare_placeholders(&self.base_url, options.env.as_ref())
        );
        let thread_session_id = (cache_control.is_some()
            && anthropic_supports_message_threads(&self.base_url, self.compat.as_ref()))
        .then_some(options.session_id.as_deref())
        .flatten()
        .filter(|session_id| !session_id.is_empty());
        let mut request_headers = HeaderMap::new();
        insert_anthropic_header(&mut request_headers, "accept", "application/json")?;
        insert_anthropic_header(&mut request_headers, "anthropic-version", ANTHROPIC_VERSION)?;
        insert_anthropic_header(
            &mut request_headers,
            "anthropic-dangerous-direct-browser-access",
            "true",
        )?;
        let mut beta_features = Vec::new();
        if is_oauth_token {
            beta_features.extend(OAUTH_BETAS.split(',').map(str::to_owned));
        }
        if !supports_eager_tool_input_streaming && !tools.is_empty() {
            beta_features.push(FINE_GRAINED_TOOL_STREAMING_BETA.to_owned());
        }
        let force_adaptive_thinking = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("forceAdaptiveThinking"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if model_supports_reasoning
            && options.reasoning.is_some()
            && options.interleaved_thinking.unwrap_or(true)
            && !force_adaptive_thinking
        {
            beta_features.push(INTERLEAVED_THINKING_BETA.to_owned());
        }
        if allowed_fallbacks.is_some() {
            beta_features.push(SERVER_SIDE_FALLBACK_BETA.to_owned());
        }
        let supports_mid_conversation_effort = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("supportsMidConvoEffort"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if supports_mid_conversation_effort {
            beta_features.push(MID_CONVERSATION_OUTPUT_CONFIG_BETA.to_owned());
            beta_features.push(THINKING_BINDING_CONTROLS_BETA.to_owned());
        }
        if native_tool_changes {
            beta_features.push(INLINE_TOOLS_BETA.to_owned());
        }
        if thread_session_id.is_some() {
            beta_features.push(MESSAGE_THREADS_BETA.to_owned());
        }
        if !beta_features.is_empty() {
            insert_anthropic_header(
                &mut request_headers,
                "anthropic-beta",
                &beta_features.join(","),
            )?;
        }
        if uses_gateway_bearer {
            if !api_key.is_empty() {
                insert_anthropic_header(
                    &mut request_headers,
                    "authorization",
                    &format!("Bearer {api_key}"),
                )?;
            } else if !has_auth_header(options.headers.as_ref()) {
                bail!("No API key for provider: {}", call_context.provider);
            }
        } else if is_oauth_token {
            insert_anthropic_header(
                &mut request_headers,
                "authorization",
                &format!("Bearer {api_key}"),
            )?;
            insert_anthropic_header(
                &mut request_headers,
                "user-agent",
                &format!("claude-cli/{CLAUDE_CODE_VERSION}"),
            )?;
            insert_anthropic_header(&mut request_headers, "x-app", "cli")?;
        } else if let Some(auth_token) = anthropic_auth_token.as_deref() {
            insert_anthropic_header(
                &mut request_headers,
                "authorization",
                &format!("Bearer {auth_token}"),
            )?;
        } else if !api_key.is_empty() {
            insert_anthropic_header(&mut request_headers, "x-api-key", api_key)?;
        } else if federation.is_none() && !has_auth_header(options.headers.as_ref()) {
            bail!("No API key for provider: {}", call_context.provider);
        }
        if !is_oauth_token {
            for (name, value) in anthropic_identity_headers(
                &self.provider,
                &self.base_url,
                options.identity.as_ref(),
            )? {
                let Some(name) = name else { continue };
                request_headers.insert(name, value);
            }
            if !is_copilot
                && let Some((header, session_id)) = anthropic_session_affinity(
                    &self.provider,
                    &self.base_url,
                    self.compat.as_ref(),
                    options.session_id.as_deref(),
                    cache_control.is_some(),
                )
            {
                insert_anthropic_header(&mut request_headers, header, session_id)?;
            }
        }
        for (name, value) in &self.model_headers {
            request_headers.insert(name.clone(), value.clone());
        }
        // Pi wraps all OpenCode provider API adapters with this per-session
        // routing header. A caller-supplied key suppresses the default, even
        // when its value is null; concrete caller headers are merged below.
        let has_opencode_session_override = options.headers.as_ref().is_some_and(|overrides| {
            overrides
                .keys()
                .any(|name| name.eq_ignore_ascii_case("x-opencode-session"))
        });
        if matches!(self.provider.as_str(), "opencode" | "opencode-go")
            && !has_opencode_session_override
            && let Some(session_id) = options
                .session_id
                .as_deref()
                .filter(|session_id| !session_id.is_empty())
        {
            insert_anthropic_header(&mut request_headers, "x-opencode-session", session_id)?;
        }
        if is_copilot {
            let initiator = if messages.last().is_some_and(|message| {
                !matches!(
                    message,
                    Message::User(_) | Message::UserAt { .. } | Message::UserWithImages { .. }
                )
            }) {
                "agent"
            } else {
                "user"
            };
            insert_anthropic_header(&mut request_headers, "X-Initiator", initiator)?;
            insert_anthropic_header(&mut request_headers, "Openai-Intent", "conversation-edits")?;
            let has_images = messages.iter().any(|message| {
                matches!(message, Message::UserWithImages { images, .. } if images.iter().any(|image| image.kind == "image"))
            });
            if has_images {
                insert_anthropic_header(&mut request_headers, "Copilot-Vision-Request", "true")?;
            }
        }
        if let Some(headers) = options.headers.as_ref() {
            for (name, value) in headers {
                let name = HeaderName::from_bytes(name.as_bytes())
                    .with_context(|| format!("invalid Anthropic request header name {name:?}"))?;
                let Some(value) = value else {
                    request_headers.remove(name);
                    continue;
                };
                let value = HeaderValue::from_str(value).with_context(|| {
                    format!("invalid value for Anthropic request header {name}")
                })?;
                request_headers.insert(name, value);
            }
        }
        // reqwest's `.json()` adds this default after headers are merged. Add it
        // explicitly so the injected transport sees the same wire request.
        if !request_headers.contains_key("content-type") {
            insert_anthropic_header(&mut request_headers, "content-type", "application/json")?;
        }
        let timeout_ms = options.timeout_ms.unwrap_or(ANTHROPIC_DEFAULT_TIMEOUT_MS);
        let beta_features = anthropic_beta_features(&request_headers)?;
        let mut prepared_thread = if options.disable_continuation != Some(true) {
            if let Some(session_id) = thread_session_id {
                prepare_anthropic_thread_request(
                    session_id,
                    &self.provider,
                    &endpoint,
                    &request_body,
                    &beta_features,
                )?
            } else {
                None
            }
        } else {
            None
        };
        let mut response = send_anthropic_body(
            &self.client,
            &endpoint,
            &request_headers,
            timeout_ms,
            anthropic_request_body(&request_body, prepared_thread.as_ref()),
            options,
            federation.as_ref(),
        )
        .await?;
        let mut strict_fallback_used = false;
        let mut thread_fallback_used = false;
        loop {
            if (200..300).contains(&response.status()) {
                break;
            }
            let status = response.status();
            let error_body = match response.read_all_body(options.signal.as_ref()).await {
                Ok(body) => body,
                Err(error)
                    if options
                        .signal
                        .as_ref()
                        .is_some_and(crate::runtime::CancellationToken::is_cancelled) =>
                {
                    return Err(error);
                }
                Err(_) => String::new(),
            };
            if !strict_fallback_used
                && has_preferred_strict_tools
                && anthropic_strict_tool_limit_error(status, &error_body)
                && let Some(request_body_before_payload_hook) =
                    request_body_before_payload_hook.as_ref()
                && let Some(fallback_full_body) = anthropic_preferred_tool_fallback_body(
                    request_body_before_payload_hook,
                    &preferred_fallback_schemas,
                )?
            {
                strict_fallback_used = true;
                mark_strict_tool_limits_exceeded(options.session_id.as_deref());
                request_body = fallback_full_body;
                super::request::apply_on_payload_hook(
                    options.on_payload.as_ref(),
                    &mut request_body,
                    &call_context,
                )
                .await?;
                // Pi rebuilds the downgraded request and invokes onPayload again before retrying.
                request_body["stream"] = json!(true);
                // The downgraded body cannot continue the old thread; start a new one.
                if let Some(prepared) = prepared_thread.as_mut() {
                    prepared.continuation = None;
                }
                response = send_anthropic_body(
                    &self.client,
                    &endpoint,
                    &request_headers,
                    timeout_ms,
                    anthropic_request_body(&request_body, prepared_thread.as_ref()),
                    options,
                    federation.as_ref(),
                )
                .await?;
                continue;
            }

            let fallback = if thread_fallback_used {
                None
            } else {
                prepared_thread
                    .as_ref()
                    .and_then(|_| anthropic_thread_fallback(status, &error_body))
            };
            match fallback {
                Some(AnthropicThreadFallback::StartNew) => {
                    thread_fallback_used = true;
                    // `request_body` is still the full payload, so a new thread
                    // only needs to stop sending the continuation suffix.
                    let prepared = prepared_thread
                        .as_mut()
                        .context("Anthropic thread fallback lost its request")?;
                    prepared.continuation = None;
                    response = send_anthropic_body(
                        &self.client,
                        &endpoint,
                        &request_headers,
                        timeout_ms,
                        anthropic_request_body(&request_body, prepared_thread.as_ref()),
                        options,
                        federation.as_ref(),
                    )
                    .await?;
                }
                Some(AnthropicThreadFallback::Disable) => {
                    thread_fallback_used = true;
                    let prepared = prepared_thread
                        .as_ref()
                        .context("Anthropic thread fallback lost its request")?;
                    let session_id = prepared.session_id.clone();
                    response = send_anthropic_body(
                        &self.client,
                        &endpoint,
                        &request_headers,
                        timeout_ms,
                        AnthropicRequestBody::AsIs(&request_body),
                        options,
                        federation.as_ref(),
                    )
                    .await?;
                    set_anthropic_thread_state(&session_id, AnthropicThreadState::Off);
                    prepared_thread = None;
                }
                None => bail!("{}", anthropic_http_error_message(status, &error_body)),
            }
        }
        if let Some(hook) = options.on_response.as_ref() {
            hook(&response.metadata(), &call_context).await?;
        }
        // The response headers are in hand, so the assistant stream has started
        // even if the first SSE payload never arrives or fails to parse.
        on_stream_event(AssistantStreamEvent::Start)?;
        let mut text = String::new();
        let mut calls = Vec::<PartialToolCall>::new();
        let mut open_blocks = BTreeMap::<usize, OpenBlock>::new();
        let mut usage: Option<ProviderUsage> = None;
        let mut stop_reason = None;
        let mut stop_error_message = None;
        let mut raw_stop_reason = None;
        let mut response_id = None;
        let mut response_model = None;
        let mut response_model_matches = true;
        let mut content = Vec::<PiAssistantContent>::new();
        let mut tool_content_indices = Vec::<usize>::new();
        let mut saw_message_start = false;
        let mut saw_message_stop = false;
        let mut saw_output_content = false;
        let mut input_transformations: Option<Vec<Value>> = None;
        let is_openrouter = self.provider == "openrouter"
            || self.base_url.to_ascii_lowercase().contains("openrouter.ai");
        let stream_result = stream_anthropic_sse(
            response,
            options.signal.as_ref(),
            options,
            &call_context,
            |sse_event, data, payload| {
            if sse_event == "error" {
                // Pi throws the SSE data field as-is for `event: error`, even when
                // it contains valid JSON with a nested `error.message`.
                bail!("{data}");
            }
            if sse_event.is_empty() || !ANTHROPIC_MESSAGE_EVENTS.contains(&sse_event) {
                return Ok(());
            }
            let event_type = payload
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or(sse_event);
            match event_type {
                "message_start" => {
                    saw_message_start = true;
                    usage = Some(ProviderUsage { cache_read_unreported:true, cache_write_unreported:true, ..Default::default() });
                    if let Some(message) = payload.get("message") {
                        response_id = message.get("id").and_then(Value::as_str).map(str::to_owned);
                        if let Some(transformations) =
                            message.get("input_transformations").and_then(Value::as_array)
                        {
                            input_transformations = Some(transformations.clone());
                        }
                        if let Some(response_model_value) =
                            message.get("model").and_then(Value::as_str)
                        {
                            response_model_matches = response_model_value == self.model.as_str();
                            if !response_model_matches {
                                response_model = Some(response_model_value.to_owned());
                            }
                        }
                        if let Some(raw_usage) = message.get("usage") {
                            update_usage(&mut usage, raw_usage, is_openrouter);
                        }
                    }
                }
                "message_delta" => {
                    if let Some(transformations) =
                        payload.get("input_transformations").and_then(Value::as_array)
                    {
                        input_transformations = Some(transformations.clone());
                    }
                    if let Some(raw_usage) = payload.get("usage") {
                        update_usage(&mut usage, raw_usage, is_openrouter);
                    }
                    if let Some(raw_reason) = payload
                        .get("delta")
                        .and_then(|delta| delta.get("stop_reason"))
                        .and_then(Value::as_str)
                    {
                        raw_stop_reason = Some(raw_reason.to_owned());
                        let details = payload
                            .get("delta")
                            .and_then(|delta| delta.get("stop_details"));
                        let (mapped_reason, error_message) = map_stop_reason(raw_reason, details)?;
                        stop_reason = Some(mapped_reason);
                        stop_error_message = error_message;
                    }
                }
                "content_block_start" => {
                    let index = payload
                        .get("index")
                        .and_then(Value::as_u64)
                        .context("Anthropic content block is missing its index")?
                        as usize;
                    if let Some(block) = payload.get("content_block") {
                        match block.get("type").and_then(Value::as_str) {
                            Some("fallback") => {
                                if saw_output_content {
                                    bail!("Anthropic performed an unsupported mid-output model fallback");
                                }
                            }
                            Some("tool_use") => {
                                let id = block
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .context("Anthropic tool use is missing its ID")?;
                                let name = block
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .context("Anthropic tool use is missing its name")?;
                                let initial_arguments = block
                                    .get("input")
                                    .and_then(Value::as_object)
                                    .cloned()
                                    .unwrap_or_default();
                                let call_index = calls.len();
                                calls.push(PartialToolCall {
                                    id: id.to_owned(),
                                    name: if is_oauth_token {
                                        local_tool_name(name, tools)
                                    } else {
                                        name.to_owned()
                                    },
                                    arguments: ToolCallArgumentsStream::default(),
                                    has_initial_input: block["input"].is_object(),
                                    initial_arguments: initial_arguments.clone(),
                                    complete: false,
                                });
                                let content_index = content.len();
                                content.push(PiAssistantContent::ToolCall(PiToolCall {
                                    id: id.to_owned(),
                                    name: calls[call_index].name.clone(),
                                    arguments: initial_arguments.clone(),
                                    thought_signature: None,
                                    namespace: None,
                                    arguments_error: None,
                                }));
                                tool_content_indices.push(content_index);
                                open_blocks.insert(index, OpenBlock::Tool(call_index));
                                let start_arguments = if initial_arguments.is_empty() {
                                    String::new()
                                } else {
                                    Value::Object(initial_arguments).to_string()
                                };
                                on_stream_event(AssistantStreamEvent::ToolCallStart {
                                    content_index: index,
                                    id: calls[call_index].id.clone(),
                                    name: calls[call_index].name.clone(),
                                    arguments: start_arguments,
                                })?;
                                saw_output_content = true;
                            }
                            Some("text") => {
                                let content_index = content.len();
                                content.push(PiAssistantContent::Text(PiTextContent {
                                    text: block
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_owned(),
                                    text_signature: None,
                                }));
                                open_blocks.insert(index, OpenBlock::Text(content_index));
                                on_stream_event(AssistantStreamEvent::TextStart {
                                    content_index: index,
                                })?;
                                saw_output_content = true;
                                if let Some(initial_text) =
                                    block.get("text").and_then(Value::as_str)
                                    && !initial_text.is_empty()
                                {
                                    text.push_str(initial_text);
                                    on_text(initial_text)?;
                                }
                            }
                            Some("thinking") => {
                                let content_index = content.len();
                                content.push(PiAssistantContent::Thinking(PiThinkingContent {
                                    thinking: block
                                        .get("thinking")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_owned(),
                                    thinking_signature: Some(
                                        block
                                            .get("signature")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default()
                                            .to_owned(),
                                    ),
                                    redacted: None,
                                }));
                                open_blocks.insert(index, OpenBlock::Thinking(content_index));
                                on_stream_event(AssistantStreamEvent::ThinkingStart {
                                    content_index: index,
                                })?;
                                saw_output_content = true;
                            }
                            Some("redacted_thinking") => {
                                let content_index = content.len();
                                content.push(PiAssistantContent::Thinking(PiThinkingContent {
                                    thinking: "[Reasoning redacted]".to_owned(),
                                    thinking_signature: block
                                        .get("data")
                                        .and_then(Value::as_str)
                                        .map(str::to_owned),
                                    redacted: Some(true),
                                }));
                                open_blocks.insert(index, OpenBlock::Thinking(content_index));
                                on_stream_event(AssistantStreamEvent::ThinkingStart {
                                    content_index: index,
                                })?;
                                saw_output_content = true;
                            }
                            _ => {}
                        }
                    }
                }
                "content_block_delta" => {
                    let index = payload
                        .get("index")
                        .and_then(Value::as_u64)
                        .context("Anthropic content block delta is missing its index")?
                        as usize;
                    let delta = payload
                        .get("delta")
                        .context("Anthropic content block delta is missing data")?;
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta")
                            if matches!(open_blocks.get(&index), Some(OpenBlock::Text(_))) =>
                        {
                            if let Some(text_delta) = delta.get("text").and_then(Value::as_str) {
                                text.push_str(text_delta);
                                if let Some(OpenBlock::Text(content_index)) =
                                    open_blocks.get(&index)
                                    && let Some(PiAssistantContent::Text(block)) =
                                        content.get_mut(*content_index)
                                {
                                    block.text.push_str(text_delta);
                                }
                                on_text(text_delta)?;
                                on_stream_event(AssistantStreamEvent::TextDelta {
                                    content_index: index,
                                    delta: text_delta.to_owned(),
                                })?;
                            }
                        }
                        Some("thinking_delta") => {
                            if let Some(OpenBlock::Thinking(content_index)) =
                                open_blocks.get(&index)
                                && let Some(thinking) = delta
                                    .get("thinking")
                                    .and_then(Value::as_str)
                                && let Some(PiAssistantContent::Thinking(block)) =
                                    content.get_mut(*content_index)
                            {
                                block.thinking.push_str(thinking);
                                on_stream_event(AssistantStreamEvent::ThinkingDelta {
                                    content_index: index,
                                    delta: thinking.to_owned(),
                                })?;
                            }
                        }
                        Some("signature_delta") => {
                            if let Some(OpenBlock::Thinking(content_index)) =
                                open_blocks.get(&index)
                                && let Some(signature) = delta
                                    .get("signature")
                                    .and_then(Value::as_str)
                                && let Some(PiAssistantContent::Thinking(block)) =
                                    content.get_mut(*content_index)
                            {
                                let current = block.thinking_signature.get_or_insert_with(String::new);
                                current.push_str(signature);
                            }
                        }
                        Some("input_json_delta") => {
                            let Some(OpenBlock::Tool(call_index)) = open_blocks.get(&index) else {
                                return Ok(());
                            };
                            let partial = calls
                                .get_mut(*call_index)
                                .context("Anthropic tool content block index is invalid")?;
                            let fragment = delta
                                .get("partial_json")
                                .and_then(Value::as_str)
                                .context("Anthropic tool delta is missing partial_json")?;
                            partial.arguments.append(fragment);
                            let arguments = merge_tool_arguments(
                                &partial.initial_arguments,
                                partial.arguments.partial(),
                            );
                            if let Some(content_index) = tool_content_indices.get(*call_index)
                                && let Some(PiAssistantContent::ToolCall(block)) =
                                    content.get_mut(*content_index)
                            {
                                block.arguments = arguments;
                                block.arguments_error = None;
                            }
                            on_stream_event(AssistantStreamEvent::ToolCallDelta {
                                content_index: index,
                                delta: fragment.to_owned(),
                            })?;
                        }
                        _ => {}
                    }
                }
                "content_block_stop" => {
                    let index = payload
                        .get("index")
                        .and_then(Value::as_u64)
                        .context("Anthropic content block stop is missing its index")?
                        as usize;
                    match open_blocks.remove(&index) {
                        Some(OpenBlock::Text(content_index)) => {
                            let block_content = match content.get(content_index) {
                                Some(PiAssistantContent::Text(block)) => block.text.clone(),
                                _ => String::new(),
                            };
                            on_stream_event(AssistantStreamEvent::TextEnd {
                                content_index: index,
                                content: block_content,
                            })?;
                        }
                        Some(OpenBlock::Thinking(content_index)) => {
                            let block_content = match content.get(content_index) {
                                Some(PiAssistantContent::Thinking(block)) => block.thinking.clone(),
                                _ => String::new(),
                            };
                            on_stream_event(AssistantStreamEvent::ThinkingEnd {
                                content_index: index,
                                content: block_content,
                            })?;
                        }
                        Some(OpenBlock::Tool(call_index)) => {
                            if let Some(call) = calls.get_mut(call_index) {
                                call.complete = true;
                                let (arguments, arguments_error) = call.finalized_arguments();
                                if let Some(content_index) = tool_content_indices.get(call_index)
                                    && let Some(PiAssistantContent::ToolCall(block)) =
                                        content.get_mut(*content_index)
                                {
                                    block.arguments =
                                        arguments.as_object().cloned().unwrap_or_default();
                                    block.arguments_error = arguments_error.clone();
                                }
                                on_stream_event(AssistantStreamEvent::ToolCallEnd {
                                    content_index: index,
                                    id: call.id.clone(),
                                    name: call.name.clone(),
                                    arguments,
                                    arguments_error,
                                })?;
                            }
                        }
                        None => {}
                    }
                }
                "message_stop" => saw_message_stop = true,
                _ => {}
            }
            Ok(())
            },
        )
        .await;
        let mut stream_error = stream_result
            .as_ref()
            .err()
            .map(|error| format!("{error:#}"));
        if stream_error.is_none() && saw_message_start && !saw_message_stop {
            stream_error = Some("Anthropic stream ended before message_stop".to_owned());
        }
        if stream_error.is_none() && stop_reason.is_none() {
            stream_error = Some("Anthropic stream ended without a stop reason".to_owned());
        }
        if options
            .signal
            .as_ref()
            .is_some_and(crate::runtime::CancellationToken::is_cancelled)
        {
            stop_reason = Some("aborted".to_owned());
            if stream_error.is_none() {
                stream_error = Some("Request was aborted".to_owned());
            }
        } else if stream_error.is_some() {
            stop_reason = Some("error".to_owned());
        }
        if let Some(error) = stream_error {
            stop_error_message = Some(error);
        }
        let stop_reason = stop_reason.unwrap_or_else(|| "error".to_owned());
        let should_record_thread =
            response_model_matches && !matches!(stop_reason.as_str(), "error" | "aborted");
        let tool_calls = calls
            .into_iter()
            .enumerate()
            .map(|(call_index, partial)| {
                let tool_call = partial.finish()?;
                let content_index = tool_content_indices
                    .get(call_index)
                    .copied()
                    .context("Anthropic tool content index is missing")?;
                let PiAssistantContent::ToolCall(content_call) = content
                    .get_mut(content_index)
                    .context("Anthropic tool content index is invalid")?
                else {
                    bail!("Anthropic tool content index does not refer to a tool call");
                };
                content_call.arguments = tool_call.input.as_object().cloned().unwrap_or_default();
                content_call.arguments_error = tool_call.arguments_error.clone();
                Ok(tool_call)
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(usage) = &mut usage {
            update_total_tokens(usage);
        }
        // Pi attaches input-transformation diagnostics only to completed
        // responses; error and aborted outputs carry none.
        let diagnostics = if matches!(stop_reason.as_str(), "error" | "aborted") {
            Vec::new()
        } else {
            anthropic_input_transformation_diagnostics(input_transformations.as_deref())
        };
        let completion = Completion {
            text,
            tool_calls,
            usage,
            cost_multiplier: None,
            stop_reason: Some(stop_reason),
            response_id,
            content,
            response_model,
            raw_stop_reason,
            error_message: stop_error_message,
            stream_error: stream_result.err(),
            diagnostics,
            ..Completion::default()
        };
        if should_record_thread
            && options.disable_continuation != Some(true)
            && let Some(prepared) = prepared_thread.as_ref()
        {
            record_anthropic_thread_reply(RecordAnthropicThreadReplyParams {
                session_id: &prepared.session_id,
                provider: &self.provider,
                model: &self.model,
                endpoint: &endpoint,
                request_body: &request_body,
                beta_features: &prepared.beta_features,
                completion: &completion,
                is_oauth_token,
                allow_empty_signature,
            })?;
        }
        Ok(completion)
    }
}

fn anthropic_input_transformation_diagnostics(
    transformations: Option<&[Value]>,
) -> Vec<PiAssistantMessageDiagnostic> {
    let Some(transformations) =
        transformations.filter(|transformations| !transformations.is_empty())
    else {
        return Vec::new();
    };
    let transformations = transformations
        .iter()
        .map(|transformation| {
            let mut mapped = Map::new();
            for key in ["type", "path", "reason"] {
                if let Some(value) = transformation.get(key).filter(|value| !value.is_null()) {
                    mapped.insert(key.to_owned(), value.clone());
                }
            }
            Value::Object(mapped)
        })
        .collect::<Vec<_>>();
    let mut details = Map::new();
    details.insert("transformations".to_owned(), Value::Array(transformations));
    vec![PiAssistantMessageDiagnostic {
        r#type: "anthropic_input_transformations".to_owned(),
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64),
        error: None,
        details: Some(details),
    }]
}

fn anthropic_messages(
    messages: &[Message],
    is_oauth_token: bool,
    provider: &str,
    model: &str,
    allow_empty_signature: bool,
    supports_images: bool,
    historical_effort: Option<&BTreeMap<String, Option<String>>>,
) -> Vec<Value> {
    let mut result = Vec::new();
    let mut pending_tool_calls = Vec::<String>::new();
    let mut existing_tool_result_ids = HashSet::<String>::new();
    let mut tool_call_ids = HashMap::<String, String>::new();
    let mut last_wire_message_is_tool_result = false;

    let append_tool_results =
        |result: &mut Vec<Value>, blocks: Vec<Value>, last_is_tool_result: &mut bool| {
            if blocks.is_empty() {
                return;
            }
            if *last_is_tool_result
                && let Some(last_message) = result.last_mut()
                && let Some(content) = last_message
                    .get_mut("content")
                    .and_then(Value::as_array_mut)
            {
                content.extend(blocks);
            } else {
                result.push(json!({"role": "user", "content": blocks}));
            }
            *last_is_tool_result = true;
        };

    let close_pending_tool_calls =
        |result: &mut Vec<Value>,
         pending: &mut Vec<String>,
         existing: &mut HashSet<String>,
         last_is_tool_result: &mut bool| {
            let mut synthetic = Vec::new();
            for id in pending.drain(..) {
                if !existing.contains(&id) {
                    synthetic.push(json!({
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": "No result provided",
                        "is_error": true
                    }));
                }
            }
            existing.clear();
            append_tool_results(result, synthetic, last_is_tool_result);
        };

    let mut dropped_tool_call_ids = std::collections::HashSet::<String>::new();
    let mut after_dropped_assistant = false;

    let mut index = 0;
    while index < messages.len() {
        match &messages[index] {
            Message::Developer { text, .. } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                    &mut last_wire_message_is_tool_result,
                );
                last_wire_message_is_tool_result = false;
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
                result.push(json!({
                    "role": "user",
                    "content": crate::runtime::model::developer_turn_text(text)
                }));
                index += 1;
            }
            Message::User(content)
            | Message::UserAt { text: content, .. }
            | Message::Notification { text: content, .. } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                    &mut last_wire_message_is_tool_result,
                );
                last_wire_message_is_tool_result = false;
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
                if !anthropic_js_trim(content).is_empty() {
                    result.push(json!({"role": "user", "content": messages[index].text_for_provider(content)}));
                }
                index += 1;
            }
            Message::UserWithImages { text, images, .. } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                    &mut last_wire_message_is_tool_result,
                );
                last_wire_message_is_tool_result = false;
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
                let mut content = Vec::new();
                if !anthropic_js_trim(text).is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
                if supports_images {
                    if content.is_empty() && !images.is_empty() {
                        content.push(json!({"type": "text", "text": "(see attached image)"}));
                    }
                    for image in images {
                        content.push(json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": image.mime_type,
                                "data": image.data
                            }
                        }));
                    }
                } else if !images.is_empty() {
                    // Pi's `downgradeUnsupportedImages` collapses a run of user images
                    // into one text placeholder for models that do not accept images
                    // (transform-messages.ts:62-88, applied at :101).
                    content.push(json!({
                        "type": "text",
                        "text": "(image omitted: model does not support images)"
                    }));
                }
                if !content.is_empty() {
                    result.push(json!({"role": "user", "content": content}));
                    last_wire_message_is_tool_result = false;
                }
                index += 1;
            }
            Message::Assistant {
                text,
                tool_calls,
                stop_reason,
                replay,
                ..
            } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                    &mut last_wire_message_is_tool_result,
                );
                last_wire_message_is_tool_result = false;
                if matches!(stop_reason.as_deref(), Some("error" | "aborted")) {
                    for call in tool_calls {
                        dropped_tool_call_ids.insert(call.id.clone());
                        dropped_tool_call_ids.insert(normalize_tool_call_id(&call.id));
                    }
                    if let Some(replay) = replay {
                        for block in &replay.content {
                            if let PiAssistantContent::ToolCall(call) = block {
                                dropped_tool_call_ids.insert(call.id.clone());
                                dropped_tool_call_ids.insert(normalize_tool_call_id(&call.id));
                            }
                        }
                    }
                    after_dropped_assistant = true;
                    index += 1;
                    continue;
                }
                after_dropped_assistant = false;
                let mut content = Vec::new();
                if let Some(replay) = replay {
                    let is_same_source = replay.provider == provider
                        && replay.api == "anthropic-messages"
                        && replay.model == model;
                    for block in &replay.content {
                        match block {
                            PiAssistantContent::Text(block) => {
                                if !anthropic_js_trim(&block.text).is_empty() {
                                    content.push(json!({"type": "text", "text": block.text}));
                                }
                            }
                            PiAssistantContent::Thinking(block) if is_same_source => {
                                if block.redacted == Some(true) {
                                    content.push(json!({
                                        "type": "redacted_thinking",
                                        "data": block.thinking_signature.as_deref().unwrap_or_default()
                                    }));
                                    continue;
                                }
                                let signature = block
                                    .thinking_signature
                                    .as_deref()
                                    .filter(|signature| !anthropic_js_trim(signature).is_empty());
                                if anthropic_js_trim(&block.thinking).is_empty()
                                    && signature.is_none()
                                {
                                    continue;
                                }
                                if let Some(signature) = signature {
                                    content.push(json!({
                                        "type": "thinking",
                                        "thinking": block.thinking,
                                        "signature": signature
                                    }));
                                } else if allow_empty_signature {
                                    content.push(json!({
                                        "type": "thinking",
                                        "thinking": block.thinking,
                                        "signature": ""
                                    }));
                                } else {
                                    content.push(json!({
                                        "type": "text",
                                        "text": block.thinking
                                    }));
                                }
                            }
                            PiAssistantContent::Thinking(_) => {
                                // Pi drops foreign internal reasoning before it reaches a provider.
                            }
                            PiAssistantContent::ToolCall(call) => {
                                let name = if is_oauth_token {
                                    claude_code_tool_name(&call.name)
                                } else {
                                    call.name.clone()
                                };
                                let id = if is_same_source {
                                    call.id.clone()
                                } else {
                                    normalize_tool_call_id(&call.id)
                                };
                                dropped_tool_call_ids.remove(call.id.as_str());
                                dropped_tool_call_ids.remove(id.as_str());
                                tool_call_ids.insert(call.id.clone(), id.clone());
                                content.push(json!({
                                    "type": "tool_use",
                                    "id": id.clone(),
                                    "name": name,
                                    "input": Value::Object(call.arguments.clone())
                                }));
                                pending_tool_calls.push(id);
                            }
                        }
                    }
                } else {
                    if !anthropic_js_trim(text).is_empty() {
                        content.push(json!({"type": "text", "text": text}));
                    }
                    for call in tool_calls {
                        let name = if is_oauth_token {
                            claude_code_tool_name(&call.name)
                        } else {
                            call.name.clone()
                        };
                        let id = normalize_tool_call_id(&call.id);
                        dropped_tool_call_ids.remove(call.id.as_str());
                        dropped_tool_call_ids.remove(id.as_str());
                        tool_call_ids.insert(call.id.clone(), id.clone());
                        content.push(json!({
                            "type": "tool_use",
                            "id": id.clone(),
                            "name": name,
                            "input": call.input
                        }));
                        pending_tool_calls.push(id);
                    }
                }
                if !content.is_empty() {
                    // pi-ai replays the level each earlier reply was produced with
                    // (anthropic-messages.ts:1830-1844), so a later request keeps the
                    // historical effort instead of applying the current one to it.
                    if let Some(thinking_level_map) = historical_effort
                        && let Some(level) = replay
                            .as_ref()
                            .and_then(|replay| replay.thinking_level.as_deref())
                            .and_then(thinking_level_from_str)
                    {
                        result.push(json!({
                            "role": "system",
                            "content": [],
                            "output_config": {"effort": anthropic_effort(level, Some(thinking_level_map))}
                        }));
                    }
                    result.push(json!({"role": "assistant", "content": content}));
                }
                index += 1;
            }
            Message::ToolResult { .. } => {
                let mut content = Vec::new();
                let mut error_images = Vec::new();
                while let Some(Message::ToolResult {
                    id,
                    content: output,
                    is_error,
                    replay,
                    ..
                }) = messages.get(index)
                {
                    let normalized_id =
                        tool_call_ids.get(id).cloned().unwrap_or_else(|| id.clone());
                    if (after_dropped_assistant && pending_tool_calls.is_empty())
                        || dropped_tool_call_ids.contains(id.as_str())
                        || dropped_tool_call_ids.contains(normalized_id.as_str())
                    {
                        index += 1;
                        continue;
                    }
                    let replay_content = replay
                        .as_ref()
                        .map(|message| message.content.as_slice())
                        .unwrap_or(&[]);
                    let fallback_content;
                    let source_content = if replay.is_some() {
                        replay_content
                    } else {
                        fallback_content = vec![PiInputContent::Text(PiTextContent {
                            text: output.clone(),
                            text_signature: None,
                        })];
                        fallback_content.as_slice()
                    };
                    let adapted_content = if supports_images {
                        source_content.to_vec()
                    } else {
                        replace_tool_result_images(
                            source_content,
                            "(tool image omitted: model does not support images)",
                        )
                    };
                    let has_error_images = *is_error
                        && supports_images
                        && adapted_content
                            .iter()
                            .any(|block| matches!(block, PiInputContent::Image(_)));
                    let result_content = if has_error_images {
                        let text_content = replace_tool_result_images(
                            &adapted_content,
                            "(image attached after the tool results)",
                        );
                        if let Some(replay) = replay.as_ref() {
                            error_images.push(json!({
                                "type": "text",
                                "text": format!(
                                    "Images from the error result of tool call {} ({}):",
                                    normalized_id, replay.tool_name
                                )
                            }));
                        }
                        for image in &adapted_content {
                            if let PiInputContent::Image(image) = image {
                                error_images.push(anthropic_image_block(image));
                            }
                        }
                        anthropic_tool_result_content(&text_content)
                    } else {
                        anthropic_tool_result_content(&adapted_content)
                    };
                    content.push(json!({
                        "type": "tool_result",
                        "tool_use_id": normalized_id,
                        "content": result_content,
                        "is_error": is_error
                    }));
                    existing_tool_result_ids.insert(normalized_id);
                    index += 1;
                }
                content.extend(error_images);
                if !content.is_empty() {
                    append_tool_results(
                        &mut result,
                        content,
                        &mut last_wire_message_is_tool_result,
                    );
                }
            }
        }
    }
    close_pending_tool_calls(
        &mut result,
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
        &mut last_wire_message_is_tool_result,
    );
    result
}

fn replace_tool_result_images(
    content: &[PiInputContent],
    placeholder: &str,
) -> Vec<PiInputContent> {
    let mut result = Vec::new();
    let mut previous_was_placeholder = false;
    for block in content {
        match block {
            PiInputContent::Image(_) => {
                if !previous_was_placeholder {
                    result.push(PiInputContent::Text(PiTextContent {
                        text: placeholder.to_owned(),
                        text_signature: None,
                    }));
                }
                previous_was_placeholder = true;
            }
            PiInputContent::Text(text) => {
                previous_was_placeholder = text.text == placeholder;
                result.push(block.clone());
            }
        }
    }
    result
}

fn anthropic_tool_result_content(content: &[PiInputContent]) -> Value {
    if !content
        .iter()
        .any(|block| matches!(block, PiInputContent::Image(_)))
    {
        return json!(
            content
                .iter()
                .filter_map(|block| match block {
                    PiInputContent::Text(text) => Some(text.text.as_str()),
                    PiInputContent::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    let mut blocks = content
        .iter()
        .map(|block| match block {
            PiInputContent::Text(text) => json!({"type": "text", "text": text.text}),
            PiInputContent::Image(image) => anthropic_image_block(image),
        })
        .collect::<Vec<_>>();
    if !content
        .iter()
        .any(|block| matches!(block, PiInputContent::Text(_)))
    {
        blocks.insert(0, json!({"type": "text", "text": "(see attached image)"}));
    }
    Value::Array(blocks)
}

fn anthropic_image_block(image: &PiImageContent) -> Value {
    json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": image.mime_type,
            "data": image.data
        }
    })
}

/// Pi narrows tool schemas to the subset accepted by Anthropic's legacy input_schema format.
fn anthropic_tool_schema(schema: &Value) -> Value {
    let (properties, required) = if has_legacy_root_constraints(schema) {
        let fields = legacy_object_fields(schema, schema, &mut 32);
        (Value::Object(fields.properties), json!(fields.required))
    } else {
        (
            schema
                .get("properties")
                .filter(|value| !value.is_null())
                .cloned()
                .unwrap_or_else(|| json!({})),
            schema
                .get("required")
                .filter(|value| !value.is_null())
                .cloned()
                .unwrap_or_else(|| json!([])),
        )
    };
    let mut converted = json!({"type":"object", "properties":properties, "required":required});
    for key in ["additionalProperties", "$defs", "definitions"] {
        if let Some(value) = schema.get(key) {
            converted[key] = value.clone();
        }
    }
    converted
}

/// These keywords carry root constraints that the legacy object declaration cannot express.
fn has_legacy_root_constraints(schema: &Value) -> bool {
    ["$ref", "allOf", "anyOf", "oneOf", "not"]
        .into_iter()
        .any(|keyword| schema.get(keyword).is_some())
}

struct LegacyObjectFields {
    properties: Map<String, Value>,
    required: BTreeSet<String>,
}

/// Project fields at the object level. Each conjunction contributes fields, while
/// only requirements shared by every alternative apply to all valid calls.
fn legacy_object_fields(schema: &Value, root: &Value, refs_left: &mut usize) -> LegacyObjectFields {
    let mut fields = LegacyObjectFields {
        properties: schema["properties"]
            .as_object()
            .cloned()
            .unwrap_or_default(),
        required: schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    };
    let mut conjuncts = Vec::new();
    if *refs_left > 0
        && let Some(target) = schema["$ref"]
            .as_str()
            .and_then(|reference| resolve_schema_ref(reference, root))
    {
        *refs_left -= 1;
        conjuncts.push(legacy_object_fields(target, root, refs_left));
    }
    if let Some(parts) = schema["allOf"].as_array() {
        conjuncts.extend(
            parts
                .iter()
                .map(|part| legacy_object_fields(part, root, refs_left)),
        );
    }
    for keyword in ["oneOf", "anyOf"] {
        if let Some(variants) = schema[keyword].as_array() {
            let mut variants = variants
                .iter()
                .filter(|variant| *variant != &Value::Bool(false));
            if let Some(first) = variants.next() {
                let mut alternatives = legacy_object_fields(first, root, refs_left);
                for variant in variants {
                    let branch = legacy_object_fields(variant, root, refs_left);
                    alternatives
                        .required
                        .retain(|name| branch.required.contains(name));
                    for (name, property) in branch.properties {
                        alternatives
                            .properties
                            .entry(name)
                            .and_modify(|previous| {
                                // A narrower variant's type must never hide fields from another form.
                                if *previous != property {
                                    *previous = match (previous.get("type"), property.get("type")) {
                                        (Some(left), Some(right)) if left == right => {
                                            json!({"type": left})
                                        }
                                        _ => json!({}),
                                    };
                                }
                            })
                            .or_insert(property);
                    }
                }
                conjuncts.push(alternatives);
            }
        }
    }
    let closed = schema["additionalProperties"] == false;
    for conjunct in conjuncts {
        fields.required.extend(conjunct.required);
        if !closed {
            for (name, property) in conjunct.properties {
                fields.properties.entry(name).or_insert(property);
            }
        }
    }
    if closed {
        fields
            .required
            .retain(|name| fields.properties.contains_key(name));
    } else {
        for name in &fields.required {
            fields
                .properties
                .entry(name.clone())
                .or_insert_with(|| json!({}));
        }
    }
    fields
}

fn anthropic_supports_strict_tools(compat: Option<&Value>) -> bool {
    compat
        .and_then(|compat| compat.get("supportsStrictTools"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn anthropic_supports_eager_tool_input_streaming(compat: Option<&Value>) -> bool {
    compat
        .and_then(|compat| compat.get("supportsEagerToolInputStreaming"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

const ANTHROPIC_STRICT_UNSUPPORTED_KEYWORDS: &[&str] = &[
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "maxItems",
    "uniqueItems",
    "minContains",
    "maxContains",
    "minProperties",
    "maxProperties",
];

const ANTHROPIC_STRICT_STRING_FORMATS: &[&str] = &[
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "uri",
    "ipv4",
    "ipv6",
    "uuid",
];

fn validate_anthropic_strict_schema(schema: &Value) -> Result<()> {
    let object = schema
        .as_object()
        .context("boolean schemas are unsupported")?;
    for (key, value) in object {
        if ANTHROPIC_STRICT_UNSUPPORTED_KEYWORDS.contains(&key.as_str()) {
            bail!("{key} is unsupported by Anthropic strict tools");
        }
        if key == "minItems"
            && !value
                .as_f64()
                .is_some_and(|number| number == 0.0 || number == 1.0)
        {
            bail!("minItems is unsupported by Anthropic strict tools unless it is 0 or 1");
        }
        if key == "format"
            && !value
                .as_str()
                .is_some_and(|format| ANTHROPIC_STRICT_STRING_FORMATS.contains(&format))
        {
            bail!("format is unsupported by Anthropic strict tools");
        }
    }
    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        for property_schema in properties.values() {
            validate_anthropic_strict_schema(property_schema)?;
        }
    }
    if let Some(items) = object.get("items") {
        validate_anthropic_strict_schema(items)?;
    }
    if let Some(variants) = object.get("anyOf").and_then(Value::as_array) {
        for variant in variants {
            validate_anthropic_strict_schema(variant)?;
        }
    }
    Ok(())
}

/// Build one Anthropic tool definition with the same strict-schema conversion used
/// for the request-level tool list and for inline `tool_addition` definitions.
fn anthropic_tool_definition(
    tool: &ToolSpec,
    is_oauth_token: bool,
    supports_strict_tools: bool,
    supports_eager_tool_input_streaming: bool,
    disable_preferred_strict_tools: bool,
) -> Result<(Value, bool)> {
    let (input_schema, strict, can_fallback) =
        anthropic_resolve_tool_schema(tool, supports_strict_tools, disable_preferred_strict_tools)?;
    let name = if is_oauth_token {
        claude_code_tool_name(&tool.name)
    } else {
        tool.name.clone()
    };
    let mut description = tool.description.clone();
    if !strict
        && has_legacy_root_constraints(&tool.input_schema)
        && let Some(shape) = render_compact_input_shape(&tool.input_schema)
    {
        description.push_str("\n\nInput forms (type notation): ");
        description.push_str(&shape);
    }
    let mut definition = json!({
        "name": name,
        "description": description,
        "input_schema": input_schema
    });
    if strict {
        definition["strict"] = json!(true);
    }
    if supports_eager_tool_input_streaming {
        definition["eager_input_streaming"] = json!(true);
    }
    Ok((definition, can_fallback))
}

/// Resolve Anthropic's provider-specific strict subset, returning the schema, whether strict
/// sampling is active, and whether a rejected strict tool may be downgraded for this request.
fn anthropic_resolve_tool_schema(
    tool: &ToolSpec,
    supports_strict_tools: bool,
    disable_preferred: bool,
) -> Result<(Value, bool, bool)> {
    let non_strict_schema = anthropic_tool_schema(&tool.input_schema);
    let Some(ConstrainedSampling::JsonSchema { strict }) = tool.constrained_sampling.as_ref()
    else {
        return Ok((non_strict_schema, false, false));
    };
    let is_preferred = *strict == StrictSampling::Prefer;
    if is_preferred && disable_preferred {
        return Ok((non_strict_schema, false, false));
    }
    if !supports_strict_tools {
        if *strict == StrictSampling::Require {
            bail!(
                "Tool {:?} requires JSON-schema constrained sampling, but strict tools are unsupported",
                tool.name
            );
        }
        return Ok((non_strict_schema, false, false));
    }

    let strict_schema = make_strict_json_schema(&tool.input_schema).and_then(|schema| {
        validate_anthropic_strict_schema(&schema)?;
        Ok(schema)
    });
    match strict_schema {
        Ok(strict_schema) => Ok((strict_schema, true, is_preferred)),
        Err(_error) if is_preferred => Ok((non_strict_schema, false, false)),
        Err(error) => bail!(
            "Tool {:?} requires JSON-schema constrained sampling, but {}",
            tool.name,
            error
        ),
    }
}

fn anthropic_strict_tool_limit_error(status: u16, body: &str) -> bool {
    if status != 400 {
        return false;
    }
    let payload = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
    let error = payload.get("error");
    if error
        .and_then(|error| error.get("type"))
        .and_then(Value::as_str)
        != Some("invalid_request_error")
    {
        return false;
    }
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    [
        "The compiled grammar is too large",
        "Too many strict tools (",
        "Schemas contains too many parameters with union types (",
    ]
    .iter()
    .any(|limit| message.contains(limit))
}

fn anthropic_preferred_tool_fallback_body(
    body: &Value,
    fallback_schemas: &[Option<(String, Value)>],
) -> Result<Option<Value>> {
    let mut fallback_body = body.clone();
    let Some(tool_definitions) = fallback_body.get_mut("tools").and_then(Value::as_array_mut)
    else {
        return Ok(None);
    };
    let mut changed = false;
    for fallback in fallback_schemas.iter().flatten() {
        let (name, schema) = fallback;
        let Some(definition) = tool_definitions.iter_mut().find(|definition| {
            definition.get("name").and_then(Value::as_str) == Some(name)
                && definition.get("strict").and_then(Value::as_bool) == Some(true)
        }) else {
            continue;
        };
        let object = definition
            .as_object_mut()
            .context("Anthropic tool definition must be an object")?;
        object.remove("strict");
        object.insert("input_schema".to_owned(), schema.clone());
        changed = true;
    }
    Ok(changed.then_some(fallback_body))
}

fn prompt_cache_control(compat: Option<&Value>, options: &ProviderRequestOptions) -> Option<Value> {
    let retention = options.cache_retention.unwrap_or_else(|| {
        let vanora_retention = provider_env_value(options, "VANORA_CACHE_RETENTION");
        let pi_retention = provider_env_value(options, "PI_CACHE_RETENTION");
        match vanora_retention.as_deref() {
            Some("none") => CacheRetention::None,
            Some("long") => CacheRetention::Long,
            Some(_) => CacheRetention::Short,
            None if pi_retention.as_deref() == Some("long") => CacheRetention::Long,
            None => CacheRetention::Short,
        }
    });
    if retention == CacheRetention::None {
        return None;
    }
    let supports_long_retention = compat
        .and_then(|compat| compat.get("supportsLongCacheRetention"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if retention == CacheRetention::Long && supports_long_retention {
        Some(json!({"type": "ephemeral", "ttl": "1h"}))
    } else {
        Some(json!({"type": "ephemeral"}))
    }
}

fn provider_env_value(options: &ProviderRequestOptions, name: &str) -> Option<String> {
    options
        .env
        .as_ref()
        .and_then(|env| env.get(name))
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

fn anthropic_federation_config(
    base_url: &str,
    options: &ProviderRequestOptions,
) -> Option<AnthropicFederationConfig> {
    Some(AnthropicFederationConfig {
        base_url: base_url.to_owned(),
        rule_id: provider_env_value(options, "ANTHROPIC_FEDERATION_RULE_ID")?,
        organization_id: provider_env_value(options, "ANTHROPIC_ORGANIZATION_ID")?,
        service_account_id: provider_env_value(options, "ANTHROPIC_SERVICE_ACCOUNT_ID"),
        workspace_id: provider_env_value(options, "ANTHROPIC_WORKSPACE_ID"),
        identity_token_file: provider_env_value(options, "ANTHROPIC_IDENTITY_TOKEN_FILE")?,
    })
}

struct ApplyGenerationOptionsParams<'a> {
    request_body: &'a mut Value,
    model_max_tokens: u64,
    model_context_window: u64,
    context_tokens: u64,
    compat: Option<&'a Value>,
    thinking_level_map: Option<&'a BTreeMap<String, Option<String>>>,
    model_supports_reasoning: bool,
    options: &'a ProviderRequestOptions,
}

fn apply_generation_options(params: ApplyGenerationOptionsParams<'_>) -> Result<()> {
    let ApplyGenerationOptionsParams {
        request_body,
        model_max_tokens,
        model_context_window,
        context_tokens,
        compat,
        thinking_level_map,
        model_supports_reasoning,
        options,
    } = params;
    let supports_temperature = compat
        .and_then(|compat| compat.get("supportsTemperature"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let supports_mid_conversation_effort = compat
        .and_then(|compat| compat.get("supportsMidConvoEffort"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(temperature) = options.temperature.filter(|_| {
        supports_temperature && options.reasoning.is_none() && !supports_mid_conversation_effort
    }) {
        if !temperature.is_finite() || !(0.0..=1.0).contains(&temperature) {
            bail!("Anthropic temperature must be a finite number between 0 and 1");
        }
        request_body["temperature"] = json!(temperature);
    }

    if model_supports_reasoning
        && options.reasoning.is_none()
        && thinking_level_map
            .and_then(|mapping| mapping.get("off"))
            .is_none_or(|off| off.is_some())
    {
        request_body["thinking"] = json!({"type": "disabled"});
        return Ok(());
    }

    let thinking_display = match options
        .thinking_display
        .unwrap_or(AnthropicThinkingDisplay::Summarized)
    {
        AnthropicThinkingDisplay::Summarized => "summarized",
        AnthropicThinkingDisplay::Omitted => "omitted",
    };
    let requested_reasoning = options.reasoning.filter(|_| model_supports_reasoning);
    if supports_mid_conversation_effort {
        // Managed-effort models use adaptive thinking so a prefix mismatch is dropped instead
        // of surfacing as a persistent 400 (anthropic-messages.ts:1543-1554).
        request_body["thinking"] = json!({
            "type": "adaptive",
            "display": thinking_display,
            "block_binding": {"prefix_mismatch_behavior": "drop_block"}
        });
        // The top-level effort is part of the cached prefix, so it stays "low": organizations
        // can cap effort and reject requests containing any level above the cap. The requested
        // level is carried by the trailing effort marker instead
        // (anthropic-messages.ts:1474, 1551-1554, 1830-1844).
        request_body["output_config"] = json!({"effort": "low"});
        // A catalog that forbids disabling thinking (`off: null`) always sends this marker, so
        // the request falls back to Pi's default level when the caller requests none.
        let active_effort = requested_reasoning
            .map(|reasoning| anthropic_effort(reasoning, thinking_level_map))
            .unwrap_or_else(|| "high".to_owned());
        if let Some(messages) = request_body
            .get_mut("messages")
            .and_then(Value::as_array_mut)
        {
            messages.push(json!({
                "role": "system",
                "content": [],
                "output_config": {"effort": active_effort}
            }));
        }
        return Ok(());
    }
    let Some(reasoning) = requested_reasoning else {
        return Ok(());
    };

    let force_adaptive = compat
        .and_then(|compat| compat.get("forceAdaptiveThinking"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if force_adaptive {
        request_body["thinking"] = json!({"type": "adaptive", "display": thinking_display});
        request_body["output_config"] =
            json!({"effort": anthropic_effort(reasoning, thinking_level_map)});
        return Ok(());
    }

    let budget = thinking_budget(reasoning, options.thinking_budgets.as_ref());
    let model_max_tokens = model_max_tokens.max(1);
    let mut max_tokens = if options.max_tokens.is_some() {
        u64::from(options.max_tokens.unwrap_or_default().max(1))
            .saturating_add(u64::from(budget))
            .min(model_max_tokens)
    } else {
        model_max_tokens
    };
    max_tokens = max_tokens.max(1);
    let budget = u64::from(budget);
    let budget = if max_tokens <= budget {
        budget.min(max_tokens.saturating_sub(1024))
    } else {
        budget
    };
    // Pi re-clamps the thinking-adjusted ceiling to the context window
    // (anthropic-messages.ts:1244) and caps the budget with the answer room the
    // clamped ceiling leaves (anthropic-messages.ts:1251).
    let max_tokens =
        estimate::clamp_max_tokens_to_context(model_context_window, context_tokens, max_tokens);
    let budget = budget.min(max_tokens.saturating_sub(1024));
    request_body["max_tokens"] = json!(max_tokens);
    request_body["thinking"] = json!({
        "type": "enabled",
        "budget_tokens": budget,
        "display": thinking_display
    });
    Ok(())
}

/// Parse a recorded thinking level back into its enum form.
fn thinking_level_from_str(value: &str) -> Option<ThinkingLevel> {
    match value {
        "minimal" => Some(ThinkingLevel::Minimal),
        "low" => Some(ThinkingLevel::Low),
        "medium" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" => Some(ThinkingLevel::Xhigh),
        "max" => Some(ThinkingLevel::Max),
        _ => None,
    }
}

fn anthropic_effort(
    level: ThinkingLevel,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
) -> String {
    let key = match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    };
    let default = match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => "high",
    };
    thinking_level_map
        .and_then(|mapping| mapping.get(key))
        .and_then(Option::as_deref)
        .unwrap_or(default)
        .to_owned()
}

fn thinking_budget(level: ThinkingLevel, budgets: Option<&ThinkingBudgets>) -> u32 {
    let defaults = match level {
        ThinkingLevel::Minimal => 1024,
        ThinkingLevel::Low => 2048,
        ThinkingLevel::Medium => 8192,
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => 16384,
    };
    let configured = budgets.and_then(|budgets| match level {
        ThinkingLevel::Minimal => budgets.minimal,
        ThinkingLevel::Low => budgets.low,
        ThinkingLevel::Medium => budgets.medium,
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => budgets.high,
    });
    configured.unwrap_or(defaults)
}

fn anthropic_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!({"type": "auto"}),
        ToolChoice::None => json!({"type": "none"}),
        ToolChoice::Any | ToolChoice::Required => json!({"type": "any"}),
        ToolChoice::Function { name } => json!({"type": "tool", "name": name}),
    }
}

fn add_conversation_cache_control(messages: &mut [Value], cache_control: Option<&Value>) {
    let Some(cache_control) = cache_control else {
        return;
    };
    let Some(last_message) = messages.last_mut() else {
        return;
    };
    if last_message.get("role").and_then(Value::as_str) != Some("user") {
        return;
    }
    let Some(content) = last_message.get_mut("content") else {
        return;
    };
    match content {
        Value::String(text) => {
            *content = json!([{
                "type": "text",
                "text": text,
                "cache_control": cache_control
            }]);
        }
        Value::Array(blocks) => {
            if let Some(last_block) = blocks.last_mut()
                && let Some(block) = last_block.as_object_mut()
                && block
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| {
                        matches!(
                            kind,
                            "text" | "image" | "tool_result" | "tool_addition" | "tool_removal"
                        )
                    })
            {
                block.insert("cache_control".into(), cache_control.clone());
            }
        }
        _ => {}
    }
}

fn anthropic_session_affinity<'a>(
    provider: &str,
    base_url: &str,
    compat: Option<&Value>,
    session_id: Option<&'a str>,
    cache_enabled: bool,
) -> Option<(&'static str, &'a str)> {
    let session_id = session_id.filter(|session_id| !session_id.is_empty())?;
    if !cache_enabled {
        return None;
    }
    let is_openrouter = provider == "openrouter" || base_url.contains("openrouter.ai");
    let sends_affinity = compat
        .and_then(|compat| compat.get("sendSessionAffinityHeaders"))
        .and_then(Value::as_bool)
        .unwrap_or(is_openrouter);
    if !sends_affinity {
        return None;
    }
    let format = compat
        .and_then(|compat| compat.get("sessionAffinityFormat"))
        .and_then(Value::as_str)
        .unwrap_or(if is_openrouter { "openrouter" } else { "" });
    Some((
        if format == "openrouter" {
            "x-session-id"
        } else {
            "x-session-affinity"
        },
        session_id,
    ))
}

fn anthropic_identity_headers(
    provider: &str,
    base_url: &str,
    identity: Option<&ClientIdentity>,
) -> Result<HeaderMap> {
    let identity = identity.cloned().unwrap_or_default();
    let user_agent = match identity.user_agent {
        Some(UserAgentMode::Custom { custom }) => custom,
        Some(UserAgentMode::Standard(StandardUserAgent::Short)) => "vanora".to_owned(),
        Some(UserAgentMode::Standard(StandardUserAgent::Detailed)) | None => format!(
            "vanora/{} ({}; rust; {})",
            identity
                .version
                .as_deref()
                .unwrap_or(env!("CARGO_PKG_VERSION")),
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    };
    let mut headers = HeaderMap::new();
    insert_anthropic_header(&mut headers, "user-agent", &user_agent)?;

    let Some(attribution) = identity.attribution else {
        return Ok(headers);
    };
    let host = reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    if provider == "openrouter" || base_url.contains("openrouter.ai") {
        insert_anthropic_header(&mut headers, "HTTP-Referer", &attribution.url)?;
        insert_anthropic_header(&mut headers, "X-OpenRouter-Title", &attribution.name)?;
        if let Some(categories) = attribution
            .categories
            .as_ref()
            .filter(|categories| !categories.is_empty())
        {
            insert_anthropic_header(
                &mut headers,
                "X-OpenRouter-Categories",
                &categories.join(","),
            )?;
        }
    } else if provider == "nvidia" || host == "integrate.api.nvidia.com" {
        let mut chars = attribution.name.chars();
        let origin = chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect::<String>())
            .unwrap_or_default();
        insert_anthropic_header(&mut headers, "X-BILLING-INVOKE-ORIGIN", &origin)?;
    } else if provider == "opencode" || provider == "opencode-go" || host == "opencode.ai" {
        insert_anthropic_header(&mut headers, "x-opencode-client", &attribution.name)?;
    }
    Ok(headers)
}

fn insert_anthropic_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<()> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("invalid Anthropic request header name {name:?}"))?;
    let value = HeaderValue::from_str(value)
        .with_context(|| format!("invalid value for Anthropic request header {name}"))?;
    headers.insert(name, value);
    Ok(())
}

fn append_anthropic_beta(headers: &mut HeaderMap, feature: &str) -> Result<()> {
    let mut features = headers
        .get("anthropic-beta")
        .map(|value| {
            value
                .to_str()
                .context("invalid Anthropic beta header")
                .map(|value| {
                    value
                        .split(',')
                        .map(anthropic_js_trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
        })
        .transpose()?
        .unwrap_or_default();
    if !features.iter().any(|existing| existing == feature) {
        features.push(feature.to_owned());
    }
    insert_anthropic_header(headers, "anthropic-beta", &features.join(","))
}

fn has_auth_header(headers: Option<&crate::runtime::ProviderHeaders>) -> bool {
    headers.is_some_and(|headers| {
        headers.iter().any(|(name, value)| {
            value
                .as_ref()
                .is_some_and(|value| !anthropic_js_trim(value).is_empty())
                && ["authorization", "x-api-key", "cf-aig-authorization"]
                    .iter()
                    .any(|expected| name.eq_ignore_ascii_case(expected))
        })
    })
}

fn has_explicit_authorization_header(
    request_headers: &HeaderMap,
    options_headers: Option<&crate::runtime::ProviderHeaders>,
) -> bool {
    // `request_headers` covers model-level and concrete per-request values;
    // raw options also records `Authorization: null`, which is absent after
    // header merging but still means the caller explicitly removed it.
    request_headers.contains_key(reqwest::header::AUTHORIZATION)
        || options_headers.is_some_and(|headers| {
            headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("authorization"))
        })
}

enum AnthropicResponse {
    Reqwest(Response),
    Injected {
        response: ProviderHttpResponse,
        deadline: tokio::time::Instant,
    },
}

impl AnthropicResponse {
    fn status(&self) -> u16 {
        match self {
            Self::Reqwest(response) => response.status().as_u16(),
            Self::Injected { response, .. } => response.metadata.status,
        }
    }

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
            Self::Injected { response, .. } => ProviderResponse {
                status: response.metadata.status,
                status_text: response.metadata.status_text.clone(),
                headers: response
                    .metadata
                    .headers
                    .iter()
                    .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                    .collect(),
            },
        }
    }

    fn header(&self, name: &str) -> Option<String> {
        match self {
            Self::Reqwest(response) => response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            Self::Injected { response, .. } => response
                .metadata
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone()),
        }
    }

    fn is_retryable(&self) -> bool {
        match self.header("x-should-retry").as_deref() {
            Some("true") => true,
            Some("false") => false,
            _ => matches!(self.status(), 408 | 409 | 429) || self.status() >= 500,
        }
    }

    async fn next_chunk(
        &mut self,
        signal: Option<&crate::runtime::CancellationToken>,
    ) -> Result<Option<Vec<u8>>> {
        let next = async {
            match self {
                Self::Reqwest(response) => response
                    .chunk()
                    .await
                    .context("read Anthropic stream")
                    .map(|chunk| chunk.map(|chunk| chunk.to_vec())),
                Self::Injected { response, deadline } => {
                    match tokio::time::timeout_at(*deadline, response.body.next_chunk()).await {
                        Ok(chunk) => chunk.transpose().context("read injected Anthropic stream"),
                        Err(_) => bail!("Anthropic request timed out"),
                    }
                }
            }
        };
        match signal {
            Some(signal) => tokio::select! {
                biased;
                _ = signal.cancelled() => bail!("Anthropic request was aborted"),
                chunk = next => chunk,
            },
            None => next.await,
        }
    }

    async fn read_all_body(
        &mut self,
        signal: Option<&crate::runtime::CancellationToken>,
    ) -> Result<String> {
        let mut body = Vec::new();
        while let Some(chunk) = self.next_chunk(signal).await? {
            body.extend_from_slice(&chunk);
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
}

fn anthropic_wire_headers(headers: &HeaderMap) -> Result<BTreeMap<String, String>> {
    headers
        .iter()
        .map(|(name, value)| {
            value
                .to_str()
                .with_context(|| format!("invalid Anthropic request header {name}"))
                .map(|value| (name.as_str().to_owned(), value.to_owned()))
        })
        .collect()
}

fn anthropic_retry_delay(
    response: &AnthropicResponse,
    retry_index: u32,
    options: &ProviderRequestOptions,
    provider_error_message: &str,
) -> Result<Duration> {
    let requested_ms = response
        .header("retry-after-ms")
        .and_then(|value| parse_anthropic_float_prefix(&value))
        .filter(|value| value.is_finite())
        .or_else(|| {
            response.header("retry-after").and_then(|value| {
                parse_anthropic_float_prefix(&value)
                    .filter(|seconds| seconds.is_finite())
                    .map(|seconds| seconds * 1000.0)
                    .filter(|delay_ms| delay_ms.is_finite())
                    .or_else(|| parse_anthropic_retry_date_ms(&value))
            })
        });
    if let Some(requested_ms) = requested_ms {
        let max_delay_ms = options
            .max_retry_delay_ms
            .unwrap_or(DEFAULT_MAX_RETRY_DELAY_MS);
        if max_delay_ms > 0 && requested_ms > max_delay_ms as f64 {
            bail!(
                "Server requested {}s retry delay (max: {}s). {provider_error_message}",
                (requested_ms / 1000.0).ceil() as u64,
                max_delay_ms.div_ceil(1000)
            );
        }
        return Ok(Duration::from_millis(requested_ms.max(0.0).ceil() as u64));
    }
    Ok(retry::backoff_delay(retry_index))
}

/// Match JavaScript `Number.parseFloat` for the numeric prefix accepted by Pi's retry helper.
fn parse_anthropic_float_prefix(value: &str) -> Option<f64> {
    let value = value.trim_start_matches(is_ecmascript_whitespace);
    if value.starts_with("Infinity") || value.starts_with("+Infinity") {
        return Some(f64::INFINITY);
    }
    if value.starts_with("-Infinity") {
        return Some(f64::NEG_INFINITY);
    }

    let bytes = value.as_bytes();
    let mut index = usize::from(
        bytes
            .first()
            .is_some_and(|byte| matches!(*byte, b'+' | b'-')),
    );
    let mut has_digit = false;
    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        index += 1;
        has_digit = true;
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
            has_digit = true;
        }
    }
    if !has_digit {
        return None;
    }

    let mantissa_end = index;
    if bytes
        .get(index)
        .is_some_and(|byte| matches!(byte, b'e' | b'E'))
    {
        index += 1;
        if bytes
            .get(index)
            .is_some_and(|byte| matches!(byte, b'+' | b'-'))
        {
            index += 1;
        }
        let exponent_start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == exponent_start {
            index = mantissa_end;
        }
    }
    let mut numeric = value[..index].to_owned();
    let sign_len = usize::from(
        numeric
            .as_bytes()
            .first()
            .is_some_and(|byte| matches!(*byte, b'+' | b'-')),
    );
    if numeric.as_bytes().get(sign_len) == Some(&b'.') {
        numeric.insert(sign_len, '0');
    }
    if let Some(exponent_index) = numeric.find(['e', 'E'])
        && numeric.as_bytes().get(exponent_index - 1) == Some(&b'.')
    {
        numeric.insert(exponent_index, '0');
    }
    numeric.parse().ok()
}

/// Match ECMAScript's whitespace set used by `String.trim()` and `Number.parseFloat()`.
fn is_ecmascript_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn anthropic_js_trim(value: &str) -> &str {
    value.trim_matches(is_ecmascript_whitespace)
}

fn parse_anthropic_retry_date_ms(value: &str) -> Option<f64> {
    // Pi delegates this to Date.parse, which also accepts the obsolete RFC 850
    // and ANSI C asctime forms in addition to IMF-fixdate.
    let value = anthropic_js_trim(value);
    let (day, month, time, year) = if let Some((_, fields)) = value.split_once(", ") {
        let fields = fields.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.first().is_some_and(|date| date.contains('-')) {
            if fields.len() != 3 || !fields[2].eq_ignore_ascii_case("GMT") {
                return None;
            }
            let mut date = fields[0].split('-');
            let day = date.next()?.parse::<u32>().ok()?;
            let month = parse_anthropic_month(date.next()?)?;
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
            if fields.len() != 5 || !fields[4].eq_ignore_ascii_case("GMT") {
                return None;
            }
            (
                fields[0].parse::<u32>().ok()?,
                parse_anthropic_month(fields[1])?,
                fields[3],
                fields[2].parse::<i64>().ok()?,
            )
        }
    } else {
        let fields = value.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.len() != 5 {
            return None;
        }
        (
            fields[2].parse::<u32>().ok()?,
            parse_anthropic_month(fields[1])?,
            fields[3],
            fields[4].parse::<i64>().ok()?,
        )
    };
    let (hour, minute, second) = parse_anthropic_time(time)?;
    if !(1601..=9999).contains(&year)
        || day == 0
        || day > anthropic_days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let target_seconds = (anthropic_days_from_civil(year, month, day) as f64 * 86_400.0)
        + f64::from(hour * 3_600 + minute * 60 + second);
    let now_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some((target_seconds - now_seconds) * 1000.0)
}

fn parse_anthropic_month(month: &str) -> Option<u32> {
    match month {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

fn parse_anthropic_time(time: &str) -> Option<(u32, u32, u32)> {
    let mut fields = time.split(':');
    let result = (
        fields.next()?.parse::<u32>().ok()?,
        fields.next()?.parse::<u32>().ok()?,
        fields.next()?.parse::<u32>().ok()?,
    );
    fields.next().is_none().then_some(result)
}

fn anthropic_days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    }
}

fn anthropic_days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let year_of_era = year - era * 400;
    let month = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn normalize_tool_call_id(id: &str) -> String {
    id.encode_utf16()
        .take(64)
        .map(|unit| {
            let Ok(byte) = u8::try_from(unit) else {
                return '_';
            };
            if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-') {
                char::from(byte)
            } else {
                '_'
            }
        })
        .collect()
}

fn claude_code_tool_name(name: &str) -> String {
    const TOOLS: &[&str] = &[
        "Read",
        "Write",
        "Edit",
        "Bash",
        "Grep",
        "Glob",
        "AskUserQuestion",
        "EnterPlanMode",
        "ExitPlanMode",
        "KillShell",
        "NotebookEdit",
        "Skill",
        "Task",
        "TaskOutput",
        "TodoWrite",
        "WebFetch",
        "WebSearch",
    ];
    TOOLS
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(name))
        .map(|candidate| (*candidate).to_owned())
        .unwrap_or_else(|| name.to_owned())
}

fn local_tool_name(name: &str, tools: &[ToolSpec]) -> String {
    tools
        .iter()
        .find(|tool| tool.name.eq_ignore_ascii_case(name))
        .map(|tool| tool.name.to_owned())
        .unwrap_or_else(|| name.to_owned())
}

fn update_usage(usage: &mut Option<ProviderUsage>, raw: &Value, is_openrouter: bool) {
    let current = usage.get_or_insert_with(|| ProviderUsage {
        cache_read_unreported: true,
        cache_write_unreported: true,
        ..Default::default()
    });
    if current.cache_write_1h_tokens.is_none() {
        current.cache_write_1h_tokens = Some(0);
    }
    if let Some(count) = raw.get("input_tokens").and_then(Value::as_u64) {
        current.input_tokens = count;
    }
    if let Some(count) = raw.get("output_tokens").and_then(Value::as_u64) {
        current.output_tokens = count;
    }
    if let Some(count) = raw.get("cache_read_input_tokens").and_then(Value::as_u64) {
        current.cache_read_tokens = count;
        current.cache_read_unreported = false;
    }
    if let Some(count) = raw
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
    {
        current.cache_write_tokens = count;
        current.cache_write_unreported = false;
    }
    if let Some(count) = raw
        .get("cache_creation")
        .and_then(|creation| creation.get("ephemeral_1h_input_tokens"))
        .and_then(Value::as_u64)
    {
        current.cache_write_1h_tokens = Some(count);
    }
    if let Some(count) = raw
        .get("output_tokens_details")
        .and_then(|details| details.get("thinking_tokens"))
        .and_then(Value::as_u64)
    {
        current.reasoning_tokens = Some(count);
    }
    if is_openrouter {
        super::apply_openrouter_reported_cost(current, raw);
    }
    update_total_tokens(current);
}

fn update_total_tokens(usage: &mut ProviderUsage) {
    usage.total_tokens = usage
        .input_tokens
        .saturating_add(usage.output_tokens)
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
}

fn map_stop_reason(reason: &str, details: Option<&Value>) -> Result<(String, Option<String>)> {
    match reason {
        "end_turn" | "pause_turn" | "stop_sequence" => Ok(("stop".to_owned(), None)),
        "max_tokens" => Ok(("length".to_owned(), None)),
        "tool_use" => Ok(("toolUse".to_owned(), None)),
        "refusal" => Ok((
            "error".to_owned(),
            Some(
                details
                    .and_then(|details| details.get("explanation"))
                    .and_then(Value::as_str)
                    .filter(|explanation| !explanation.is_empty())
                    .unwrap_or("The model refused to complete the request")
                    .to_owned(),
            ),
        )),
        "sensitive" => Ok((
            "error".to_owned(),
            Some("Provider stopped with: sensitive".to_owned()),
        )),
        other => bail!("Unhandled stop reason: {other}"),
    }
}

async fn stream_anthropic_sse<F>(
    mut response: AnthropicResponse,
    signal: Option<&crate::runtime::CancellationToken>,
    options: &ProviderRequestOptions,
    call_context: &ProviderCallContext,
    mut on_event: F,
) -> Result<()>
where
    F: FnMut(&str, &str, &Value) -> Result<()>,
{
    // Events end at a blank line, where CRLF, LF, and CR all end a line and a
    // CR at the end of a chunk waits for a possible LF. A final event may end
    // with the stream instead of a blank line.
    let mut framer = SseFramer::new(SseFraming::AnyLineEndingDeferredCr).strip_first_bom();
    loop {
        while let Some(frame) = framer.next_frame() {
            dispatch_sse_frame(&frame, options, call_context, &mut on_event).await?;
        }
        if framer.is_finished() {
            break;
        }
        match response.next_chunk(signal).await? {
            Some(chunk) => framer.push(&chunk)?,
            None => framer.finish(),
        }
    }
    if let Some(frame) = framer.take_remaining() {
        dispatch_sse_frame(&frame, options, call_context, &mut on_event).await?;
    }
    Ok(())
}

/// Parse one event's lines and hand the event to `on_event`.
///
/// A frame holds no blank lines except leading ones left by a run of line
/// endings, which precede every field and so cannot end an event early.
async fn dispatch_sse_frame<F>(
    frame: &str,
    options: &ProviderRequestOptions,
    call_context: &ProviderCallContext,
    on_event: &mut F,
) -> Result<()>
where
    F: FnMut(&str, &str, &Value) -> Result<()>,
{
    let mut event_name = None;
    let mut data = None::<String>;
    for line in sse::frame_lines(frame) {
        match sse::field(line) {
            Some(("event", value)) => event_name = Some(value),
            Some(("data", value)) => match data.as_mut() {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => data = Some(value.to_owned()),
            },
            _ => {}
        }
    }
    if !event_name.is_some_and(|name: &str| !name.is_empty()) && data.is_none() {
        return Ok(());
    }
    let data = data.unwrap_or_default();
    let event_name = event_name.unwrap_or("");
    if event_name == "error" {
        // Pi throws before parsing or notifying the provider-event hook.
        on_event(event_name, &data, &Value::Null)?;
    } else if ANTHROPIC_MESSAGE_EVENTS.contains(&event_name) {
        let payload = parse_anthropic_json_with_repair(&data).map_err(|error| {
            // Every non-blank line of the event, comments included.
            let raw = sse::frame_lines(frame)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join("\\n");
            anyhow::anyhow!(
                "Could not parse Anthropic SSE event {event_name}: {error}; data={data}; raw={raw}"
            )
        })?;
        if let Some(hook) = options.on_provider_stream_event.as_ref() {
            hook(&payload, call_context).await?;
        }
        on_event(event_name, &data, &payload)?;
    }
    Ok(())
}

enum OpenBlock {
    Text(usize),
    Thinking(usize),
    Tool(usize),
}

struct PartialToolCall {
    id: String,
    name: String,
    arguments: ToolCallArgumentsStream,
    /// Input supplied on `content_block_start`, before any JSON deltas.
    initial_arguments: serde_json::Map<String, Value>,
    has_initial_input: bool,
    complete: bool,
}

impl PartialToolCall {
    /// Resolve the arguments currently represented by this call. A completed
    /// call reparses the full JSON text, while an interrupted call keeps the
    /// useful parsed prefix. Initial block input is always retained underneath
    /// the streamed deltas.
    fn finalized_arguments(&self) -> (Value, Option<String>) {
        let (value, arguments_error) = if self.complete {
            // An initial input object, even `{}`, is a payload without any deltas.
            self.arguments.finish(if self.has_initial_input {
                ""
            } else {
                &self.name
            })
        } else {
            (self.arguments.partial(), None)
        };
        (
            Value::Object(merge_tool_arguments(&self.initial_arguments, value)),
            arguments_error,
        )
    }

    fn finish(self) -> Result<ToolCall> {
        if self.id.is_empty() || self.name.is_empty() {
            bail!("Anthropic returned a tool use without an ID or name");
        }
        let (input, arguments_error) = self.finalized_arguments();
        Ok(ToolCall {
            id: self.id,
            name: self.name,
            input,
            arguments_error,
        })
    }
}

/// Overlay streamed argument fields on the initial input from
/// `content_block_start`, so neither source is discarded.
fn merge_tool_arguments(
    initial: &serde_json::Map<String, Value>,
    streamed: Value,
) -> serde_json::Map<String, Value> {
    let mut arguments = initial.clone();
    if let Value::Object(streamed) = streamed {
        arguments.extend(streamed);
    }
    arguments
}

/// Pi uses the same malformed-string repair for complete SSE event payloads
/// before parsing JSON.
fn parse_anthropic_json_with_repair(raw: &str) -> Result<Value> {
    match serde_json::from_str(raw) {
        Ok(value) => Ok(value),
        Err(original_error) => {
            let repaired = repair_json_strings(raw);
            if repaired == raw {
                return Err(original_error.into());
            }
            serde_json::from_str(&repaired).map_err(Into::into)
        }
    }
}

fn repair_json_strings(raw: &str) -> String {
    const VALID_ESCAPES: &str = "\"\\/bfnrt";

    fn is_hex(value: char) -> bool {
        value.is_ascii_hexdigit()
    }

    let chars = raw.chars().collect::<Vec<_>>();
    let mut repaired = String::with_capacity(raw.len());
    let mut in_string = false;
    let mut index = 0;
    while index < chars.len() {
        let character = chars[index];
        if !in_string {
            repaired.push(character);
            if character == '"' {
                in_string = true;
            }
            index += 1;
            continue;
        }
        match character {
            '"' => {
                repaired.push(character);
                in_string = false;
            }
            '\\' => {
                let Some(next) = chars.get(index + 1).copied() else {
                    repaired.push_str("\\\\");
                    index += 1;
                    continue;
                };
                if next == 'u'
                    && chars.get(index + 2..index + 6).is_some_and(|digits| {
                        digits.len() == 4 && digits.iter().all(|digit| is_hex(*digit))
                    })
                {
                    repaired.push('\\');
                    repaired.push('u');
                    for digit in &chars[index + 2..index + 6] {
                        repaired.push(*digit);
                    }
                    index += 5;
                    continue;
                }
                if VALID_ESCAPES.contains(next) {
                    repaired.push('\\');
                    repaired.push(next);
                    index += 1;
                } else {
                    repaired.push_str("\\\\");
                }
            }
            control if (control as u32) <= 0x1f => match control {
                '\u{8}' => repaired.push_str("\\b"),
                '\u{c}' => repaired.push_str("\\f"),
                '\n' => repaired.push_str("\\n"),
                '\r' => repaired.push_str("\\r"),
                '\t' => repaired.push_str("\\t"),
                other => repaired.push_str(&format!("\\u{:04x}", other as u32)),
            },
            other => repaired.push(other),
        }
        index += 1;
    }
    repaired
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::Pin, sync::Arc};

    use super::*;
    use crate::runtime::{
        ProviderHttpRequest, ProviderHttpResponse, ProviderResponse, ProviderResponseBody,
        ProviderTransport,
    };

    fn thread_request_body() -> Value {
        json!({
            "model": "claude-test",
            "max_tokens": 1024,
            "system": [{"type": "text", "text": "system", "cache_control": {"type": "ephemeral"}}],
            "tools": [{
                "name": "read",
                "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}},
                "cache_control": {"type": "ephemeral", "ttl": "1h"}
            }],
            "thinking": {"type": "enabled", "budget_tokens": 2048, "ratio": 1.5},
            "messages": [
                {"role": "user", "content": "hello \"quoted\" \u{1F600} \n line"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "nested string"}
                ]}
            ],
            "fallbacks": [{"model": "claude-fallback"}],
            "stream": true
        })
    }

    #[test]
    fn continuation_body_matches_editing_a_copy_of_the_full_body() {
        let body = thread_request_body();
        let messages = body["messages"].as_array().expect("messages");
        let mut expected = body.clone();
        let object = expected.as_object_mut().expect("object body");
        object.remove("system");
        object.remove("tools");
        object.insert("messages".to_owned(), Value::Array(messages[2..].to_vec()));
        object.insert(
            "thread".to_owned(),
            json!({"type":"continue", "previous_message_id":"msg_1"}),
        );
        let continuation =
            anthropic_continuation_body(&body, &messages[2..], "msg_1").expect("continuation");
        assert_eq!(
            serde_json::to_string(&continuation).expect("encode continuation"),
            serde_json::to_string(&expected).expect("encode expected")
        );
    }

    #[test]
    fn create_thread_body_serializes_like_setting_the_thread_field() {
        for body in [
            thread_request_body(),
            json!({"model": "claude-test", "thread": {"type": "stale"}, "messages": []}),
        ] {
            let mut expected = body.clone();
            expected["thread"] = json!({"type":"create"});
            assert_eq!(
                serde_json::to_string(&AnthropicRequestBody::CreateThread(&body))
                    .expect("encode create body"),
                serde_json::to_string(&expected).expect("encode expected")
            );
            assert_eq!(
                serde_json::to_string(&AnthropicRequestBody::AsIs(&body)).expect("encode body"),
                serde_json::to_string(&body).expect("encode expected")
            );
        }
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
                        headers: Default::default(),
                    },
                    body,
                })
            })
        }
    }

    fn sse(event: &str, data: Value) -> String {
        format!("event: {event}\ndata: {data}\n\n")
    }

    fn provider() -> AnthropicProvider {
        AnthropicProvider {
            client: Client::new(),
            provider: "anthropic".to_owned(),
            model: "claude-test".to_owned(),
            base_url: "https://api.anthropic.com".to_owned(),
            api_key: "test-key".to_owned(),
            model_headers: HeaderMap::new(),
            max_output_tokens: Some(4096),
            thinking_level_map: None,
            compat: None,
            model_record: None,
        }
    }

    async fn complete(
        transport: Arc<dyn ProviderTransport>,
    ) -> Result<(Completion, Vec<AssistantStreamEvent>)> {
        let options = ProviderRequestOptions {
            http_transport: Some(transport.clone()),
            ..Default::default()
        };
        let mut events = Vec::new();
        let completion = provider()
            .complete_with_stream_events(
                &[Message::User("go".to_owned())],
                "",
                &[],
                &options,
                &mut |_| Ok(()),
                &mut |event| {
                    events.push(event);
                    Ok(())
                },
            )
            .await?;
        Ok((completion, events))
    }

    #[tokio::test]
    async fn input_transformations_are_recorded_as_diagnostics() {
        let body = [
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_1",
                        "usage": {"input_tokens": 1, "output_tokens": 0},
                        "input_transformations": [{
                            "type": "thinking_dropped",
                            "path": "messages.0.content.1",
                            "reason": "prefix_mismatch"
                        }]
                    }
                }),
            ),
            sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "input_transformations": [{
                        "type": "thinking_dropped",
                        "path": "messages.0.content.1",
                        "reason": "prefix_mismatch"
                    }],
                    "delta": {"stop_reason": "end_turn"},
                    "usage": {"output_tokens": 1}
                }),
            ),
            sse("message_stop", json!({"type": "message_stop"})),
        ]
        .concat();
        let (completion, _) = complete(Arc::new(SseTransport { body }))
            .await
            .expect("Anthropic completion");

        assert_eq!(completion.diagnostics.len(), 1);
        let diagnostic = &completion.diagnostics[0];
        assert_eq!(diagnostic.r#type, "anthropic_input_transformations");
        let transformations = diagnostic
            .details
            .as_ref()
            .and_then(|details| details.get("transformations"))
            .and_then(Value::as_array)
            .expect("transformations");
        assert_eq!(transformations.len(), 1);
        assert_eq!(transformations[0]["type"], "thinking_dropped");
        assert_eq!(transformations[0]["path"], "messages.0.content.1");
        assert_eq!(transformations[0]["reason"], "prefix_mismatch");
    }

    #[tokio::test]
    async fn tool_call_merges_initial_input_and_streamed_arguments() {
        let body = [
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {"id": "msg_1", "usage": {"input_tokens": 1, "output_tokens": 0}}
                }),
            ),
            sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_1",
                        "name": "write",
                        "input": {"path": "/tmp/a"}
                    }
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "{\"limit\":"}
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "5}"}
                }),
            ),
            sse(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
            sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "tool_use"},
                    "usage": {"output_tokens": 5}
                }),
            ),
            sse("message_stop", json!({"type": "message_stop"})),
        ]
        .concat();
        let transport: Arc<dyn ProviderTransport> = Arc::new(SseTransport { body });
        let (completion, events) = complete(transport).await.expect("Anthropic completion");

        let expected = json!({"path": "/tmp/a", "limit": 5});
        assert_eq!(completion.stop_reason.as_deref(), Some("toolUse"));
        assert_eq!(completion.tool_calls[0].input, expected);
        let content_call = completion
            .content
            .iter()
            .find_map(|block| match block {
                PiAssistantContent::ToolCall(call) => Some(call),
                _ => None,
            })
            .expect("tool call content");
        assert_eq!(Value::Object(content_call.arguments.clone()), expected);
        let end_arguments = events
            .iter()
            .find_map(|event| match event {
                AssistantStreamEvent::ToolCallEnd { arguments, .. } => Some(arguments.clone()),
                _ => None,
            })
            .expect("tool call end event");
        assert_eq!(end_arguments, expected);
    }

    #[tokio::test]
    async fn tool_call_keeps_partial_arguments_when_stream_errors() {
        let body = [
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {"id": "msg_2", "usage": {"input_tokens": 1, "output_tokens": 0}}
                }),
            ),
            sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_2",
                        "name": "write",
                        "input": {"path": "/tmp/b"}
                    }
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "{\"limit\":"}
                }),
            ),
            sse(
                "error",
                json!({"type": "error", "error": {"message": "connection dropped"}}),
            ),
        ]
        .concat();
        let transport: Arc<dyn ProviderTransport> = Arc::new(SseTransport { body });
        let (completion, _) = complete(transport).await.expect("Anthropic completion");

        assert_eq!(completion.stop_reason.as_deref(), Some("error"));
        assert!(
            completion
                .error_message
                .as_deref()
                .unwrap_or_default()
                .contains("connection dropped")
        );
        let content_call = completion
            .content
            .iter()
            .find_map(|block| match block {
                PiAssistantContent::ToolCall(call) => Some(call),
                _ => None,
            })
            .expect("tool call content");
        assert_eq!(
            content_call.arguments.get("path"),
            Some(&Value::String("/tmp/b".to_owned()))
        );
        assert_eq!(
            completion.tool_calls[0].input.get("path"),
            Some(&Value::String("/tmp/b".to_owned()))
        );
    }

    #[tokio::test]
    async fn start_event_precedes_the_first_payload() {
        let body = [
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {"id": "msg_3", "usage": {"input_tokens": 1, "output_tokens": 0}}
                }),
            ),
            sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {"type": "text", "text": ""}
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": "hi"}
                }),
            ),
            sse(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
            sse(
                "message_delta",
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}}),
            ),
            sse("message_stop", json!({"type": "message_stop"})),
        ]
        .concat();
        let transport: Arc<dyn ProviderTransport> = Arc::new(SseTransport { body });
        let (completion, events) = complete(transport).await.expect("Anthropic completion");
        assert_eq!(completion.text, "hi");
        assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AssistantStreamEvent::Start))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn start_event_precedes_an_error_before_the_first_payload() {
        let body = "event: error\ndata: connection dropped\n\n".to_owned();
        let transport: Arc<dyn ProviderTransport> = Arc::new(SseTransport { body });
        let mut events = Vec::new();
        let result = provider()
            .complete_with_stream_events(
                &[Message::User("go".to_owned())],
                "",
                &[],
                &ProviderRequestOptions {
                    http_transport: Some(transport),
                    ..Default::default()
                },
                &mut |_| Ok(()),
                &mut |event| {
                    events.push(event);
                    Ok(())
                },
            )
            .await;
        let completion = result.expect("stream error is reported as an error completion");
        assert_eq!(completion.stop_reason.as_deref(), Some("error"));
        assert!(
            completion
                .error_message
                .as_deref()
                .is_some_and(|message| message.contains("connection dropped"))
        );
        assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
    }

    #[tokio::test]
    async fn injected_stream_honors_timeout_and_skips_orphaned_tool_results() {
        struct HangingBodyTransport;

        impl ProviderTransport for HangingBodyTransport {
            fn send<'a>(
                &'a self,
                _request: ProviderHttpRequest,
            ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>>
            {
                Box::pin(async {
                    let (sender, body) = ProviderResponseBody::channel(1);
                    tokio::spawn(async move {
                        std::future::pending::<()>().await;
                        drop(sender);
                    });
                    Ok(ProviderHttpResponse {
                        metadata: ProviderResponse {
                            status: 200,
                            status_text: Some("OK".to_owned()),
                            headers: BTreeMap::new(),
                        },
                        body,
                    })
                })
            }
        }

        let messages = vec![
            Message::User("hi".to_owned()),
            Message::Assistant {
                text: String::new(),
                tool_calls: vec![crate::runtime::model::ToolCall {
                    id: "toolu_err".to_owned(),
                    name: "read".to_owned(),
                    input: json!({}),
                    arguments_error: None,
                }],
                usage: None,
                stop_reason: Some("error".to_owned()),
                response_id: None,
                replay: None,
            },
            Message::ToolResult {
                id: "toolu_err".to_owned(),
                content: "failed".to_owned(),
                is_error: true,
                replay: None,
            },
        ];
        let encoded = anthropic_messages(
            &messages,
            false,
            "anthropic",
            "claude-sonnet-4-5",
            true,
            false,
            None,
        );
        assert_eq!(encoded.len(), 1, "orphaned tool result must be skipped");

        let completion = tokio::time::timeout(
            Duration::from_secs(2),
            provider().complete_with_stream_events(
                &[Message::User("hi".to_owned())],
                "",
                &[],
                &ProviderRequestOptions {
                    http_transport: Some(Arc::new(HangingBodyTransport)),
                    timeout_ms: Some(40),
                    ..Default::default()
                },
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            ),
        )
        .await
        .expect("injected body read must time out promptly");
        match completion {
            Ok(done) => {
                assert_eq!(done.stop_reason.as_deref(), Some("error"));
                assert!(
                    done.error_message
                        .as_deref()
                        .is_some_and(|m| m.contains("timed out")),
                    "{done:?}"
                );
            }
            Err(err) => assert!(format!("{err:#}").contains("timed out"), "{err:#}"),
        }
    }
}
