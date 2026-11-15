//! Native Pi Messages streaming adapter, used by Radius and compatible gateways.

use std::collections::BTreeMap;

use anyhow::{Context, Error, Result, bail};
use reqwest::{Client, Response};
use serde_json::{Value, json};

use crate::{
    CacheRetention, ProviderRequestOptions, ProviderUsage,
    model::{Completion, Message, ToolCall, ToolSpec},
    provider::SecretString,
};

use super::stream_sse;

pub(crate) struct PiMessagesProvider {
    pub client: Client,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
}

impl PiMessagesProvider {
    pub(crate) async fn complete<F>(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        request_options: &ProviderRequestOptions,
        on_text: &mut F,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
    {
        let api_key = request_options
            .api_key
            .as_ref()
            .map(SecretString::expose_secret)
            .unwrap_or(&self.api_key);
        if api_key.is_empty() {
            bail!("No API key provided for provider \"{}\"", self.provider);
        }

        let context = pi_context(messages, system, tools, &self.provider, &self.model);
        let endpoint = format!("{}/messages", self.base_url.trim_end_matches('/'));
        let mut backend_options = serde_json::Map::new();
        if let Some(temperature) = request_options.temperature {
            backend_options.insert("temperature".to_owned(), json!(temperature));
        }
        if let Some(max_tokens) = request_options.max_tokens {
            backend_options.insert("maxTokens".to_owned(), json!(max_tokens));
        }
        if let Some(reasoning) = request_options.reasoning {
            backend_options.insert("reasoning".to_owned(), json!(reasoning));
        }
        let cache_retention = request_options.cache_retention.or_else(|| {
            let configured = request_options
                .env
                .as_ref()
                .and_then(|env| env.get("PI_CACHE_RETENTION"))
                .filter(|value| !value.is_empty())
                .cloned()
                .or_else(|| {
                    std::env::var("PI_CACHE_RETENTION")
                        .ok()
                        .filter(|value| !value.is_empty())
                });
            (configured.as_deref() == Some("long")).then_some(CacheRetention::Long)
        });
        if let Some(cache_retention) = cache_retention {
            backend_options.insert("cacheRetention".to_owned(), json!(cache_retention));
        }
        if let Some(session_id) = &request_options.session_id {
            backend_options.insert("sessionId".to_owned(), json!(session_id));
        }
        if let Some(tool_choice) = &request_options.tool_choice {
            let value = match tool_choice {
                super::ToolChoice::Auto => json!("auto"),
                super::ToolChoice::None => json!("none"),
                super::ToolChoice::Required => json!("required"),
                super::ToolChoice::Function { name } => {
                    json!({"type": "function", "function": {"name": name}})
                }
            };
            backend_options.insert("toolChoice".to_owned(), value);
        }
        let response = self
            .client
            .post(endpoint)
            .bearer_auth(api_key)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&json!({
                "model": self.model,
                "context": context,
                "options": backend_options
            }))
            .send()
            .await
            .context("send Pi Messages request")?;
        let response = check_pi_messages_response(response).await?;

        let mut text_blocks = BTreeMap::<usize, String>::new();
        let mut tool_calls = BTreeMap::<usize, ToolCall>::new();
        let mut partial_tools = BTreeMap::<usize, PartialToolCall>::new();
        let mut terminal = false;
        let mut usage = None;
        let mut stop_reason = None;
        let mut response_id = None;
        let mut content_indices = ContentIndexTracker::default();
        let stream_result = stream_sse(response, |raw| {
            if raw == "[DONE]" {
                return Ok(());
            }
            let event: Value = serde_json::from_str(raw).context("parse Pi Messages event")?;
            let kind = event
                .get("type")
                .and_then(Value::as_str)
                .context("Pi Messages event is missing type")?;
            match kind {
                "start" => {}
                "text_start" => {
                    let index = event_index(&event)?;
                    content_indices.start(index, ContentKind::Text)?;
                    text_blocks.remove(&index);
                    tool_calls.remove(&index);
                    partial_tools.remove(&index);
                    text_blocks.insert(index, String::new());
                }
                "text_delta" => {
                    let index = event_index(&event)?;
                    content_indices.require(index, ContentKind::Text)?;
                    let delta = event
                        .get("delta")
                        .and_then(Value::as_str)
                        .context("Pi Messages text delta is missing delta")?;
                    text_blocks
                        .get_mut(&index)
                        .context("Pi Messages text delta arrived before its start")?
                        .push_str(delta);
                    if !delta.is_empty() {
                        on_text(delta)?;
                    }
                }
                "text_end" => {
                    let index = event_index(&event)?;
                    content_indices.require(index, ContentKind::Text)?;
                    let content = event
                        .get("content")
                        .and_then(Value::as_str)
                        .context("Pi Messages text end is missing content")?;
                    *text_blocks
                        .get_mut(&index)
                        .context("Pi Messages text end arrived before its start")? =
                        content.to_owned();
                }
                "thinking_start" => {
                    let index = event_index(&event)?;
                    content_indices.start(index, ContentKind::Thinking)?;
                    text_blocks.remove(&index);
                    tool_calls.remove(&index);
                    partial_tools.remove(&index);
                }
                "thinking_delta" | "thinking_end" => {
                    let index = event_index(&event)?;
                    content_indices.require(index, ContentKind::Thinking)?;
                    // The shared Message type has no reasoning block or signature slot.
                }
                "toolcall_start" => {
                    let index = event_index(&event)?;
                    content_indices.start(index, ContentKind::ToolCall)?;
                    text_blocks.remove(&index);
                    tool_calls.remove(&index);
                    partial_tools.insert(index, PartialToolCall::from_start(&event)?);
                }
                "toolcall_delta" => {
                    let index = event_index(&event)?;
                    content_indices.require(index, ContentKind::ToolCall)?;
                    let delta = event
                        .get("delta")
                        .and_then(Value::as_str)
                        .context("Pi Messages tool-call delta is missing delta")?;
                    partial_tools
                        .get_mut(&index)
                        .context("Pi Messages tool-call delta arrived before its start")?
                        .arguments
                        .push_str(delta);
                }
                "toolcall_end" => {
                    let index = event_index(&event)?;
                    content_indices.require(index, ContentKind::ToolCall)?;
                    let call = event
                        .get("toolCall")
                        .context("Pi Messages tool-call end is missing toolCall")?;
                    let partial = partial_tools
                        .get(&index)
                        .context("Pi Messages tool-call end arrived before its start")?;
                    tool_calls.insert(index, parse_tool_call(call, Some(partial))?);
                    partial_tools.remove(&index);
                }
                "done" => {
                    let reason = event.get("reason").and_then(Value::as_str);
                    match reason {
                        Some("stop" | "length" | "toolUse") => {}
                        Some(other) => {
                            bail!("Pi Messages completed with unsupported reason {other:?}")
                        }
                        None => bail!("Pi Messages done event is missing its reason"),
                    }
                    stop_reason = reason.map(str::to_owned);
                    response_id = event
                        .get("responseId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    usage = event.get("usage").and_then(pi_usage);
                    terminal = true;
                }
                "error" => {
                    let message = event
                        .get("errorMessage")
                        .and_then(Value::as_str)
                        .unwrap_or("Pi Messages backend reported an error");
                    let reason = event
                        .get("reason")
                        .and_then(Value::as_str)
                        .filter(|reason| matches!(*reason, "error" | "aborted"))
                        .unwrap_or("error");
                    bail!("Pi Messages backend {reason}: {message}");
                }
                // Pi's TypeScript adapter forwards unrecognized event variants;
                // this completion adapter ignores metadata it cannot represent.
                _ => {}
            }
            if terminal {
                Err(Error::new(TerminalDone))
            } else {
                Ok(())
            }
        })
        .await;
        match stream_result {
            Ok(()) => {}
            Err(error) if error.downcast_ref::<TerminalDone>().is_some() => {}
            Err(error) => return Err(error),
        }

        if !terminal {
            bail!("Pi Messages stream ended without a done event");
        }
        if !partial_tools.is_empty() {
            bail!("Pi Messages stream ended with unfinished tool calls");
        }
        let text = text_blocks.into_values().collect::<String>();
        Ok(Completion {
            text,
            tool_calls: tool_calls.into_values().collect(),
            usage,
            stop_reason,
            response_id,
        })
    }
}

#[derive(Debug)]
struct TerminalDone;

impl std::fmt::Display for TerminalDone {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Pi Messages stream reached a done event")
    }
}

