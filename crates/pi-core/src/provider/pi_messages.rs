//! Native Pi Messages streaming adapter, used by Radius and compatible gateways.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::{Value, json};

use crate::{
    ProviderUsage,
    model::{Completion, Message, ToolCall, ToolSpec},
};

use super::{check_response, stream_sse};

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
        on_text: &mut F,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
    {
        let context = pi_context(messages, system, tools, &self.provider, &self.model);
        let endpoint = format!("{}/messages", self.base_url.trim_end_matches('/'));
        let response = self
            .client
            .post(endpoint)
            .bearer_auth(&self.api_key)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&json!({
                "model": self.model,
                "context": context,
                "options": { "toolChoice": "auto" }
            }))
            .send()
            .await
            .context("send Pi Messages request")?;
        let response = check_response(response).await?;

        let mut text_blocks = BTreeMap::<usize, String>::new();
        let mut tool_calls = BTreeMap::<usize, ToolCall>::new();
        let mut partial_tools = BTreeMap::<usize, PartialToolCall>::new();
        let mut terminal = false;
        let mut usage = None;
        let mut stop_reason = None;
        let mut response_id = None;
        stream_sse(response, |raw| {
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
                    text_blocks.insert(index, String::new());
                }
                "text_delta" => {
                    let index = event_index(&event)?;
                    let delta = event
                        .get("delta")
                        .and_then(Value::as_str)
                        .context("Pi Messages text delta is missing delta")?;
                    text_blocks.entry(index).or_default().push_str(delta);
                    if !delta.is_empty() {
                        on_text(delta)?;
                    }
                }
                "text_end" => {
                    let index = event_index(&event)?;
                    let content = event
                        .get("content")
                        .and_then(Value::as_str)
                        .context("Pi Messages text end is missing content")?;
                    text_blocks.insert(index, content.to_owned());
                }
                "toolcall_start" => {
                    let index = event_index(&event)?;
                    partial_tools.insert(index, PartialToolCall::from_start(&event)?);
                }
                "toolcall_delta" => {
                    let index = event_index(&event)?;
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
                    let call = event
                        .get("toolCall")
                        .context("Pi Messages tool-call end is missing toolCall")?;
                    tool_calls.insert(index, parse_tool_call(call)?);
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
                    bail!("Pi Messages backend error: {message}");
                }
                other => bail!("unknown Pi Messages event type {other:?}"),
            }
            Ok(())
        })
        .await?;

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
    let mut transcript = vec![json!({
        "role": "system",
        "content": system,
        "toolsAdded": tool_definitions,
        "timestamp": 0
    })];
    let mut tool_names = BTreeMap::<String, String>::new();

    for message in messages {
        match message {
            Message::User(content) => transcript.push(json!({
                "role": "user",
                "content": content,
                "timestamp": 0
            })),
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

fn parse_tool_call(value: &Value) -> Result<ToolCall> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .context("Pi Messages tool call is missing id")?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .context("Pi Messages tool call is missing name")?;
    let input = value
        .get("arguments")
        .filter(|arguments| arguments.is_object())
        .cloned()
        .context("Pi Messages tool call arguments must be an object")?;
    Ok(ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        input,
    })
}

struct PartialToolCall {
    arguments: String,
}

impl PartialToolCall {
    fn from_start(event: &Value) -> Result<Self> {
        event
            .get("id")
            .and_then(Value::as_str)
            .context("Pi Messages tool-call start is missing id")?;
        event
            .get("toolName")
            .and_then(Value::as_str)
            .context("Pi Messages tool-call start is missing toolName")?;
        Ok(Self {
            arguments: String::new(),
        })
    }
}
