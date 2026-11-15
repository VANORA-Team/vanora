//! OpenAI Chat Completions API streaming adapter.

use std::collections::HashSet;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Response};
use serde_json::{Value, json};

use crate::{
    ProviderUsage,
    model::{Completion, Message, ToolCall, ToolSpec},
};

use super::stream_sse;

/// Native adapter for providers that implement OpenAI Chat Completions.
///
/// This deliberately targets `/chat/completions`; it does not attempt to
/// translate other provider APIs into the Completions protocol.
pub(crate) struct OpenAiCompletionsProvider {
    pub client: Client,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
}

impl OpenAiCompletionsProvider {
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
        let transcript_messages = transform_transcript(messages);
        let mut transcript = Vec::with_capacity(transcript_messages.len() + 1);
        if !system.is_empty() {
            transcript.push(json!({"role": "system", "content": system}));
        }

        for message in &transcript_messages {
            match message {
                Message::User(content) => {
                    transcript.push(json!({"role": "user", "content": content}));
                }
                Message::UserWithImages { text, images } => {
                    let mut content =
                        Vec::with_capacity(images.len() + usize::from(!text.is_empty()));
                    if !text.is_empty() {
                        content.push(json!({"type": "text", "text": text}));
                    }
                    content.extend(images.iter().map(|image| {
                        json!({
                            "type": "image_url",
                            "image_url": {"url": image.data_url()}
                        })
                    }));
                    if content.is_empty() {
                        continue;
                    }
                    transcript.push(json!({"role": "user", "content": content}));
                }
                Message::Assistant {
                    text, tool_calls, ..
                } => {
                    // Chat Completions accepts null assistant content when the
                    // message consists only of tool calls. Pi filters blank
                    // assistant text and drops records with neither text nor calls.
                    if text.trim().is_empty() && tool_calls.is_empty() {
                        continue;
                    }
                    let mut assistant = json!({
                        "role": "assistant",
                        "content": if text.trim().is_empty() { Value::Null } else { json!(text) }
                    });
                    if !tool_calls.is_empty() {
                        assistant["tool_calls"] = Value::Array(
                            tool_calls
                                .iter()
                                .map(|call| {
                                    json!({
                                        "id": call.id,
                                        "type": "function",
                                        "function": {
                                            "name": call.name,
                                            "arguments": call.input.to_string()
                                        }
                                    })
                                })
                                .collect(),
                        );
                    }
                    transcript.push(assistant);
                }
                Message::ToolResult { id, content, .. } => {
                    transcript.push(json!({
                        "role": "tool",
                        "tool_call_id": id,
                        "content": if content.trim().is_empty() {
                            "(no tool output)"
                        } else {
                            content.as_str()
                        }
                    }));
                }
            }
        }

