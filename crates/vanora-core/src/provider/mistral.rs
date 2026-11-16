//! Native Mistral Conversations streaming adapter.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::{
    Client, Response,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde_json::{Value, json};

use crate::{
    CacheRetention, ClientIdentity, MistralPromptMode, MistralReasoningEffort, ProviderCallContext,
    ProviderHeaders, ProviderHttpMethod, ProviderHttpRequest, ProviderHttpResponse,
    ProviderRequestOptions, ProviderResponse, ProviderResponseBody, ProviderUsage,
    StandardUserAgent, ThinkingLevel, UserAgentMode,
    model::{Completion, Message, ToolCall, ToolSpec},
    model_catalog::{ModelRecord, find_model},
};

use super::ToolChoice;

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
        options: &ProviderRequestOptions,
        on_text: &mut F,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
    {
        let api_key = options
            .api_key
            .as_ref()
            .map(|api_key| api_key.expose_secret())
            .unwrap_or(&self.api_key);
        if api_key.is_empty() {
            bail!("No API key for provider: mistral");
        }

        let model_record = find_model("mistral", &self.model);
        // Pi decides whether to send image content from the selected model's
        // declared input modalities. Unknown model IDs have no local modality
        // metadata, so preserve the existing pass-through behavior for them.
        let supports_images = model_record.as_ref().is_none_or(|model| {
            model
                .capabilities
                .input_modalities
                .iter()
                .any(|modality| modality == "image")
        });
        let messages = transform_mistral_transcript(messages);
        let mut normalize_id = MistralToolCallIdNormalizer::default();
        let mut chat_messages = Vec::with_capacity(messages.len() + 1);
        let mut tool_names = HashMap::<String, String>::new();
        if !system.is_empty() {
            chat_messages.push(json!({"role": "system", "content": system}));
        }
        for message in &messages {
            match message {
                Message::User(content) => {
                    chat_messages.push(json!({"role": "user", "content": content}));
                }
                Message::UserWithImages { text, images } => {
                    if !supports_images {
                        let mut content = Vec::with_capacity(
                            usize::from(!text.is_empty()) + usize::from(!images.is_empty()),
                        );
                        if !text.is_empty() {
                            content.push(json!({"type": "text", "text": text}));
                        }
                        if !images.is_empty() {
                            // Pi first downgrades unsupported image blocks to text, then emits
                            // the resulting multimodal message as an array of text chunks.
                            content.push(json!({
                                "type": "text",
                                "text": "(image omitted: model does not support images)"
                            }));
                        }
                        if !content.is_empty() {
                            chat_messages.push(json!({
                                "role": "user",
                                "content": content
                            }));
                        }
                        continue;
                    }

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
                    if !content.is_empty() {
                        chat_messages.push(json!({"role": "user", "content": content}));
                    }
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
                        assistant["toolCalls"] = Value::Array(
                            tool_calls
                                .iter()
                                .map(|call| {
                                    tool_names.insert(call.id.clone(), call.name.clone());
                                    json!({
                                        "id": normalize_id.normalize(&call.id),
                                        "type": "function",
                                        "index": 0,
                                        "function": {
                                            "name": call.name,
                                            "arguments": call.input.to_string()
                                        }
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
                        "toolCallId": normalize_id.normalize(id),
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
            .map(mistral_function_tool)
            .collect::<Result<Vec<_>>>()?;
        let mut request = json!({
            "model": self.model,
            "stream": true,
            "messages": chat_messages
        });
        if !tool_definitions.is_empty() {
            request["tools"] = Value::Array(tool_definitions);
        }

        if let Some(temperature) = options.temperature {
            if !temperature.is_finite() {
                bail!("Mistral temperature must be a finite number");
            }
            request["temperature"] = json!(temperature);
        }
        if let Some(max_tokens) = options.max_tokens {
            request["maxTokens"] = json!(max_tokens);
        }
        if let Some(tool_choice) = options.tool_choice.as_ref() {
            request["toolChoice"] = mistral_tool_choice(tool_choice);
        }

        apply_mistral_reasoning(&mut request, model_record.as_ref(), options)?;
        if options.cache_retention != Some(CacheRetention::None)
            && let Some(session_id) = options.session_id.as_deref().filter(|id| !id.is_empty())
        {
            request["promptCacheKey"] = json!(session_id);
        }

        let call_context = ProviderCallContext {
            provider: "mistral".to_owned(),
            api: "mistral-conversations".to_owned(),
            model: self.model.clone(),
        };
        if let Some(hook) = options.on_payload.as_ref() {
            hook(&mut request, &call_context).await?;
        }

        let endpoint = mistral_endpoint(&self.base_url)?;
        let (headers, wire_headers) = mistral_request_headers(
            model_record.as_ref(),
            api_key,
            options.identity.as_ref(),
            options.headers.as_ref(),
            options
                .session_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .filter(|_| options.cache_retention != Some(CacheRetention::None)),
        )?;
        let body = serde_json::to_vec(&mistral_wire_payload(request))
            .context("encode Mistral Conversations request")?;
        let timeout_ms = options.timeout_ms.unwrap_or(60_000);
        let response = if let Some(transport) = options.http_transport.as_ref() {
            let send = transport.send(ProviderHttpRequest {
                method: ProviderHttpMethod::Post,
                url: endpoint.to_string(),
                headers: wire_headers,
                body: Some(body),
                timeout_ms: Some(timeout_ms),
            });
            let response = await_mistral_headers(send, options, timeout_ms).await?;
            MistralResponse::Injected(response)
        } else {
            let send = self
                .client
                .post(endpoint)
                .headers(headers)
                .body(body)
                .send();
            let response = await_mistral_headers(send, options, timeout_ms)
                .await?
                .context("send Mistral Conversations request")?;
            MistralResponse::Reqwest(response)
        };
        let metadata = response.metadata();
        if let Some(hook) = options.on_response.as_ref() {
            hook(&metadata, &call_context).await?;
        }
        let mut response = response;
        if !(200..300).contains(&metadata.status) {
            let body = response.read_all_body().await?;
            let body = truncate_chars(body.trim(), MAX_MISTRAL_ERROR_BODY_CHARS);
            if body.is_empty() {
                let detail = reqwest::StatusCode::from_u16(metadata.status)
                    .ok()
                    .and_then(|status| status.canonical_reason().map(str::to_owned))
                    .unwrap_or_else(|| format!("Request failed with status {}", metadata.status));
                bail!("Mistral API error ({}): {detail}", metadata.status);
            }
            bail!("Mistral API error ({}): {body}", metadata.status);
        }

        let mut text = String::new();
        let mut tool_calls = Vec::<StreamedToolCall>::new();
        let mut finish_reason: Option<String> = None;
        let mut usage = None;
        let mut response_id = None;
        let mut event_stream = MistralSseReader::new(response);
        while let Some(event) = event_stream.next_event(options.signal.as_ref()).await? {
            if event.trim() == "[DONE]" {
                break;
            }
            let payload: Value =
                serde_json::from_str(&event).context("parse Mistral streaming event")?;
            let Some(choices) = payload.get("choices").and_then(Value::as_array) else {
                bail!("Invalid Mistral streaming event");
            };
            if let Some(hook) = options.on_provider_stream_event.as_ref() {
                hook(&payload, &call_context).await?;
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
            let Some(choice) = choices.first() else {
                continue;
            };
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str)
                && !reason.is_empty()
            {
                finish_reason = Some(reason.to_owned());
            }

            let Some(delta) = choice.get("delta") else {
                continue;
            };
            if let Some(content) = delta.get("content") {
                match content {
                    Value::String(fragment) => push_text(fragment, &mut text, on_text)?,
                    Value::Array(chunks) => {
                        for chunk in chunks {
                            if let Some(fragment) = chunk.as_str() {
                                push_text(fragment, &mut text, on_text)?;
                                continue;
                            }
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
        }

        // Pi checks cancellation after consuming the stream, including when a complete
        // response (or [DONE]) was already buffered and therefore required no further read.
        if options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
        {
            bail!("Request was aborted");
        }

        let stop_reason = match finish_reason.as_deref() {
            Some("stop") => "stop",
            Some("length" | "model_length") => "length",
            Some("tool_calls") => "toolUse",
            Some("error") => bail!("Provider stopped with: error (server error)"),
            Some(reason) => bail!("Provider stopped with: {reason}"),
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
enum MistralResponse {
    Reqwest(Response),
    Injected(ProviderHttpResponse),
}

impl MistralResponse {
    fn metadata(&self) -> ProviderResponse {
        match self {
            Self::Injected(response) => response.metadata.clone(),
            Self::Reqwest(response) => ProviderResponse {
                status: response.status().as_u16(),
                headers: response
                    .headers()
                    .iter()
                    .filter_map(|(name, value)| {
                        value
                            .to_str()
                            .ok()
                            .map(|value| (name.as_str().to_owned(), value.to_owned()))
                    })
                    .collect(),
            },
        }
    }

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Reqwest(response) => response
                .chunk()
                .await
                .context("read Mistral stream")
                .map(|chunk| chunk.map(|chunk| chunk.to_vec())),
            Self::Injected(response) => response
                .body
                .next_chunk()
                .await
                .transpose()
                .context("read Mistral stream"),
        }
    }

    async fn read_all_body(&mut self) -> Result<String> {
        let mut body = Vec::new();
        while let Some(chunk) = self.next_chunk().await? {
            body.extend_from_slice(&chunk);
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
}

struct MistralSseReader {
    response: MistralResponse,
    buffer: Vec<u8>,
    finished: bool,
    first_frame: bool,
}

impl MistralSseReader {
    fn new(response: MistralResponse) -> Self {
        Self {
            response,
            buffer: Vec::new(),
            finished: false,
            first_frame: true,
        }
    }

    fn frame_data(&mut self, frame: &[u8]) -> Option<String> {
        let frame = String::from_utf8_lossy(frame);
        let initial = self.first_frame;
        self.first_frame = false;
        if initial {
            mistral_frame_data(frame.strip_prefix('\u{feff}').unwrap_or(&frame))
        } else {
            mistral_frame_data(&frame)
        }
    }

    async fn next_event(
        &mut self,
        signal: Option<&crate::CancellationToken>,
    ) -> Result<Option<String>> {
        if self.finished {
            return Ok(None);
        }
        loop {
            if let Some((frame_end, delimiter_len)) = find_mistral_frame_end(&self.buffer) {
                let frame = self.buffer.drain(..frame_end).collect::<Vec<_>>();
                self.buffer.drain(..delimiter_len);
                if let Some(data) = self.frame_data(&frame) {
                    return Ok(Some(data));
                }
                continue;
            }

            let chunk = if let Some(signal) = signal {
                tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("Mistral request was aborted"),
                    chunk = self.response.next_chunk() => chunk?,
                }
            } else {
                self.response.next_chunk().await?
            };
            let Some(chunk) = chunk else {
                self.finished = true;
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                let frame = std::mem::take(&mut self.buffer);
                return Ok(self.frame_data(&frame));
            };
            self.buffer.extend_from_slice(&chunk);
        }
    }
}

async fn await_mistral_headers<F, T, E>(
    request: F,
    options: &ProviderRequestOptions,
    timeout_ms: u64,
) -> Result<T>
where
    F: Future<Output = std::result::Result<T, E>>,
    E: Into<anyhow::Error>,
{
    let wait = tokio::time::timeout(Duration::from_millis(timeout_ms), request);
    let result = if let Some(signal) = options.signal.as_ref() {
        tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("Mistral request was aborted"),
            result = wait => result,
        }
    } else {
        wait.await
    };
    result
        .map_err(|_| anyhow::anyhow!("Mistral response headers timed out after {timeout_ms}ms"))?
        .map_err(Into::into)
}

fn mistral_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Function { name } => json!({
            "type": "function",
            "function": {"name": name}
        }),
    }
}

fn mistral_function_tool(tool: &ToolSpec) -> Result<Value> {
    use crate::tool_sampling::{ConstrainedSampling, StrictSampling};

    let Some(ConstrainedSampling::JsonSchema { strict }) = tool.constrained_sampling.as_ref()
    else {
        return Ok(json!({
            "type": "function",
            "function": {
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.input_schema,
                "strict": false
            }
        }));
    };

    match crate::make_strict_json_schema(&tool.input_schema) {
        Ok(parameters) => Ok(json!({
            "type": "function",
            "function": {
                "name": tool.name,
                "description": tool.description,
                "parameters": parameters,
                "strict": true
            }
        })),
        Err(_) if matches!(strict, StrictSampling::Prefer) => Ok(json!({
            "type": "function",
            "function": {
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.input_schema,
                "strict": false
            }
        })),
        Err(error) => bail!(
            "Tool {:?} requires JSON-schema constrained sampling, but {error}",
            tool.name
        ),
    }
}

fn mistral_wire_payload(mut payload: Value) -> Value {
    for (source, target) in [
        ("topP", "top_p"),
        ("maxTokens", "max_tokens"),
        ("randomSeed", "random_seed"),
        ("responseFormat", "response_format"),
        ("toolChoice", "tool_choice"),
        ("presencePenalty", "presence_penalty"),
        ("frequencyPenalty", "frequency_penalty"),
        ("parallelToolCalls", "parallel_tool_calls"),
        ("reasoningEffort", "reasoning_effort"),
        ("promptMode", "prompt_mode"),
        ("promptCacheKey", "prompt_cache_key"),
        ("safePrompt", "safe_prompt"),
    ] {
        remap_mistral_field(&mut payload, source, target);
    }
    if let Some(response_format) = payload.get_mut("response_format") {
        remap_mistral_field(response_format, "jsonSchema", "json_schema");
        if let Some(json_schema) = response_format.get_mut("json_schema") {
            remap_mistral_field(json_schema, "schemaDefinition", "schema");
        }
    }
    if let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            remap_mistral_field(message, "toolCalls", "tool_calls");
            remap_mistral_field(message, "toolCallId", "tool_call_id");
            if let Some(chunks) = message.get_mut("content").and_then(Value::as_array_mut) {
                for chunk in chunks {
                    for (source, target) in [
                        ("imageUrl", "image_url"),
                        ("documentUrl", "document_url"),
                        ("documentName", "document_name"),
                        ("fileId", "file_id"),
                        ("referenceIds", "reference_ids"),
                        ("inputAudio", "input_audio"),
                    ] {
                        remap_mistral_field(chunk, source, target);
                    }
                }
            }
        }
    }
    payload
}

fn remap_mistral_field(value: &mut Value, source: &str, target: &str) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    if let Some(value) = object.remove(source) {
        object.insert(target.to_owned(), value);
    }
}

fn apply_mistral_reasoning(
    request: &mut Value,
    model: Option<&ModelRecord>,
    options: &ProviderRequestOptions,
) -> Result<()> {
    if let Some(model) = model.filter(|model| model.capabilities.reasoning) {
        if let Some(level_map) = model.thinking_level_map.as_ref() {
            let level = options
                .reasoning
                .map(|level| clamp_mistral_thinking_level(level, level_map))
                .unwrap_or("off");
            let effort = if level != "off" {
                level_map
                    .get(level)
                    .and_then(Clone::clone)
                    .unwrap_or_else(|| "high".to_owned())
            } else {
                // Pi sends a mapped "off" value by default when a model defines one.
                let Some(effort) = level_map.get(level).and_then(Clone::clone) else {
                    return apply_explicit_mistral_reasoning(request, options);
                };
                effort
            };
            if !matches!(effort.as_str(), "none" | "low" | "medium" | "high" | "max") {
                bail!(
                    "Mistral model {:?} maps reasoning to unsupported effort {effort:?}",
                    model.id
                );
            }
            request["reasoningEffort"] = json!(effort);
        } else if options.reasoning.is_some() {
            request["promptMode"] = json!("reasoning");
        }
    }

    apply_explicit_mistral_reasoning(request, options)?;
    Ok(())
}

/// Apply the native Mistral fields after provider-neutral reasoning so explicit
/// values override an inferred value for that field. The two native fields are
/// independent and may both be present, as they are in Pi's Mistral payload.
fn apply_explicit_mistral_reasoning(
    request: &mut Value,
    options: &ProviderRequestOptions,
) -> Result<()> {
    if let Some(prompt_mode) = options.mistral_prompt_mode {
        request["promptMode"] = serde_json::to_value(prompt_mode)?;
    }
    if let Some(reasoning_effort) = options.mistral_reasoning_effort {
        request["reasoningEffort"] = serde_json::to_value(reasoning_effort)?;
    }
    Ok(())
}

fn clamp_mistral_thinking_level(
    requested: ThinkingLevel,
    level_map: &BTreeMap<String, Option<String>>,
) -> &'static str {
    let all_levels = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
    let available = all_levels
        .iter()
        .copied()
        .filter(|level| {
            let mapped = level_map.get(*level);
            if mapped.is_some_and(Option::is_none) {
                return false;
            }
            !matches!(*level, "xhigh" | "max") || mapped.is_some()
        })
        .collect::<Vec<_>>();
    let requested_index = all_levels
        .iter()
        .position(|level| *level == thinking_level_name(requested))
        .unwrap_or_default();
    if let Some(level) = available.iter().copied().find(|level| {
        all_levels
            .iter()
            .position(|candidate| candidate == level)
            .is_some_and(|index| index >= requested_index)
    }) {
        return level;
    }
    available
        .iter()
        .copied()
        .rev()
        .find(|level| {
            all_levels
                .iter()
                .position(|candidate| candidate == level)
                .is_some_and(|index| index < requested_index)
        })
        .or_else(|| available.first().copied())
        .unwrap_or("off")
}

fn thinking_level_name(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

fn mistral_request_headers(
    model: Option<&ModelRecord>,
    api_key: &str,
    identity: Option<&ClientIdentity>,
    overrides: Option<&ProviderHeaders>,
    session_id: Option<&str>,
) -> Result<(HeaderMap, BTreeMap<String, String>)> {
    let mut headers = HeaderMap::new();
    insert_mistral_header(&mut headers, "accept", "text/event-stream")?;
    insert_mistral_header(&mut headers, "authorization", &format!("Bearer {api_key}"))?;
    insert_mistral_header(&mut headers, "content-type", "application/json")?;
    insert_mistral_header(&mut headers, "user-agent", &mistral_user_agent(identity))?;

    if let Some(model) = model {
        for (name, value) in &model.headers {
            insert_mistral_header(&mut headers, name, value)?;
        }
    }
    if let Some(overrides) = overrides {
        for (name, value) in overrides {
            let name = HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid Mistral request header name {name:?}"))?;
            if let Some(value) = value {
                let value = HeaderValue::from_str(value)
                    .with_context(|| format!("invalid value for Mistral request header {name}"))?;
                headers.insert(name, value);
            } else {
                headers.remove(name);
            }
        }
    }

    let has_explicit_affinity = model.is_some_and(|model| {
        model
            .headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("x-affinity"))
    }) || overrides.is_some_and(|headers| {
        headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("x-affinity"))
    });
    if let Some(session_id) = session_id.filter(|_| !has_explicit_affinity) {
        insert_mistral_header(&mut headers, "x-affinity", session_id)?;
    }

    let wire_headers = headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_owned(), value.to_owned()))
        })
        .collect();
    Ok((headers, wire_headers))
}

fn insert_mistral_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<()> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("invalid Mistral request header name {name:?}"))?;
    let value = HeaderValue::from_str(value)
        .with_context(|| format!("invalid value for Mistral request header {name}"))?;
    headers.insert(name, value);
    Ok(())
}

