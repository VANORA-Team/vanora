//! Anthropic Messages streaming adapter.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::{Value, json};

use crate::{
    ProviderUsage,
    model::{Completion, Message, ToolCall, ToolSpec},
};

use super::{check_response, stream_sse};

pub(crate) struct AnthropicProvider {
    pub client: Client,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
}

impl AnthropicProvider {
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
        let request_messages = anthropic_messages(messages);
        let tool_definitions = tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.input_schema
                })
            })
            .collect::<Vec<_>>();
        let endpoint = format!("{}/messages", self.base_url);
        let response = self
            .client
            .post(endpoint)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&json!({
                "model": self.model,
                "system": system,
                "messages": request_messages,
                "tools": tool_definitions,
                "max_tokens": 8192,
                "stream": true
            }))
            .send()
            .await
            .context("send Anthropic request")?;
        let response = check_response(response).await?;
        let mut text = String::new();
        let mut calls = BTreeMap::<usize, PartialToolCall>::new();
        let mut usage = ProviderUsage::default();
        let mut saw_usage = false;
        let mut stop_reason = None;
        let mut response_id = None;
        stream_sse(response, |event| {
            let payload: Value =
                serde_json::from_str(event).context("parse Anthropic stream event")?;
            match payload.get("type").and_then(Value::as_str) {
                Some("message_start") => {
                    if let Some(message) = payload.get("message") {
                        response_id = message.get("id").and_then(Value::as_str).map(str::to_owned);
                        if let Some(raw_usage) = message.get("usage") {
                            usage.input_tokens = raw_usage
                                .get("input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or_default();
                            usage.cache_read_tokens = raw_usage
                                .get("cache_read_input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or_default();
                            usage.cache_write_tokens = raw_usage
                                .get("cache_creation_input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or_default();
                            saw_usage = true;
                        }
                    }
                }
                Some("message_delta") => {
                    if let Some(raw_usage) = payload.get("usage") {
                        usage.output_tokens = raw_usage
                            .get("output_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or_default();
                        saw_usage = true;
                    }
                    stop_reason = payload
                        .get("delta")
                        .and_then(|delta| delta.get("stop_reason"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                Some("content_block_start") => {
                    let index = payload
                        .get("index")
                        .and_then(Value::as_u64)
                        .context("Anthropic content block is missing its index")?
                        as usize;
                    if let Some(block) = payload.get("content_block").filter(|block| {
                        block.get("type").and_then(Value::as_str) == Some("tool_use")
                    }) {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .context("Anthropic tool use is missing its ID")?;
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .context("Anthropic tool use is missing its name")?;
                        let initial = block
                            .get("input")
                            .filter(|value| {
                                !value.as_object().is_some_and(|object| object.is_empty())
                            })
                            .map(Value::to_string)
                            .unwrap_or_default();
                        calls.insert(
                            index,
                            PartialToolCall {
                                id: id.to_owned(),
                                name: name.to_owned(),
                                arguments: initial,
                            },
                        );
                    }
                }
                Some("content_block_delta") => {
                    let index = payload
                        .get("index")
                        .and_then(Value::as_u64)
                        .context("Anthropic content block delta is missing its index")?
                        as usize;
                    let delta = payload
                        .get("delta")
                        .context("Anthropic content block delta is missing data")?;
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(content) = delta.get("text").and_then(Value::as_str) {
                                text.push_str(content);
                                on_text(content)?;
                            }
                        }
                        Some("input_json_delta") => {
                            let partial = calls
                                .get_mut(&index)
                                .context("Anthropic sent tool JSON before its tool_use block")?;
                            let fragment = delta
                                .get("partial_json")
                                .and_then(Value::as_str)
                                .context("Anthropic tool delta is missing partial_json")?;
                            partial.arguments.push_str(fragment);
                        }
                        _ => {}
                    }
                }
                Some("error") => bail!(
                    "Anthropic stream error: {}",
                    payload.get("error").unwrap_or(&payload)
                ),
                _ => {}
            }
            Ok(())
        })
        .await?;
        let tool_calls = calls
            .into_values()
            .map(PartialToolCall::finish)
            .collect::<Result<Vec<_>>>()?;
        usage.total_tokens = usage
            .input_tokens
            .saturating_add(usage.output_tokens)
            .saturating_add(usage.cache_read_tokens)
            .saturating_add(usage.cache_write_tokens);
        Ok(Completion {
            text,
            tool_calls,
            usage: saw_usage.then_some(usage),
            stop_reason,
            response_id,
        })
    }
}

fn anthropic_messages(messages: &[Message]) -> Vec<Value> {
    let mut result = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        match &messages[index] {
            Message::User(content) => {
                result.push(json!({"role": "user", "content": content}));
                index += 1;
            }
            Message::Assistant {
                text, tool_calls, ..
            } => {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
                for call in tool_calls {
                    content.push(json!({"type": "tool_use", "id": call.id, "name": call.name, "input": call.input}));
                }
                result.push(json!({"role": "assistant", "content": content}));
                index += 1;
            }
            Message::ToolResult { .. } => {
                let mut content = Vec::new();
                while let Some(Message::ToolResult {
                    id,
                    content: output,
                    is_error,
                    ..
                }) = messages.get(index)
                {
                    content.push(json!({"type": "tool_result", "tool_use_id": id, "content": output, "is_error": is_error}));
                    index += 1;
                }
                result.push(json!({"role": "user", "content": content}));
            }
        }
    }
    result
}

struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl PartialToolCall {
    fn finish(self) -> Result<ToolCall> {
        if self.id.is_empty() || self.name.is_empty() {
            bail!("Anthropic returned a tool use without an ID or name");
        }
        let input = if self.arguments.is_empty() {
            json!({})
        } else {
            serde_json::from_str(&self.arguments).context("parse Anthropic tool input")?
        };
        Ok(ToolCall {
            id: self.id,
            name: self.name,
            input,
        })
    }
}
