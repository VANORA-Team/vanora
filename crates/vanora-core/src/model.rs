//! Provider-independent conversation records exchanged by the agent loop.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::ProviderUsage;

/// Base64-encoded image content accepted by a provider request.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImageContent {
    #[serde(rename = "type", default = "image_content_type")]
    pub kind: String,
    pub data: String,
    pub mime_type: String,
}

fn image_content_type() -> String {
    "image".into()
}

impl ImageContent {
    /// Build the data URL form used by OpenAI-compatible image parts.
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime_type, self.data)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct UserInput {
    pub text: String,
    pub images: Vec<ImageContent>,
}

impl UserInput {
    pub(crate) fn text(text: String) -> Self {
        Self {
            text,
            images: Vec::new(),
        }
    }

    pub(crate) fn into_message(self) -> Message {
        if self.images.is_empty() {
            Message::User(self.text)
        } else {
            Message::UserWithImages {
                text: self.text,
                images: self.images,
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub(crate) enum Message {
    User(String),
    UserWithImages {
        text: String,
        images: Vec<ImageContent>,
    },
    Assistant {
        text: String,
        tool_calls: Vec<ToolCall>,
        #[serde(default)]
        usage: Option<ProviderUsage>,
        #[serde(default)]
        stop_reason: Option<String>,
        #[serde(default)]
        response_id: Option<String>,
        /// Canonical provider-replay record. The legacy text and tool-call
        /// fields above remain projections used by the current agent loop.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<PiAssistantMessage>,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
        /// Canonical Pi-shaped tool result, retained for session replay and
        /// providers that accept structured tool-result content.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<PiToolResultMessage>,
    },
}

/// Structured conversation record shaped like pi-ai's persisted `Message` union.
///
/// `Message` above remains the agent loop's compatibility representation, with
/// optional rich replay records for assistant and tool-result data. Provider
/// adapters can migrate to this type without flattening multimodal or
/// provider-specific replay data.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "role")]
pub(crate) enum PiMessage {
    #[serde(rename = "system")]
    System(PiSystemMessage),
    #[serde(rename = "user")]
    User(PiUserMessage),
    #[serde(rename = "assistant")]
    Assistant(PiAssistantMessage),
    #[serde(rename = "toolResult")]
    ToolResult(PiToolResultMessage),
}

/// An instruction message. `sections` and tool changes preserve Pi's dynamic
/// system-message semantics for future session replay support.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiSystemMessage {
    pub content: PiSystemContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sections: Option<IndexMap<String, Option<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_added: Option<Vec<PiToolDefinition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_removed: Option<Vec<PiToolReference>>,
    pub timestamp: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum PiSystemContent {
    Text(String),
    Blocks(Vec<PiSystemContentBlock>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum PiSystemContentBlock {
    Text(PiTextContent),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiUserMessage {
    pub content: PiUserContent,
    pub timestamp: u64,
}

/// User messages accept either a plain string or ordered text/image blocks.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum PiUserContent {
    Text(String),
    Blocks(Vec<PiInputContent>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum PiInputContent {
    Text(PiTextContent),
    Image(PiImageContent),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiAssistantMessage {
    pub content: Vec<PiAssistantContent>,
    pub api: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_thinking_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    pub usage: PiUsage,
    pub stop_reason: PiStopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<PiAssistantMessageDiagnostic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<PiDeferredHandle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_turn: Option<bool>,
    pub timestamp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum PiAssistantContent {
    Text(PiTextContent),
    Thinking(PiThinkingContent),
    ToolCall(PiToolCall),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiAssistantMessageDiagnostic {
    #[serde(rename = "type")]
    pub r#type: String,
    pub timestamp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<PiDiagnosticErrorInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Map<String, Value>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiDiagnosticErrorInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiDeferredHandle {
    pub provider: String,
    pub model_id: String,
    pub api: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiTextContent {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_signature: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiThinkingContent {
    pub thinking: String,
    /// Opaque provider payload required by some APIs to replay reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    /// True when the provider returned an encrypted/redacted thinking block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiImageContent {
    /// Base64 encoded data, matching pi-ai's inline image representation.
    pub data: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiToolCall {
    pub id: String,
    pub name: String,
    /// Invalid provider text belongs in `arguments_error`; Pi stores a valid
    /// tool-call argument object here.
    pub arguments: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_error: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum PiStopReason {
    Pending,
    Stop,
    Length,
    ToolUse,
    Error,
    Aborted,
    Deferred,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    pub total_tokens: u64,
    pub cost: PiUsageCost,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiUsageCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_from_provider: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiToolResultMessage {
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: Vec<PiInputContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<PiUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested_calls: Option<PiNestedToolCalls>,
    pub is_error: bool,
    pub timestamp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Bounded metadata about tools called by another tool. Results stay out of
/// this record, matching Pi's session representation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiNestedToolCalls {
    pub calls: Vec<PiNestedToolCallRecord>,
    pub complete: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiNestedToolCallRecord {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_bytes: Option<u64>,
    pub status: PiNestedToolCallStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum PiNestedToolCallStatus {
    Ok,
    Error,
    Unfinished,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PiToolReference {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
    /// Provider-supplied argument text could not be parsed as a JSON object.
    /// This is runtime-only metadata and must not change the persisted schema.
    #[serde(default, skip_serializing)]
    pub arguments_error: Option<String>,
}

impl ToolCall {
    pub(crate) fn arguments_error_message(&self) -> Option<String> {
        self.arguments_error
            .as_ref()
            .map(|error| format!("Invalid arguments for tool \"{}\": {error}", self.name))
    }
}

/// Parse a finished provider tool-call argument string using Pi's complete
/// argument semantics: repair malformed JSON string escapes, require an object,
/// and retain diagnostics instead of discarding the call.
pub(crate) fn parse_tool_call_arguments(raw: &str) -> (Value, Option<String>) {
    if raw.trim().is_empty() {
        return (Value::Object(Map::new()), None);
    }

    let parsed = match serde_json::from_str::<Value>(raw) {
        Ok(value) => Ok(value),
        Err(original_error) => {
            let repaired = repair_json_strings(raw);
            if repaired == raw {
                Err(original_error)
            } else {
                serde_json::from_str::<Value>(&repaired)
            }
        }
    };

    match parsed {
        Ok(Value::Object(object)) => (Value::Object(object), None),
        Ok(_) => invalid_tool_call_arguments("Tool arguments must be a JSON object", raw),
        Err(error) => invalid_tool_call_arguments(&error.to_string(), raw),
    }
}

/// Validate already-decoded provider arguments against Pi's object-only tool
/// argument contract.
pub(crate) fn normalize_tool_call_arguments(value: Value) -> (Value, Option<String>) {
    match value {
        Value::Object(object) => (Value::Object(object), None),
        value => {
            let raw = value.to_string();
            invalid_tool_call_arguments("Tool arguments must be a JSON object", &raw)
        }
    }
}

fn invalid_tool_call_arguments(message: &str, raw: &str) -> (Value, Option<String>) {
    (
        Value::Object(Map::new()),
        Some(format!("{message}\n\nReceived arguments:\n{raw}")),
    )
}

/// Match Pi's repair of malformed string literals: escape raw control
/// characters and preserve invalid backslashes as literal text.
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

#[derive(Clone, Debug)]
pub(crate) struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub constrained_sampling: Option<crate::ConstrainedSampling>,
}

/// Complete provider output in both Pi's ordered assistant-content form and
/// the older text/tool-call projections consumed by the current agent loop.
///
/// The legacy fields remain serialized under their original snake_case names.
/// New fields default when reading older records, and empty optional rich
/// output is omitted so legacy-only serialized values keep their prior shape.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Completion {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<ProviderUsage>,
    /// Provider-specific multiplier applied to catalog usage pricing.
    pub cost_multiplier: Option<f64>,
    pub stop_reason: Option<String>,
    pub response_id: Option<String>,
    /// Ordered Pi assistant blocks, preserving text, reasoning, signatures,
    /// and tool calls as returned by the provider.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<PiAssistantContent>,
    /// Model identifier reported by the provider, which can differ from the
    /// requested catalog model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    /// Provider's unnormalized finish/stop reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_stop_reason: Option<String>,
    /// Provider response error detail represented in Pi assistant messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Whether the provider explicitly marked the response as ending the turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_turn: Option<bool>,
    /// Provider-specific reasoning level reported by the response.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_thinking_level: Option<String>,
    /// Diagnostics attached to the provider response, such as gateway rewrites.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<PiAssistantMessageDiagnostic>,
}

impl Completion {
    /// Build Pi's assistant replay record while retaining the legacy
    /// projections used by the agent loop and tools.
    pub(crate) fn to_pi_assistant_message(
        &self,
        provider: &str,
        api: &str,
        model: &str,
        thinking_level: Option<String>,
        fallback_text: &str,
        timestamp: u64,
        duration_ms: Option<u64>,
    ) -> PiAssistantMessage {
        let text = if self.text.is_empty() {
            fallback_text
        } else {
            &self.text
        };
        let mut content = self.content.clone();
        if content.is_empty() {
            if !text.is_empty() {
                content.push(PiAssistantContent::Text(PiTextContent {
                    text: text.to_owned(),
                    text_signature: None,
                }));
            }
            content.extend(self.tool_calls.iter().map(pi_tool_call_content));
        } else {
            if !text.is_empty()
                && !content.iter().any(|block| {
                    matches!(block, PiAssistantContent::Text(text) if !text.text.is_empty())
                })
            {
                content.push(PiAssistantContent::Text(PiTextContent {
                    text: text.to_owned(),
                    text_signature: None,
                }));
            }
            // Some adapters still expose a legacy tool-call projection while
            // only returning the rich text/thinking blocks. Keep every call in
            // the replay record without disturbing the order already supplied
            // by adapters that emit rich tool-call blocks themselves.
            for call in &self.tool_calls {
                let present = content.iter().any(|block| {
                    matches!(block, PiAssistantContent::ToolCall(existing) if existing.id == call.id)
                });
                if !present {
                    content.push(pi_tool_call_content(call));
                }
            }
        }

        let usage = self.usage.as_ref();
        let cost = usage.and_then(|usage| usage.cost.as_ref());
        PiAssistantMessage {
            content,
            api: api.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            response_model: self.response_model.clone(),
            response_id: self.response_id.clone(),
            provider_thinking_level: self.provider_thinking_level.clone(),
            thinking_level,
            usage: PiUsage {
                input: usage.map_or(0, |usage| usage.input_tokens),
                output: usage.map_or(0, |usage| usage.output_tokens),
                cache_read: usage.map_or(0, |usage| usage.cache_read_tokens),
                cache_write: usage.map_or(0, |usage| usage.cache_write_tokens),
                cache_write_1h: usage.and_then(|usage| usage.cache_write_1h_tokens),
                reasoning: usage.and_then(|usage| usage.reasoning_tokens),
                total_tokens: usage.map_or(0, |usage| {
                    if usage.total_tokens > 0 {
                        usage.total_tokens
                    } else {
                        usage
                            .input_tokens
                            .saturating_add(usage.output_tokens)
                            .saturating_add(usage.cache_read_tokens)
                            .saturating_add(usage.cache_write_tokens)
                    }
                }),
                cost: PiUsageCost {
                    input: cost.map_or(0.0, |cost| cost.input),
                    output: cost.map_or(0.0, |cost| cost.output),
                    cache_read: cost.map_or(0.0, |cost| cost.cache_read),
                    cache_write: cost.map_or(0.0, |cost| cost.cache_write),
                    total: cost.map_or(0.0, |cost| cost.total),
                    total_from_provider: cost.and_then(|cost| cost.total_from_provider),
                },
            },
            stop_reason: match self.stop_reason.as_deref() {
                Some("stop") => PiStopReason::Stop,
                Some("length") => PiStopReason::Length,
                Some("toolUse") => PiStopReason::ToolUse,
                Some("error") => PiStopReason::Error,
                Some("aborted") => PiStopReason::Aborted,
                Some("deferred") => PiStopReason::Deferred,
                _ => PiStopReason::Pending,
            },
            error_message: self.error_message.clone(),
            diagnostics: self.diagnostics.clone(),
            deferred: None,
            raw_stop_reason: self.raw_stop_reason.clone(),
            end_turn: self.end_turn,
            timestamp,
            duration_ms,
        }
    }
}

impl PiAssistantMessage {
    /// Visible text projection used by the current agent loop and frontends.
    pub(crate) fn text_projection(&self) -> String {
        let mut text = String::new();
        for block in &self.content {
            if let PiAssistantContent::Text(block) = block {
                text.push_str(&block.text);
            }
        }
        text
    }

    /// Tool-call projection used by the current executor. The rich ordered
    /// content remains the source of truth for provider replay.
    pub(crate) fn tool_call_projection(&self) -> Vec<ToolCall> {
        self.content
            .iter()
            .filter_map(|block| match block {
                PiAssistantContent::ToolCall(call) => Some(ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input: Value::Object(call.arguments.clone()),
                    arguments_error: call.arguments_error.clone(),
                }),
                PiAssistantContent::Text(_) | PiAssistantContent::Thinking(_) => None,
            })
            .collect()
    }
}

fn pi_tool_call_content(call: &ToolCall) -> PiAssistantContent {
    PiAssistantContent::ToolCall(PiToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: call.input.as_object().cloned().unwrap_or_default(),
        thought_signature: None,
        namespace: None,
        arguments_error: call.arguments_error.clone(),
    })
}