        let tool_definitions = tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.input_schema
                    }
                })
            })
            .collect::<Vec<_>>();

        let mut request_body = json!({
            "model": self.model,
            "messages": transcript,
            "stream": true,
            "stream_options": { "include_usage": true }
        });
        if !tool_definitions.is_empty() {
            request_body["tools"] = Value::Array(tool_definitions);
        }

        let response = self
            .client
            .post(format!("{}/chat/completions", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&request_body)
            .send()
            .await
            .context("send OpenAI Chat Completions request")?;
        let response = check_completions_response(response).await?;

        let mut text = String::new();
        let mut streamed_calls = Vec::<StreamedToolCall>::new();
        let mut finish_reason: Option<String> = None;
        let mut usage = None;
        let mut response_id = None;
        stream_sse(response, |event| {
            if event == "[DONE]" {
                return Ok(());
            }

            let payload: Value = serde_json::from_str(event)
                .context("parse OpenAI Chat Completions stream chunk")?;
            if let Some(error) = payload.get("error").filter(|value| !value.is_null()) {
                bail!(
                    "OpenAI Chat Completions stream error: {}",
                    provider_error_message(error)
                );
            }
            if let Some(reported_usage) = payload.get("usage").and_then(parse_chat_usage) {
                usage = Some(reported_usage);
            }
            if response_id.is_none() {
                response_id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
            }

            let Some(choice) = payload
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|choices| choices.first())
            else {
                return Ok(());
            };

            if let Some(reason) = choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .filter(|reason| !reason.is_empty())
            {
                finish_reason = Some(reason.to_owned());
            }
            if usage.is_none()
                && let Some(reported_usage) = choice.get("usage").and_then(parse_chat_usage)
            {
                // Some OpenAI-compatible providers put usage on each choice
                // instead of the final top-level chunk.
                usage = Some(reported_usage);
            }

            let Some(delta) = choice.get("delta") else {
                return Ok(());
            };
            if let Some(content) = delta.get("content") {
                match content {
                    Value::String(fragment) if !fragment.is_empty() => {
                        text.push_str(fragment);
                        on_text(fragment)?;
                    }
                    Value::Null => {}
                    Value::String(_) => {}
                    other => bail!("unsupported OpenAI Chat Completions content delta: {other}"),
                }
            }

            if let Some(tool_deltas) = delta.get("tool_calls").and_then(Value::as_array) {
                for tool_delta in tool_deltas {
                    merge_tool_delta(&mut streamed_calls, tool_delta)?;
                }
            }
            Ok(())
        })
        .await?;

        let raw_reason = finish_reason
            .as_deref()
            .context("OpenAI Chat Completions stream ended without finish_reason")?;
        let reason = match raw_reason {
            "stop" | "end" => "stop",
            "length" => "length",
            "tool_calls" | "function_call" => "toolUse",
            "content_filter" | "network_error" => {
                bail!("OpenAI Chat Completions finished with reason {raw_reason:?}");
            }
            other => bail!("unknown OpenAI Chat Completions finish_reason {other:?}"),
        };

        // Tool deltas can be interleaved. The protocol's `index` defines their
        // order in the assistant message, independent of arrival order.
        streamed_calls.sort_by_key(|call| call.index.unwrap_or(call.order as u64));
        let tool_calls = streamed_calls
            .into_iter()
            .map(finish_tool_call)
            .collect::<Result<Vec<_>>>()?;

        Ok(Completion {
            text,
            tool_calls,
            usage,
            stop_reason: Some(reason.to_owned()),
            response_id,
        })
    }
}

/// Apply Pi's transcript repair rules that fit the current text-only message contract.
fn transform_transcript(messages: &[Message]) -> Vec<Message> {
    let mut result = Vec::with_capacity(messages.len());
    let mut pending_tool_calls = Vec::<String>::new();
    let mut existing_tool_result_ids = HashSet::<String>::new();

    for message in messages {
        match message {
            Message::Assistant {
                tool_calls,
                stop_reason,
                ..
            } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                if matches!(stop_reason.as_deref(), Some("error" | "aborted")) {
                    continue;
                }
                if !tool_calls.is_empty() {
                    pending_tool_calls = tool_calls.iter().map(|call| call.id.clone()).collect();
                    existing_tool_result_ids.clear();
                }
                result.push(message.clone());
            }
            Message::ToolResult { id, .. } => {
                existing_tool_result_ids.insert(id.clone());
                result.push(message.clone());
            }
            Message::User(_) | Message::UserWithImages { .. } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                result.push(message.clone());
            }
        }
    }
    close_pending_tool_calls(
        &mut result,
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
    );
    result
}

fn close_pending_tool_calls(
    result: &mut Vec<Message>,
    pending_tool_calls: &mut Vec<String>,
    existing_tool_result_ids: &mut HashSet<String>,
) {
    if pending_tool_calls.is_empty() {
        return;
    }
    for id in pending_tool_calls.drain(..) {
        if !existing_tool_result_ids.contains(&id) {
            result.push(Message::ToolResult {
                id,
                content: "No result provided".to_owned(),
                is_error: true,
            });
        }
    }
    existing_tool_result_ids.clear();
}

#[derive(Default)]
struct StreamedToolCall {
    index: Option<u64>,
    order: usize,
    id: String,
    name: String,
    arguments: String,
}

