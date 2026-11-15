//! Native Mistral Conversations streaming adapter.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Response};
use serde_json::{Value, json};

use crate::{
    ProviderUsage,
    model::{Completion, Message, ToolCall, ToolSpec},
};

use super::openai_chat_usage;

const MISTRAL_TOOL_CALL_ID_LENGTH: usize = 9;
const MAX_MISTRAL_ERROR_BODY_CHARS: usize = 4000;

pub(crate) struct MistralProvider {
    pub client: Client,
    pub model: String,
    /// Pi's Mistral base URL is the API root, for example
    /// `https://api.mistral.ai`, without the `/v1` path.
    pub base_url: String,
    pub api_key: String,
}

impl MistralProvider {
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
        let mut normalize_id = MistralToolCallIdNormalizer::default();
        let mut chat_messages = Vec::with_capacity(messages.len() + 1);
        let mut tool_names = HashMap::<String, String>::new();
        if !system.is_empty() {
            chat_messages.push(json!({"role": "system", "content": system}));
        }
        for message in messages {
            match message {
                Message::User(content) => {
                    chat_messages.push(json!({"role": "user", "content": content}));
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
                            "imageUrl": image.data_url()
                        })
                    }));
                    chat_messages.push(json!({"role": "user", "content": content}));
                }
                Message::Assistant {
                    text, tool_calls, ..
                } => {
                    let mut content_parts = Vec::new();
                    if !text.trim().is_empty() {
                        content_parts.push(json!({"type": "text", "text": text}));
                    }
                    if content_parts.is_empty() && tool_calls.is_empty() {
                        continue;
                    }

                    let mut assistant = json!({"role": "assistant", "prefix": false});
                    if !content_parts.is_empty() {
                        assistant["content"] = Value::Array(content_parts);
                    }
                    if !tool_calls.is_empty() {
                        assistant["tool_calls"] = Value::Array(
                            tool_calls
                                .iter()
                                .map(|call| {
                                    tool_names.insert(call.id.clone(), call.name.clone());
                                    json!({
                                        "id": normalize_id.normalize(&call.id),
                                        "type": "function",
                                        "function": {
                                            "name": call.name,
                                            "arguments": call.input.to_string()
                                        },
                                        "index": 0
                                    })
                                })
                                .collect(),
                        );
                    }
                    chat_messages.push(assistant);
                }
                Message::ToolResult {
                    id,
                    content,
                    is_error,
                } => {
                    let mut tool_result = json!({
                        "role": "tool",
                        "tool_call_id": normalize_id.normalize(id),
                        "content": [{"type": "text", "text": tool_result_text(content, *is_error)}]
                    });
                    if let Some(name) = tool_names.get(id) {
                        tool_result["name"] = json!(name);
                    }
                    chat_messages.push(tool_result);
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
        let mut request = json!({
            "model": self.model,
            "stream": true,
            "messages": chat_messages
        });
        if !tool_definitions.is_empty() {
            request["tools"] = Value::Array(tool_definitions);
        }

        let endpoint = mistral_endpoint(&self.base_url)?;
        let response = self
            .client
            .post(endpoint)
            .bearer_auth(&self.api_key)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&request)
            .send()
            .await
            .context("send Mistral Conversations request")?;
        let response = check_mistral_response(response).await?;

        let mut text = String::new();
        let mut tool_calls = Vec::<StreamedToolCall>::new();
        let mut finish_reason: Option<String> = None;
        let mut usage = None;
        let mut response_id = None;
        stream_mistral_sse(response, |event| {
            if event.trim() == "[DONE]" {
                return Ok(false);
            }
            let payload: Value =
                serde_json::from_str(event).context("parse Mistral streaming event")?;
            if let Some(error) = payload.get("error").filter(|value| !value.is_null()) {
                bail!("Mistral streaming error: {error}");
            }
            if let Some(reported_usage) = payload.get("usage").and_then(mistral_usage) {
                usage = Some(reported_usage);
            }
            if response_id.is_none() {
                response_id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
            }
            let Some(choices) = payload.get("choices").and_then(Value::as_array) else {
                bail!("Invalid Mistral streaming event: missing choices array");
            };

            let Some(choice) = choices.first() else {
                return Ok(true);
            };
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str)
                && !reason.is_empty()
            {
                finish_reason = Some(reason.to_owned());
            }

            let Some(delta) = choice.get("delta") else {
                return Ok(true);
            };
            if let Some(content) = delta.get("content") {
                match content {
                    Value::String(fragment) => push_text(fragment, &mut text, on_text)?,
                    Value::Array(chunks) => {
                        for chunk in chunks {
                            match chunk.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(fragment) =
                                        chunk.get("text").and_then(Value::as_str)
                                    {
                                        push_text(fragment, &mut text, on_text)?;
                                    }
                                }
                                // Thinking content has no representation in the
                                // current Completion type; retain the visible
                                // response text and ignore these private blocks.
                                None | Some(_) => {}
                            }
                        }
                    }
                    Value::Null => {}
                    other => bail!("unsupported Mistral content delta: {other}"),
                }
            }

            if let Some(deltas) = delta.get("tool_calls").and_then(Value::as_array) {
                for tool_delta in deltas {
                    merge_tool_delta(&mut tool_calls, tool_delta)?;
                }
            }
            Ok(true)
        })
        .await?;

        let stop_reason = match finish_reason.as_deref() {
            Some("stop") => "stop",
            Some("length" | "model_length") => "length",
            Some("tool_calls") => "toolUse",
            Some("error") => bail!("Provider stopped with: error (server error)"),
            Some(other) => bail!("Provider stopped with: {other}"),
            None => bail!("Mistral stream ended without a finish reason"),
        };

        let tool_calls = tool_calls
            .into_iter()
            .map(StreamedToolCall::finish)
            .collect::<Result<Vec<_>>>()?;
        Ok(Completion {
            text,
            tool_calls,
            usage,
            stop_reason: Some(stop_reason.to_owned()),
            response_id,
        })
    }
}