impl std::error::Error for TerminalDone {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentKind {
    Text,
    Thinking,
    ToolCall,
}

#[derive(Default)]
struct ContentIndexTracker {
    kinds: Vec<ContentKind>,
}

impl ContentIndexTracker {
    fn start(&mut self, index: usize, kind: ContentKind) -> Result<()> {
        if index > self.kinds.len() {
            bail!(
                "Pi Messages {kind:?} block started at contentIndex {index}, expected at most {}",
                self.kinds.len()
            );
        }
        if index == self.kinds.len() {
            self.kinds.push(kind);
        } else {
            // Pi's event converter allows a *_start event to replace an existing
            // content slot (contentIndex <= current content length).
            self.kinds[index] = kind;
        }
        Ok(())
    }

    fn require(&self, index: usize, kind: ContentKind) -> Result<()> {
        match self.kinds.get(index) {
            Some(actual) if *actual == kind => Ok(()),
            Some(actual) => bail!(
                "Pi Messages {kind:?} event at contentIndex {index} targets a {actual:?} block"
            ),
            None => bail!("Pi Messages {kind:?} event arrived before its start"),
        }
    }
}

fn pi_context(
    messages: &[Message],
    system: &str,
    tools: &[ToolSpec],
    provider: &str,
    model: &str,
) -> Value {
    let tool_definitions = tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.input_schema
            })
        })
        .collect::<Vec<_>>();
    let mut transcript = Vec::new();
    if !system.is_empty() || !tool_definitions.is_empty() {
        let mut initial_system = json!({
            "role": "system",
            "content": system,
            "timestamp": 0
        });
        if !tool_definitions.is_empty() {
            initial_system["toolsAdded"] = json!(tool_definitions);
        }
        transcript.push(initial_system);
    }
    let mut tool_names = BTreeMap::<String, String>::new();

    for message in messages {
        match message {
            Message::User(content) => transcript.push(json!({
                "role": "user",
                "content": content,
                "timestamp": 0
            })),
            Message::UserWithImages { text, images } => {
                let content = if images.is_empty() {
                    json!(text)
                } else {
                    let mut content = Vec::new();
                    if !text.is_empty() {
                        content.push(json!({"type": "text", "text": text}));
                    }
                    for image in images {
                        content.push(json!({
                            "type": "image",
                            "data": image.data,
                            "mimeType": image.mime_type
                        }));
                    }
                    json!(content)
                };
                transcript.push(json!({
                    "role": "user",
                    "content": content,
                    "timestamp": 0
                }));
            }
            Message::Assistant {
                text,
                tool_calls,
                usage,
                stop_reason,
                response_id,
            } => {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
                for call in tool_calls {
                    tool_names.insert(call.id.clone(), call.name.clone());
                    content.push(json!({
                        "type": "toolCall",
                        "id": call.id,
                        "name": call.name,
                        "arguments": call.input
                    }));
                }
                if content.is_empty() {
                    continue;
                }
                let usage = usage.as_ref().map_or_else(empty_usage, |usage| {
                    json!({
                        "input": usage.input_tokens,
                        "output": usage.output_tokens,
                        "cacheRead": usage.cache_read_tokens,
                        "cacheWrite": usage.cache_write_tokens,
                        "totalTokens": usage.total_tokens,
                        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
                    })
                });
                let mut assistant = json!({
                    "role": "assistant",
                    "content": content,
                    "api": "pi-messages",
                    "provider": provider,
                    "model": model,
                    "usage": usage,
                    "stopReason": stop_reason.as_deref().unwrap_or(if tool_calls.is_empty() { "stop" } else { "toolUse" }),
                    "timestamp": 0
                });
                if let Some(response_id) = response_id {
                    assistant["responseId"] = json!(response_id);
                }
                transcript.push(assistant);
            }
            Message::ToolResult {
                id,
                content,
                is_error,
            } => transcript.push(json!({
                "role": "toolResult",
                "toolCallId": id,
                "toolName": tool_names.get(id).cloned().unwrap_or_default(),
                "content": [{"type": "text", "text": content}],
                "isError": is_error,
                "timestamp": 0
            })),
        }
    }
    json!({"messages": transcript})
}

