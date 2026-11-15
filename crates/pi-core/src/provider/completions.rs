//! OpenAI Chat Completions API streaming adapter.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::{Value, json};

use crate::model::{Completion, Message, ToolCall, ToolSpec};

use super::{check_response, openai_chat_usage, stream_sse};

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
        let mut transcript = Vec::with_capacity(messages.len() + 1);
        if !system.is_empty() {
            transcript.push(json!({"role": "system", "content": system}));
        }

        for message in messages {
            match message {
                Message::User(content) => {
                    transcript.push(json!({"role": "user", "content": content}));
                }
                Message::Assistant {
                    text, tool_calls, ..
                } => {
                    // Chat Completions accepts null assistant content when the
                    // message consists only of tool calls. Empty assistant
                    // records with neither text nor calls are transcript noise.
                    if text.is_empty() && tool_calls.is_empty() {
                        continue;
                    }
                    let mut assistant = json!({
                        "role": "assistant",
                        "content": if text.is_empty() { Value::Null } else { json!(text) }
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
                        "content": content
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
                        "parameters": tool.input_schema,
                        "strict": false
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
        let response = check_response(response).await?;

        let mut text = String::new();
        let mut streamed_calls = BTreeMap::<u64, StreamedToolCall>::new();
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
                bail!("OpenAI Chat Completions stream error: {error}");
            }
            if let Some(reported_usage) = payload.get("usage").and_then(openai_chat_usage) {
                usage = Some(reported_usage);
            }
            if response_id.is_none() {
                response_id = payload.get("id").and_then(Value::as_str).map(str::to_owned);
            }

            let Some(choice) = payload
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|choices| choices.first())
            else {
                return Ok(());
            };

            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                finish_reason = Some(reason.to_owned());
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

        let reason = finish_reason
            .as_deref()
            .context("OpenAI Chat Completions stream ended without finish_reason")?;
        match reason {
            "stop" | "end" | "length" | "tool_calls" | "function_call" => {}
            "content_filter" | "network_error" => {
                bail!("OpenAI Chat Completions finished with reason {reason:?}");
            }
            other => bail!("unknown OpenAI Chat Completions finish_reason {other:?}"),
        }

        let tool_calls = streamed_calls
            .into_iter()
            .map(|(index, call)| finish_tool_call(index, call))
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

#[derive(Default)]
struct StreamedToolCall {
    id: String,
    name: String,
    arguments: String,
}

fn merge_tool_delta(calls: &mut BTreeMap<u64, StreamedToolCall>, delta: &Value) -> Result<()> {
    let index = delta
        .get("index")
        .and_then(Value::as_u64)
        .context("OpenAI Chat Completions tool call delta is missing its index")?;
    if let Some(kind) = delta.get("type").and_then(Value::as_str)
        && kind != "function"
    {
        bail!("unsupported OpenAI Chat Completions tool type {kind:?}");
    }

    let call = calls.entry(index).or_default();
    if let Some(id) = delta.get("id").and_then(Value::as_str)
        && !id.is_empty()
    {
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

fn finish_tool_call(index: u64, call: StreamedToolCall) -> Result<ToolCall> {
    if call.id.is_empty() {
        bail!("OpenAI Chat Completions tool call {index} is missing its id");
    }
    if call.name.is_empty() {
        bail!("OpenAI Chat Completions tool call {index} is missing its function name");
    }
    let arguments = if call.arguments.is_empty() {
        "{}"
    } else {
        &call.arguments
    };
    let input = serde_json::from_str(arguments)
        .with_context(|| format!("parse OpenAI Chat Completions tool call {index} arguments"))?;
    Ok(ToolCall {
        id: call.id,
        name: call.name,
        input,
    })
}