/// Mistral's upstream adapter accepts all SSE line endings, combines repeated
/// `data:` fields, and stops consuming the response once it sees `[DONE]`.
async fn stream_mistral_sse<F>(mut response: Response, mut on_event: F) -> Result<()>
where
    F: FnMut(&str) -> Result<bool>,
{
    let mut buffer = Vec::<u8>::new();
    while let Some(chunk) = response.chunk().await.context("read Mistral stream")? {
        buffer.extend_from_slice(&chunk);
        while let Some((frame_end, delimiter_len)) = find_mistral_frame_end(&buffer) {
            let frame = buffer.drain(..frame_end).collect::<Vec<_>>();
            buffer.drain(..delimiter_len);
            if let Some(data) = mistral_frame_data(&String::from_utf8_lossy(&frame))
                && !on_event(&data)?
            {
                return Ok(());
            }
        }
    }

    if !buffer.is_empty()
        && let Some(data) = mistral_frame_data(&String::from_utf8_lossy(&buffer))
    {
        on_event(&data)?;
    }
    Ok(())
}

fn find_mistral_frame_end(buffer: &[u8]) -> Option<(usize, usize)> {
    let mut index = 0;
    while index < buffer.len() {
        if !matches!(buffer[index], b'\r' | b'\n') {
            index += 1;
            continue;
        }
        let first_len =
            usize::from(buffer[index] == b'\r' && buffer.get(index + 1) == Some(&b'\n')) + 1;
        let next = index + first_len;
        if next < buffer.len() && matches!(buffer[next], b'\r' | b'\n') {
            let second_len =
                usize::from(buffer[next] == b'\r' && buffer.get(next + 1) == Some(&b'\n')) + 1;
            return Some((index, first_len + second_len));
        }
        index = next;
    }
    None
}

fn mistral_frame_data(frame: &str) -> Option<String> {
    let data = frame
        .split(['\r', '\n'])
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim_start)
        .collect::<Vec<_>>();
    let data = data.join("\n");
    (!data.trim().is_empty()).then(|| data.trim().to_owned())
}

fn mistral_usage(value: &Value) -> Option<ProviderUsage> {
    let object = value.as_object()?;
    let prompt_tokens = object
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let mut usage = openai_chat_usage(value)?;
    let cached_tokens = [
        object
            .get("prompt_tokens_details")
            .and_then(|details| details.get("cached_tokens")),
        object
            .get("promptTokensDetails")
            .and_then(|details| details.get("cachedTokens")),
        object
            .get("prompt_token_details")
            .and_then(|details| details.get("cached_tokens")),
        object
            .get("promptTokenDetails")
            .and_then(|details| details.get("cachedTokens")),
        object.get("num_cached_tokens"),
        object.get("numCachedTokens"),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_u64)
    .unwrap_or_default()
    .min(prompt_tokens);
    usage.input_tokens = prompt_tokens.saturating_sub(cached_tokens);
    usage.cache_read_tokens = cached_tokens;
    usage.cache_write_tokens = 0;
    let reported_total_tokens = object
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    usage.total_tokens = if reported_total_tokens > 0 {
        reported_total_tokens
    } else {
        usage
            .input_tokens
            .saturating_add(usage.output_tokens)
            .saturating_add(usage.cache_read_tokens)
    };
    Some(usage)
}

fn mistral_endpoint(base_url: &str) -> Result<reqwest::Url> {
    let mut base = reqwest::Url::parse(base_url)
        .with_context(|| format!("invalid Mistral base URL: {base_url}"))?;
    let path = format!("{}/", base.path().trim_end_matches('/'));
    base.set_path(&path);
    base.join("v1/chat/completions")
        .context("build Mistral Conversations endpoint")
}

async fn check_mistral_response(response: Response) -> Result<Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let body = truncate_chars(body.trim(), MAX_MISTRAL_ERROR_BODY_CHARS);
    if body.is_empty() {
        bail!("Mistral API error ({status})");
    }
    bail!("Mistral API error ({status}): {body}");
}

