//! OpenAI Responses API streaming adapter.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::{Value, json};

use crate::model::{Completion, Message, ToolCall, ToolSpec};

use super::{check_response, openai_responses_usage, stream_sse};

pub(crate) struct OpenAiProvider {
    pub client: Client,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
}

impl OpenAiProvider {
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
        let mut input = vec![json!({"role": "system", "content": system})];
        for message in messages {
            match message {
                Message::User(content) => input.push(json!({"role": "user", "content": content})),
                Message::Assistant {
                    text, tool_calls, ..
                } => {
                    if !text.is_empty() {
                        input.push(json!({"role": "assistant", "content": text}));
                    }
                    for call in tool_calls {
                        input.push(json!({
                            "type": "function_call",
                            "call_id": call.id,
                            "name": call.name,
                            "arguments": call.input.to_string()
                        }));
                    }
                }
                Message::ToolResult { id, content, .. } => input.push(json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": content
                })),
            }
        }
        let tool_definitions = tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                    "strict": false
                })
            })
            .collect::<Vec<_>>();
        let endpoint = format!("{}/responses", self.base_url);
        let response = self
            .client
            .post(endpoint)
            .bearer_auth(&self.api_key)
            .json(&json!({
                "model": self.model,
                "input": input,
                "tools": tool_definitions,
                "stream": true,
                "store": false
            }))
            .send()
            .await
            .context("send OpenAI Responses request")?;
        let response = check_response(response).await?;
        let mut text = String::new();
        let mut calls = BTreeMap::<usize, ToolCall>::new();
        let mut completed = false;
        let mut usage = None;
        let mut stop_reason = None;
        let mut response_id = None;
        stream_sse(response, |event| {
            if event == "[DONE]" {
                return Ok(());
            }
            let payload: Value =
                serde_json::from_str(event).context("parse OpenAI Responses stream event")?;
            match payload.get("type").and_then(Value::as_str) {
                Some("response.output_text.delta") | Some("response.refusal.delta") => {
                    if let Some(delta) = payload.get("delta").and_then(Value::as_str) {
                        text.push_str(delta);
                        on_text(delta)?;
                    }
                }
                Some("response.output_item.done") => {
                    let index = payload
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .context("OpenAI Responses output item is missing its index")?
                        as usize;
                    if let Some(item) = payload.get("item").filter(|item| {
                        item.get("type").and_then(Value::as_str) == Some("function_call")
                    }) {
                        calls.insert(index, response_tool_call(item)?);
                    }
                }
                Some("response.completed") => {
                    let response = payload
                        .get("response")
                        .context("OpenAI completion event is missing its response")?;
                    if response.get("status").and_then(Value::as_str) != Some("completed") {
                        bail!(
                            "OpenAI response ended with status {}",
                            response.get("status").unwrap_or(&Value::Null)
                        );
                    }
                    if let Some(output) = response.get("output").and_then(Value::as_array) {
                        for (index, item) in output.iter().enumerate() {
                            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                                calls.insert(index, response_tool_call(item)?);
                            }
                        }
                    }
                    usage = response.get("usage").and_then(openai_responses_usage);
                    stop_reason = Some(if calls.is_empty() {
                        response
                            .get("incomplete_details")
                            .and_then(|details| details.get("reason"))
                            .and_then(Value::as_str)
                            .unwrap_or("stop")
                            .to_owned()
                    } else {
                        "tool_use".to_owned()
                    });
                    response_id = response
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    completed = true;
                }
                Some("response.failed") | Some("error") => {
                    bail!(
                        "OpenAI Responses stream error: {}",
                        payload
                            .get("response")
                            .or_else(|| payload.get("error"))
                            .unwrap_or(&payload)
                    );
                }
                _ => {}
            }
            Ok(())
        })
        .await?;
        if !completed {
            bail!("OpenAI Responses stream ended without response.completed");
        }
        Ok(Completion {
            text,
            tool_calls: calls.into_values().collect(),
            usage,
            stop_reason,
            response_id,
        })
    }
}

fn response_tool_call(item: &Value) -> Result<ToolCall> {
    let id = item
        .get("call_id")
        .and_then(Value::as_str)
        .context("OpenAI Responses function call is missing call_id")?;
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .context("OpenAI Responses function call is missing name")?;
    let arguments = item
        .get("arguments")
        .and_then(Value::as_str)
        .context("OpenAI Responses function call is missing arguments")?;
    let input = serde_json::from_str(arguments).context("parse OpenAI Responses tool arguments")?;
    Ok(ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        input,
    })
}