fn mistral_user_agent(identity: Option<&ClientIdentity>) -> String {
    let identity = identity.cloned().unwrap_or_default();
    match identity.user_agent {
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
    }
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

/// Apply the transcript repair rules from pi-ai's `transformMessages` that fit
/// the current text-only message contract.
fn transform_mistral_transcript(messages: &[Message]) -> Vec<Message> {
    let mut result = Vec::with_capacity(messages.len());
    let mut pending_tool_calls = Vec::<(String, String)>::new();
    let mut existing_tool_result_ids = HashSet::<String>::new();

    for message in messages {
        match message {
            Message::Assistant {
                tool_calls,
                stop_reason,
                ..
            } => {
                close_mistral_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                if matches!(stop_reason.as_deref(), Some("error" | "aborted")) {
                    continue;
                }
                if !tool_calls.is_empty() {
                    pending_tool_calls = tool_calls
                        .iter()
                        .map(|call| (call.id.clone(), call.name.clone()))
                        .collect();
                    existing_tool_result_ids.clear();
                }
                result.push(message.clone());
            }
            Message::ToolResult { id, .. } => {
                existing_tool_result_ids.insert(id.clone());
                result.push(message.clone());
            }
            Message::User(_) | Message::UserWithImages { .. } => {
                close_mistral_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                result.push(message.clone());
            }
        }
    }
    close_mistral_tool_calls(
        &mut result,
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
    );
    result
}

fn close_mistral_tool_calls(
    result: &mut Vec<Message>,
    pending_tool_calls: &mut Vec<(String, String)>,
    existing_tool_result_ids: &mut HashSet<String>,
) {
    if pending_tool_calls.is_empty() {
        return;
    }
    for (id, _) in pending_tool_calls.drain(..) {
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

fn mistral_usage(value: &Value) -> Option<ProviderUsage> {
    let object = value.as_object()?;
    let reported_input_tokens = object
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let output_tokens = object
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let raw_cached_tokens = object
        .get("promptTokensDetails")
        .and_then(|details| details.get("cachedTokens"))
        .filter(|value| !value.is_null())
        .or_else(|| {
            object
                .get("prompt_tokens_details")
                .and_then(|details| details.get("cached_tokens"))
                .filter(|value| !value.is_null())
        })
        .or_else(|| {
            object
                .get("promptTokenDetails")
                .and_then(|details| details.get("cachedTokens"))
                .filter(|value| !value.is_null())
        })
        .or_else(|| {
            object
                .get("prompt_token_details")
                .and_then(|details| details.get("cached_tokens"))
                .filter(|value| !value.is_null())
        })
        .or_else(|| {
            object
                .get("numCachedTokens")
                .filter(|value| !value.is_null())
        })
        .or_else(|| {
            object
                .get("num_cached_tokens")
                .filter(|value| !value.is_null())
        });
    let cache_read_tokens = raw_cached_tokens
        .and_then(Value::as_u64)
        .unwrap_or_default()
        .min(reported_input_tokens);
    let input_tokens = reported_input_tokens.saturating_sub(cache_read_tokens);
    let total_tokens = object
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    Some(ProviderUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens: 0,
        total_tokens: if total_tokens > 0 {
            total_tokens
        } else {
            input_tokens
                .saturating_add(output_tokens)
                .saturating_add(cache_read_tokens)
        },
    })
}

fn mistral_endpoint(base_url: &str) -> Result<reqwest::Url> {
    let mut base = reqwest::Url::parse(base_url)
        .with_context(|| format!("invalid Mistral base URL: {base_url}"))?;
    let path = format!("{}/", base.path().trim_end_matches('/'));
    base.set_path(&path);
    base.join("v1/chat/completions")
        .context("build Mistral Conversations endpoint")
}

fn truncate_chars(text: &str, limit: usize) -> String {
    // Pi's truncateErrorText uses JavaScript string length/slice, which count
    // UTF-16 code units. Decode a sliced surrogate pair lossily because Rust
    // strings cannot contain an unpaired surrogate.
    let utf16 = text.encode_utf16().collect::<Vec<_>>();
    if utf16.len() > limit {
        let prefix = String::from_utf16_lossy(&utf16[..limit]);
        let truncated_units = utf16.len().saturating_sub(limit);
        format!("{prefix}... [truncated {truncated_units} chars]")
    } else {
        text.to_owned()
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
        format!("{prefix}{trimmed}")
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
        // Pi's parseToolCallArguments keeps the tool call and falls back to an
        // empty object for valid JSON values that aren't objects, while attaching
        // an argumentsError to the call. The current Rust ToolCall has no place
        // for that diagnostic, so preserve the call and match its argument value.
        let input = if input.is_object() { input } else { json!({}) };
        Ok(ToolCall {
            id: self.id,
            name: self.name,
            input,
        })
    }
}

/// Parse streamed arguments with Pi's malformed-string repair.
fn parse_tool_input(raw: &str) -> Result<Value> {
    match serde_json::from_str(raw) {
        Ok(value) => Ok(value),
        Err(_) => {
            let repaired = repair_json_strings(raw);
            if repaired != raw
                && let Ok(value) = serde_json::from_str(&repaired)
            {
                return Ok(value);
            }
            // Pi first salvages partial JSON, then falls back to an empty
            // object. This adapter follows that safe fallback when repair
            // cannot produce valid JSON; the agent discards calls from
            // length-truncated responses.
            Ok(json!({}))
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
    call.arguments.push_str(&argument_fragment);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_object_tool_arguments_keep_the_call_with_an_empty_object() {
        for arguments in ["[]", "null", "42", "\"text\""] {
            let call = StreamedToolCall {
                id: "call_123".to_owned(),
                name: "lookup".to_owned(),
                arguments: arguments.to_owned(),
                index: Some(0),
            }
            .finish()
            .expect("Pi keeps tool calls with non-object arguments");

            assert_eq!(call.input, json!({}), "arguments: {arguments}");
        }
    }
}
