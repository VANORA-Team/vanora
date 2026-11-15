//! OpenAI Codex's ChatGPT-hosted Responses API adapter.
//!
//! Codex does not use the public OpenAI `/v1/responses` endpoint. It requires
//! the ChatGPT backend route, a bearer token containing the ChatGPT account
//! claim, and Codex-specific request headers.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url};
use serde_json::{Value, json};

use crate::model::{Completion, Message, ToolCall, ToolSpec};

use super::{check_response, openai_responses_usage, stream_sse};

const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api";
const JWT_AUTH_CLAIM: &str = "https://api.openai.com/auth";

/// Responses adapter for the ChatGPT Codex backend.
///
/// `api_key` is the explicit ChatGPT/Codex access token. This adapter consumes
/// it directly and deliberately does not implement OAuth login or refresh.
pub(crate) struct OpenAiCodexResponsesProvider {
    pub client: Client,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key: String,
}

impl OpenAiCodexResponsesProvider {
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
        if self.api_key.trim().is_empty() {
            bail!("OpenAI Codex requires an explicit ChatGPT access token");
        }
        let account_id = extract_account_id(&self.api_key)?;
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
        if !tool_definitions.is_empty() {
            request_body["tools"] = json!(tool_definitions);
        }

        let endpoint = codex_endpoint(self.base_url.as_deref())?;
        let response = self
            .client
            .post(endpoint)
            .bearer_auth(&self.api_key)
            .header("chatgpt-account-id", account_id)
            .header("originator", "pi")
            .header("OpenAI-Beta", "responses=experimental")
            .header("accept", "text/event-stream")
            .header("content-type", "application/json")
            .json(&request_body)
            .send()
            .await
            .context("send OpenAI Codex Responses request")?;
        let response = check_response(response).await?;

        let mut text_by_index = BTreeMap::<usize, String>::new();
        let mut text_delta_indexes = BTreeSet::<usize>::new();
        let mut text_callback_indexes = BTreeSet::<usize>::new();
        let mut calls = BTreeMap::<usize, ToolCall>::new();
        let mut saw_terminal_response = false;
        let mut usage = None;
        let mut stop_reason = None;
        let mut response_id = None;
        stream_sse(response, |event| {
            if event == "[DONE]" {
                return Ok(());
            }
            let payload: Value =
                serde_json::from_str(event).context("parse OpenAI Codex Responses stream event")?;
            match payload.get("type").and_then(Value::as_str) {
                Some("response.created") => {
                    response_id = payload
                        .get("response")
                        .and_then(|response| response.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                Some("response.output_text.delta") | Some("response.refusal.delta") => {
                    if let Some(delta) = payload.get("delta").and_then(Value::as_str) {
                        if !delta.is_empty() {
                            let index = output_index(&payload)?;
                            text_by_index.entry(index).or_default().push_str(delta);
                            text_delta_indexes.insert(index);
                            on_text(delta)?;
                        }
                    }
                }
                Some("response.output_item.done") => {
                    let index = output_index(&payload)?;
                    if let Some(item) = payload.get("item") {
                        match item.get("type").and_then(Value::as_str) {
                            Some("function_call") => {
                                calls.insert(index, response_tool_call(item)?);
                            }
                            Some("message") => {
                                let final_text = response_message_text(item);
                                if !text_delta_indexes.contains(&index)
                                    && text_callback_indexes.insert(index)
                                    && !final_text.is_empty()
                                {
                                    on_text(&final_text)?;
                                }
                                text_by_index.insert(index, final_text);
                            }
                            _ => {}
                        }
                    }
                }
                Some("response.done")
                | Some("response.completed")
                | Some("response.incomplete") => {
                    let response = payload
                        .get("response")
                        .context("Codex terminal event is missing its response")?;
                    validate_terminal_response(&payload, response)?;
                    if let Some(output) = response.get("output").and_then(Value::as_array) {
                        for (index, item) in output.iter().enumerate() {
                            match item.get("type").and_then(Value::as_str) {
                                Some("function_call") => {
                                    calls.insert(index, response_tool_call(item)?);
                                }
                                Some("message") => {
                                    let final_text = response_message_text(item);
                                    if !text_delta_indexes.contains(&index)
                                        && text_callback_indexes.insert(index)
                                        && !final_text.is_empty()
                                    {
                                        on_text(&final_text)?;
                                    }
                                    text_by_index.insert(index, final_text);
                                }
                                _ => {}
                            }
                        }
                    }
                    usage = response.get("usage").and_then(codex_responses_usage);
                    let status = response.get("status").and_then(Value::as_str);
                    let incomplete_reason = response
                        .get("incomplete_details")
                        .and_then(|details| details.get("reason"))
                        .and_then(Value::as_str);
                    let mapped_reason = map_terminal_stop_reason(status, incomplete_reason)?;
                    stop_reason = Some(if mapped_reason == "stop" && !calls.is_empty() {
                        "toolUse".to_owned()
                    } else {
                        mapped_reason.to_owned()
                    });
                    if let Some(id) = response.get("id").and_then(Value::as_str) {
                        response_id = Some(id.to_owned());
                    }
                    saw_terminal_response = true;
                }
                Some("response.failed") => {
                    let response = payload.get("response").unwrap_or(&payload);
                    let error = response.get("error").unwrap_or(response);
                    let code = error
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("no message");
                    bail!("OpenAI Codex response failed ({code}): {message}");
                }
                Some("response.cancelled") => {
                    let response = payload.get("response").unwrap_or(&payload);
                    bail!(
                        "OpenAI Codex response was cancelled: {}",
                        response
                            .get("error")
                            .map(Value::to_string)
                            .unwrap_or_else(|| "no error details".to_owned())
                    );
                }
                Some("error") => {
                    let nested = payload.get("error").filter(|value| value.is_object());
                    let code = payload
                        .get("code")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            nested
                                .and_then(|error| error.get("code"))
                                .and_then(Value::as_str)
                        })
                        .unwrap_or("unknown");
                    let message = payload
                        .get("message")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            nested
                                .and_then(|error| error.get("message"))
                                .and_then(Value::as_str)
                        })
                        .unwrap_or("no message");
                    bail!("OpenAI Codex stream error ({code}): {message}");
                }
                _ => {}
            }
            Ok(())
        })
        .await?;

        if !saw_terminal_response {
            bail!("OpenAI Codex Responses stream ended before a terminal response event");
        }
        let text = text_by_index.into_values().collect();
        Ok(Completion {
            text,
            tool_calls: calls.into_values().collect(),
            usage,
            stop_reason,
            response_id,
        })
    }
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