fn merge_tool_delta(calls: &mut Vec<StreamedToolCall>, delta: &Value) -> Result<()> {
    let delta_object = delta
        .as_object()
        .context("OpenAI Chat Completions tool call delta is not an object")?;
    let index = delta.get("index").and_then(Value::as_u64);
    let id = delta
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    if let Some(kind) = delta.get("type").and_then(Value::as_str)
        && kind != "function"
    {
        bail!("unsupported OpenAI Chat Completions tool type {kind:?}");
    }
    if delta_object.contains_key("custom") {
        bail!("custom OpenAI Chat Completions tools are not supported by the shared tool format");
    }

    let by_index = index.and_then(|index| calls.iter().position(|call| call.index == Some(index)));
    let by_id = id.and_then(|id| calls.iter().position(|call| call.id == id));
    if let (Some(by_index), Some(by_id)) = (by_index, by_id)
        && by_index != by_id
    {
        bail!("OpenAI Chat Completions tool call index and id refer to different calls");
    }
    let position = by_index
        .or(by_id)
        .or_else(|| (index.is_none() && id.is_none() && calls.len() == 1).then_some(0));
    let position = match position {
        Some(position) => position,
        None if index.is_none() && id.is_none() => {
            bail!("OpenAI Chat Completions tool call delta is missing its index and id")
        }
        None => {
            let order = calls.len();
            calls.push(StreamedToolCall {
                index,
                order,
                id: String::new(),
                name: String::new(),
                arguments: String::new(),
            });
            order
        }
    };

    let call = &mut calls[position];
    if let Some(index) = index {
        call.index = Some(index);
    }
    if let Some(id) = id {
        if !call.id.is_empty() && call.id != id {
            bail!("OpenAI Chat Completions tool call id changed during streaming");
        }
        call.id = id.to_owned();
    }
    if let Some(function) = delta.get("function") {
        if let Some(name) = function.get("name").and_then(Value::as_str)
            && !name.is_empty()
        {
            // Per Chat Completions, the name is normally sent in one delta;
            // retaining the first non-empty value also tolerates providers
            // that repeat it on subsequent argument chunks.
            if call.name.is_empty() {
                call.name = name.to_owned();
            }
        }
        if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
            call.arguments.push_str(arguments);
        }
    }
    Ok(())
}

fn finish_tool_call(call: StreamedToolCall) -> Result<ToolCall> {
    if call.id.is_empty() {
        bail!(
            "OpenAI Chat Completions tool call {} is missing its id",
            call.order
        );
    }
    if call.name.is_empty() {
        bail!(
            "OpenAI Chat Completions tool call {} is missing its function name",
            call.order
        );
    }
    let arguments = if call.arguments.is_empty() {
        "{}"
    } else {
        &call.arguments
    };
    let input = serde_json::from_str::<Value>(arguments).with_context(|| {
        format!(
            "parse OpenAI Chat Completions tool call {} arguments",
            call.order
        )
    })?;
    if !input.is_object() {
        bail!(
            "OpenAI Chat Completions tool call {} arguments must be a JSON object",
            call.order
        );
    }
    Ok(ToolCall {
        id: call.id,
        name: call.name,
        input,
    })
}

async fn check_completions_response(response: Response) -> Result<Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let detail = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .filter(|error| !error.is_null())
                .or_else(|| value.get("message").filter(|message| !message.is_null()))
                .map(provider_error_message)
        })
        .filter(|message| !message.is_empty())
        .unwrap_or(body);
    bail!("OpenAI Chat Completions request failed with HTTP {status}: {detail}")
}

fn provider_error_message(error: &Value) -> String {
    let mut message = if let Some(message) = error.as_str() {
        message.to_owned()
    } else if let Some(message) = error.get("message").and_then(Value::as_str) {
        let kind = error
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| error.get("code").and_then(Value::as_str));
        match kind {
            Some(kind) if !kind.is_empty() => format!("{message} ({kind})"),
            _ => message.to_owned(),
        }
    } else {
        error.to_string()
    };
    if let Some(raw) = error
        .get("metadata")
        .and_then(|metadata| metadata.get("raw"))
        .and_then(Value::as_str)
        && !message.contains(raw)
    {
        message.push('\n');
        message.push_str(raw);
    }
    message
}

fn parse_chat_usage(value: &Value) -> Option<ProviderUsage> {
    // Pi keeps a usage record whenever a provider sends a usage object, even
    // when an OpenAI-compatible endpoint omits individual token fields.
    let value = value.as_object()?;
    let prompt_tokens = value
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let output_tokens = value
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let details = value.get("prompt_tokens_details");
    let cache_read_tokens = details
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| value.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .or_else(|| value.get("cached_tokens").and_then(Value::as_u64))
        .unwrap_or_default();
    let cache_write_tokens = details
        .and_then(|details| details.get("cache_write_tokens").and_then(Value::as_u64))
        .unwrap_or_default();
    let input_tokens = prompt_tokens
        .saturating_sub(cache_read_tokens)
        .saturating_sub(cache_write_tokens);
    Some(ProviderUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        total_tokens: input_tokens
            .saturating_add(output_tokens)
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens),
    })
}