fn truncate_chars(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let prefix = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn push_text<F>(fragment: &str, text: &mut String, on_text: &mut F) -> Result<()>
where
    F: FnMut(&str) -> Result<()>,
{
    if fragment.is_empty() {
        return Ok(());
    }
    text.push_str(fragment);
    on_text(fragment)
}

fn tool_result_text(content: &str, is_error: bool) -> String {
    let trimmed = content.trim();
    let prefix = if is_error { "[tool error] " } else { "" };
    if trimmed.is_empty() {
        format!("{prefix}(no tool output)")
    } else {
        format!("{prefix}{content}")
    }
}

#[derive(Default)]
struct MistralToolCallIdNormalizer {
    ids: HashMap<String, String>,
    owners: HashMap<String, String>,
}

impl MistralToolCallIdNormalizer {
    fn normalize(&mut self, id: &str) -> String {
        if let Some(existing) = self.ids.get(id) {
            return existing.clone();
        }

        let mut attempt = 0;
        loop {
            let candidate = derive_mistral_tool_call_id(id, attempt);
            let available = self.owners.get(&candidate).is_none_or(|owner| owner == id);
            if available {
                self.ids.insert(id.to_owned(), candidate.clone());
                self.owners.insert(candidate.clone(), id.to_owned());
                return candidate;
            }
            attempt += 1;
        }
    }
}

fn derive_mistral_tool_call_id(id: &str, attempt: usize) -> String {
    let normalized = id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect::<String>();
    if attempt == 0 && normalized.len() == MISTRAL_TOOL_CALL_ID_LENGTH {
        return normalized;
    }
    let seed = if attempt == 0 {
        if normalized.is_empty() {
            id.to_owned()
        } else {
            normalized
        }
    } else {
        format!(
            "{}:{attempt}",
            if normalized.is_empty() {
                id
            } else {
                &normalized
            }
        )
    };
    let hashed = short_hash(&seed);
    hashed
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .take(MISTRAL_TOOL_CALL_ID_LENGTH)
        .collect()
}

fn short_hash(input: &str) -> String {
    let mut h1 = 0xdead_beefu32;
    let mut h2 = 0x41c6_ce57u32;
    for ch in input.encode_utf16() {
        h1 = (h1 ^ u32::from(ch)).wrapping_mul(2_654_435_761);
        h2 = (h2 ^ u32::from(ch)).wrapping_mul(1_597_334_677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h2 ^ (h2 >> 13)).wrapping_mul(3_266_489_909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h1 ^ (h1 >> 13)).wrapping_mul(3_266_489_909);
    format!("{}{}", base36(h2), base36(h1))
}

fn base36(mut value: u32) -> String {
    if value == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::new();
    while value > 0 {
        let digit = (value % 36) as u8;
        digits.push(if digit < 10 {
            char::from(b'0' + digit)
        } else {
            char::from(b'a' + digit - 10)
        });
        value /= 36;
    }
    digits.iter().rev().collect()
}

struct StreamedToolCall {
    id: String,
    name: String,
    arguments: String,
    index: Option<u64>,
}

impl StreamedToolCall {
    fn finish(self) -> Result<ToolCall> {
        let input = if self.arguments.trim().is_empty() {
            json!({})
        } else {
            parse_tool_input(&self.arguments).context("parse Mistral tool call arguments")?
        };
        if !input.is_object() {
            bail!("Mistral tool call arguments must be a JSON object");
        }
        Ok(ToolCall {
            id: self.id,
            name: self.name,
            input,
        })
    }
}

/// Match Pi's `parseJsonWithRepair` for malformed string literals in streamed tool arguments.
fn parse_tool_input(raw: &str) -> Result<Value> {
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

fn merge_tool_delta(calls: &mut Vec<StreamedToolCall>, delta: &Value) -> Result<()> {
    let index = delta.get("index").and_then(Value::as_u64);
    let wire_id = delta.get("id").and_then(Value::as_str).unwrap_or_default();
    let id = if wire_id.is_empty() || wire_id == "null" {
        derive_mistral_tool_call_id(&format!("toolcall:{}", index.unwrap_or(0)), 0)
    } else {
        wire_id.to_owned()
    };
    let key_by_index = index;
    let position = calls.iter().position(|call| {
        key_by_index
            .map(|idx| call.index == Some(idx))
            .unwrap_or_else(|| call.id == id)
    });

    let function = delta.get("function");
    let name = function
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = function.and_then(|value| value.get("arguments"));
    let argument_fragment = match arguments {
        Some(Value::String(fragment)) => fragment.clone(),
        Some(value @ Value::Object(_)) => serde_json::to_string(value)?,
        Some(Value::Null) | None => String::new(),
        Some(other) => bail!("unsupported Mistral tool argument delta: {other}"),
    };

    let call = if let Some(position) = position {
        &mut calls[position]
    } else {
        calls.push(StreamedToolCall {
            id: id.clone(),
            name: name.to_owned(),
            arguments: String::new(),
            index,
        });
        calls.last_mut().expect("just pushed tool call")
    };
    if !wire_id.is_empty() && wire_id != "null" {
        call.id = wire_id.to_owned();
    }
    if call.name.is_empty() && !name.is_empty() {
        call.name = name.to_owned();
    }
    call.arguments.push_str(&argument_fragment);
    Ok(())
}