fn empty_usage() -> Value {
    json!({
        "input": 0,
        "output": 0,
        "cacheRead": 0,
        "cacheWrite": 0,
        "totalTokens": 0,
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
    })
}

fn pi_usage(value: &Value) -> Option<ProviderUsage> {
    Some(ProviderUsage {
        input_tokens: value.get("input")?.as_u64()?,
        output_tokens: value
            .get("output")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        cache_read_tokens: value
            .get("cacheRead")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        cache_write_tokens: value
            .get("cacheWrite")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        total_tokens: value
            .get("totalTokens")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
    })
}

fn event_index(event: &Value) -> Result<usize> {
    event
        .get("contentIndex")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .context("Pi Messages event has an invalid contentIndex")
}

fn parse_tool_call(value: &Value, partial: Option<&PartialToolCall>) -> Result<ToolCall> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            partial
                .map(|call| call.id.as_str())
                .filter(|id| !id.is_empty())
        })
        .context("Pi Messages tool call is missing id")?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            partial
                .map(|call| call.name.as_str())
                .filter(|name| !name.is_empty())
        })
        .context("Pi Messages tool call is missing name")?;
    let input = match value
        .get("arguments")
        .filter(|arguments| !arguments.is_null())
    {
        Some(Value::Object(_)) => value["arguments"].clone(),
        None => partial
            .map(|call| call.arguments.as_str())
            .filter(|arguments| !arguments.is_empty())
            .map(serde_json::from_str)
            .transpose()
            .context("parse streamed Pi Messages tool arguments")?
            .unwrap_or_else(|| json!({})),
        Some(other) => bail!("Pi Messages tool-call arguments must be an object: {other}"),
    };
    if !input.is_object() {
        bail!("streamed Pi Messages tool-call arguments must be an object");
    }
    Ok(ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        input,
    })
}

struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl PartialToolCall {
    fn from_start(event: &Value) -> Result<Self> {
        let id = event
            .get("id")
            .and_then(Value::as_str)
            .context("Pi Messages tool-call start is missing id")?;
        let name = event
            .get("toolName")
            .and_then(Value::as_str)
            .context("Pi Messages tool-call start is missing toolName")?;
        Ok(Self {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: String::new(),
        })
    }
}

async fn check_pi_messages_response(response: Response) -> Result<Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let reason = status.canonical_reason().unwrap_or("");
    let body = response.text().await.unwrap_or_default();
    let parsed = serde_json::from_str::<Value>(&body).ok();
    let error = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(Value::as_object);
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or(&body);
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str);
    let code_suffix = code.map(|code| format!(" ({code})")).unwrap_or_default();
    bail!("{status} {reason}: {message}{code_suffix}")
}
