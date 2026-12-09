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

use crate::runtime::{
    AssistantStreamEvent, CacheRetention, ClientAttribution, ClientIdentity, ProviderCallContext,
    ProviderHeaders, ProviderHttpMethod, ProviderHttpRequest, ProviderHttpResponse,
    ProviderRequestOptions, ProviderResponse, ProviderUsage, StandardUserAgent, ThinkingLevel,
    UserAgentMode,
    model::{
        Completion, Message, PiAssistantContent, PiTextContent, PiThinkingContent, PiToolCall,
        ToolCall, ToolSpec, parse_tool_call_arguments,
    },
    model_catalog::{ModelRecord, find_model},
};

use super::ToolChoice;
use super::callbacks::{StreamEventCallback, TextCallback};
use super::estimate;
use super::request::apply_on_payload_hook;
use super::sse::{SseFramer, SseFraming, data_line_values, join_data_lines};

const MISTRAL_TOOL_CALL_ID_LENGTH: usize = 9;
const MAX_MISTRAL_ERROR_BODY_CHARS: usize = 4000;
const MISTRAL_CONTEXT_SAFETY_TOKENS: u64 = 4096;
const MISTRAL_CONTEXT_SAFETY_PERCENT: u64 = 15;
const MISTRAL_CONTEXT_SAFETY_DENOMINATOR: u64 = 100;
const MISTRAL_MIN_OUTPUT_WITH_RATIO_MARGIN: u64 = 32768;

pub(crate) struct MistralProvider {
    pub client: Client,
    pub model: String,
    /// Pi's Mistral base URL is the API root, for example
    /// `https://api.mistral.ai`, without the `/v1` path.
    pub base_url: String,
    pub api_key: String,
    /// Model compatibility settings; `supportsStrictMode` gates strict tools.
    pub compat: Option<Value>,
}

impl MistralProvider {
    pub(crate) async fn complete_with_stream_events(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        let api_key = options
            .api_key
            .as_ref()
            .map(|api_key| api_key.expose_secret())
            .unwrap_or(&self.api_key);
        if api_key.is_empty() {
            bail!("No API key for provider: mistral");
        }

        let model_record = find_model("mistral", &self.model);
        // Pi gates image content on the selected model's declared input
        // modalities (transform-messages.ts:62-65). Unknown model IDs declare
        // no modality metadata, so they are treated as text-only like Pi.
        let supports_images = model_record.as_ref().is_some_and(|model| {
            model
                .capabilities
                .input_modalities
                .iter()
                .any(|modality| modality == "image")
        });
        // Pi's simple-stream adapter defaults maxTokens to the model's catalog
        // limit, then leaves context room for the request and a safety margin.
        let request_max_tokens = options
            .max_tokens
            .map(u64::from)
            .or_else(|| model_record.as_ref().map(|model| model.max_output_tokens));
        let context_tokens =
            request_max_tokens.map(|_| estimate::estimate_context_tokens(messages, system, tools));
        let messages = transform_mistral_transcript(messages, &self.model);
        let mut chat_messages = Vec::with_capacity(messages.len() + 1);
        let mut tool_names = HashMap::<String, String>::new();
        if !system.is_empty() {
            chat_messages.push(json!({"role": "system", "content": system}));
        }
        for message in &messages {
            match message {
                Message::Developer { text, .. } => {
                    chat_messages.push(json!({
                        "role": "user",
                        "content": crate::runtime::model::developer_turn_text(text)
                    }));
                }
                Message::User(content)
                | Message::UserAt { text: content, .. }
                | Message::Notification { text: content, .. } => {
                    chat_messages.push(
                        json!({"role": "user", "content": message.text_for_provider(content)}),
                    );
                }
                Message::UserWithImages { text, images, .. } => {
                    if !supports_images {
                        let mut content = Vec::with_capacity(
                            usize::from(!text.is_empty()) + usize::from(!images.is_empty()),
                        );
                        if !text.is_empty() {
                            content.push(json!({"type": "text", "text": text}));
                        }
                        if !images.is_empty() {
                            // Pi keeps this placeholder as a content item even
                            // when the turn also carries text
                            // (transform-messages.ts:12,67-73).
                            content.push(json!({
                                "type": "text",
                                "text": "(image omitted: model does not support images)"
                            }));
                        }
                        if !content.is_empty() {
                            chat_messages.push(json!({"role": "user", "content": content}));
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
                    text,
                    tool_calls,
                    replay,
                    ..
                } => {
                    let mut content_parts = Vec::new();
                    let blocks = replay_mistral_assistant_content(
                        text,
                        tool_calls,
                        replay.as_ref(),
                        &self.model,
                    );
                    let mut replay_tool_calls = Vec::new();
                    for block in blocks {
                        match block {
                            PiAssistantContent::Text(text)
                                if !text.text.trim_matches(is_ecmascript_whitespace).is_empty() =>
                            {
                                content_parts.push(json!({
                                    "type": "text",
                                    "text": text.text
                                }));
                            }
                            PiAssistantContent::Thinking(thinking)
                                if !thinking
                                    .thinking
                                    .trim_matches(is_ecmascript_whitespace)
                                    .is_empty() =>
                            {
                                content_parts.push(json!({
                                    "type": "thinking",
                                    "thinking": [{
                                        "type": "text",
                                        "text": thinking.thinking
                                    }]
                                }));
                            }
                            PiAssistantContent::ToolCall(call) => replay_tool_calls.push(call),
                            PiAssistantContent::Text(_) | PiAssistantContent::Thinking(_) => {}
                        }
                    }
                    if content_parts.is_empty() && replay_tool_calls.is_empty() {
                        continue;
                    }

                    let mut assistant = json!({"role": "assistant", "prefix": false});
                    if !content_parts.is_empty() {
                        assistant["content"] = Value::Array(content_parts);
                    }
                    if !replay_tool_calls.is_empty() {
                        assistant["toolCalls"] = Value::Array(
                            replay_tool_calls
                                .iter()
                                .map(|call| {
                                    tool_names.insert(call.id.clone(), call.name.clone());
                                    json!({
                                        "id": call.id,
                                        "type": "function",
                                        "index": 0,
                                        "function": {
                                            "name": call.name,
                                            "arguments": mistral_tool_arguments(&Value::Object(call.arguments.clone()))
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
                    replay,
                } => {
                    let replayed = replay.as_ref();
                    let is_error = replayed.map_or(*is_error, |result| result.is_error);
                    let (content, images) =
                        mistral_tool_result_content(content, replayed, is_error, supports_images);
                    let mut tool_result = json!({
                        "role": "tool",
                        "toolCallId": id,
                        "content": content
                    });
                    if let Some(name) = replayed
                        .map(|result| &result.tool_name)
                        .or_else(|| tool_names.get(id))
                    {
                        tool_result["name"] = json!(name);
                    }
                    if let Some(result_content) = tool_result["content"].as_array_mut() {
                        result_content.extend(images);
                    }
                    chat_messages.push(tool_result);
                }
            }
        }

        let supports_strict_mode = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("supportsStrictMode"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let tool_definitions = tools
            .iter()
            .map(|tool| mistral_function_tool(tool, supports_strict_mode))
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
            // Pi's JSON.stringify turns NaN and infinities into null in the payload.
            request["temperature"] = serde_json::Number::from_f64(temperature)
                .map(Value::Number)
                .unwrap_or(Value::Null);
        }
        if let Some(max_tokens) = request_max_tokens {
            let context_window = model_record
                .as_ref()
                .map(|model| model.context_window)
                .unwrap_or_default();
            request["maxTokens"] = json!(clamp_mistral_max_tokens(
                max_tokens,
                context_tokens.unwrap_or_default(),
                context_window
            ));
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
        apply_on_payload_hook(options.on_payload.as_ref(), &mut request, &call_context).await?;

        let endpoint = mistral_endpoint(&self.base_url)?;
        let (headers, wire_headers) = mistral_request_headers(
            model_record.as_ref(),
            &self.base_url,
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
            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
            MistralResponse::Injected {
                response,
                deadline,
                timeout_ms,
            }
        } else {
            let send = self
                .client
                .post(endpoint)
                .headers(headers)
                .body(body)
                .send();
            let response = await_mistral_headers(send, options, timeout_ms).await?;
            MistralResponse::Reqwest(response)
        };
        let metadata = response.metadata();
        if let Some(hook) = options.on_response.as_ref() {
            hook(&metadata, &call_context).await?;
        }
        let mut response = response;
        if !(200..300).contains(&metadata.status) {
            let body = response.read_all_body(options.signal.as_ref()).await?;
            let body = truncate_chars(
                body.trim_matches(is_ecmascript_whitespace),
                MAX_MISTRAL_ERROR_BODY_CHARS,
            );
            if body.is_empty() {
                let detail = metadata
                    .status_text
                    .as_deref()
                    .filter(|status_text| !status_text.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        reqwest::StatusCode::from_u16(metadata.status)
                            .ok()
                            .and_then(|status| status.canonical_reason().map(str::to_owned))
                    })
                    .unwrap_or_else(|| format!("Request failed with status {}", metadata.status));
                bail!("Mistral API error ({}): {detail}", metadata.status);
            }
            bail!("Mistral API error ({}): {body}", metadata.status);
        }
        // The response headers are in hand, so the assistant stream has started
        // even if the first SSE payload never arrives or fails to parse.
        on_stream_event(AssistantStreamEvent::Start)?;

        let mut text = String::new();
        let mut tool_calls = Vec::<StreamedToolCall>::new();
        let mut content_order = Vec::<MistralContentBlock>::new();
        let mut finish_reason: Option<String> = None;
        // pi-ai initializes every assistant response with a zeroed usage
        // record, even when the provider omits usage from the stream.
        let mut usage = Some(ProviderUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cost: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            total_tokens: 0,
        });
        let mut response_id = None;
        // Content index of each tool call block, in the order the calls were created.
        let mut tool_block_indexes = Vec::<usize>::new();
        let mut event_stream = MistralSseReader::new(response);
        while let Some(event) = event_stream.next_event(options.signal.as_ref()).await? {
            if event.trim_matches(is_ecmascript_whitespace) == "[DONE]" {
                break;
            }
            let payload: Value = serde_json::from_str(&event)?;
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

            let Some(delta) = choice.get("delta").filter(|delta| !delta.is_null()) else {
                bail!("Invalid Mistral streaming event");
            };
            if let Some(content) = delta.get("content") {
                match content {
                    Value::String(fragment) => append_mistral_text(
                        fragment,
                        &mut text,
                        &mut content_order,
                        on_text,
                        on_stream_event,
                    )?,
                    Value::Array(chunks) => {
                        for chunk in chunks {
                            if let Some(fragment) = chunk.as_str() {
                                append_mistral_text(
                                    fragment,
                                    &mut text,
                                    &mut content_order,
                                    on_text,
                                    on_stream_event,
                                )?;
                                continue;
                            }
                            match chunk.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(fragment) =
                                        chunk.get("text").and_then(Value::as_str)
                                    {
                                        append_mistral_text(
                                            fragment,
                                            &mut text,
                                            &mut content_order,
                                            on_text,
                                            on_stream_event,
                                        )?;
                                    }
                                }
                                Some("thinking") => {
                                    if let Some(thinking) =
                                        chunk.get("thinking").and_then(Value::as_array)
                                    {
                                        let mut fragment = String::new();
                                        for part in thinking {
                                            if let Some(text) =
                                                part.get("text").and_then(Value::as_str)
                                            {
                                                fragment.push_str(text);
                                            }
                                        }
                                        append_mistral_thinking(
                                            &fragment,
                                            &mut content_order,
                                            on_stream_event,
                                        )?;
                                    }
                                }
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
                    let call_count = tool_calls.len();
                    let (call_index, argument_fragment) =
                        merge_tool_delta(&mut tool_calls, tool_delta)?;
                    if call_index == call_count {
                        finish_mistral_block(&content_order, on_stream_event)?;
                        content_order.push(MistralContentBlock::ToolCall(call_index));
                        let content_index = content_order.len() - 1;
                        tool_block_indexes.push(content_index);
                        let call = &tool_calls[call_index];
                        on_stream_event(AssistantStreamEvent::ToolCallStart {
                            content_index,
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: String::new(),
                        })?;
                    }
                    on_stream_event(AssistantStreamEvent::ToolCallDelta {
                        content_index: tool_block_indexes[call_index],
                        delta: argument_fragment,
                    })?;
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

        let (stop_reason, error_message) = match finish_reason.as_deref() {
            Some("stop") => ("stop", None),
            Some("length" | "model_length") => ("length", None),
            Some("tool_calls") => ("toolUse", None),
            Some("error") => (
                "error",
                Some("Provider stopped with: error (server error)".to_owned()),
            ),
            Some(reason) => ("error", Some(format!("Provider stopped with: {reason}"))),
            None => (
                "error",
                Some("Mistral stream ended without a finish reason".to_owned()),
            ),
        };

        let tool_calls = tool_calls
            .into_iter()
            .map(StreamedToolCall::finish)
            .collect::<Result<Vec<_>>>()?;
        // Pi closes the trailing text or thinking block, then ends every open tool call.
        finish_mistral_block(&content_order, on_stream_event)?;
        for (call, content_index) in tool_calls.iter().zip(&tool_block_indexes) {
            on_stream_event(AssistantStreamEvent::ToolCallEnd {
                content_index: *content_index,
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.input.clone(),
                arguments_error: call.arguments_error.clone(),
            })?;
        }
        let content = content_order
            .into_iter()
            .filter_map(|block| match block {
                MistralContentBlock::Text(text) => Some(PiAssistantContent::Text(PiTextContent {
                    text,
                    text_signature: None,
                })),
                MistralContentBlock::Thinking(thinking) => {
                    Some(PiAssistantContent::Thinking(PiThinkingContent {
                        thinking,
                        thinking_signature: None,
                        redacted: None,
                    }))
                }
                MistralContentBlock::ToolCall(index) => tool_calls.get(index).map(|call| {
                    PiAssistantContent::ToolCall(PiToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.input.as_object().cloned().unwrap_or_default(),
                        thought_signature: None,
                        namespace: None,
                        arguments_error: call.arguments_error.clone(),
                    })
                }),
            })
            .collect();
        Ok(Completion {
            text,
            tool_calls,
            content,
            usage,
            cost_multiplier: None,
            stop_reason: Some(stop_reason.to_owned()),
            response_id,
            raw_stop_reason: finish_reason,
            error_message,
            ..Completion::default()
        })
    }
}

/// Mistral's upstream adapter accepts all SSE line endings, combines repeated
/// `data:` fields, and stops consuming the response once it sees `[DONE]`.
enum MistralResponse {
    Reqwest(Response),
    Injected {
        response: ProviderHttpResponse,
        deadline: tokio::time::Instant,
        timeout_ms: u64,
    },
}

impl MistralResponse {
    fn metadata(&self) -> ProviderResponse {
        match self {
            Self::Injected { response, .. } => response.metadata.clone(),
            Self::Reqwest(response) => ProviderResponse {
                status: response.status().as_u16(),
                status_text: response.status().canonical_reason().map(str::to_owned),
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
            Self::Reqwest(response) => Ok(response.chunk().await?.map(|chunk| chunk.to_vec())),
            Self::Injected {
                response,
                deadline,
                timeout_ms,
            } => match tokio::time::timeout_at(*deadline, response.body.next_chunk()).await {
                Ok(chunk) => chunk.transpose().map_err(anyhow::Error::new),
                Err(_) => bail!("Mistral request timed out after {timeout_ms}ms"),
            },
        }
    }

    async fn read_all_body(
        &mut self,
        signal: Option<&crate::runtime::CancellationToken>,
    ) -> Result<String> {
        let mut body = Vec::new();
        loop {
            if signal.is_some_and(|signal| signal.is_cancelled()) {
                bail!("Mistral request was aborted");
            }
            let chunk = if let Some(signal) = signal {
                tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("Mistral request was aborted"),
                    chunk = self.next_chunk() => chunk?,
                }
            } else {
                self.next_chunk().await?
            };
            let Some(chunk) = chunk else {
                break;
            };
            body.extend_from_slice(&chunk);
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
}

struct MistralSseReader {
    response: MistralResponse,
    framer: SseFramer,
}

impl MistralSseReader {
    fn new(response: MistralResponse) -> Self {
        Self {
            response,
            framer: SseFramer::new(SseFraming::AnyLineEnding).strip_first_bom(),
        }
    }

    async fn next_event(
        &mut self,
        signal: Option<&crate::runtime::CancellationToken>,
    ) -> Result<Option<String>> {
        if self.framer.is_finished() {
            return Ok(None);
        }
        loop {
            if signal.is_some_and(|signal| signal.is_cancelled()) {
                bail!("Mistral request was aborted");
            }
            if let Some(frame) = self.framer.next_frame() {
                if let Some(data) = mistral_frame_data(&frame) {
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
                self.framer.finish();
                // A final event may arrive without its closing blank line.
                return Ok(self
                    .framer
                    .take_remaining()
                    .and_then(|frame| mistral_frame_data(&frame)));
            };
            self.framer.push(&chunk)?;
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
        ToolChoice::Any => json!("any"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Function { name } => json!({
            "type": "function",
            "function": {"name": name}
        }),
    }
}

fn mistral_function_tool(tool: &ToolSpec, supports_strict_mode: bool) -> Result<Value> {
    use crate::runtime::tool_sampling::{ConstrainedSampling, StrictSampling};

    let plain_tool = |parameters: &Value| {
        json!({
            "type": "function",
            "function": {
                "name": tool.name,
                "description": tool.description,
                "parameters": parameters,
                "strict": false
            }
        })
    };

    let Some(ConstrainedSampling::JsonSchema { strict }) = tool.constrained_sampling.as_ref()
    else {
        return Ok(plain_tool(&tool.input_schema));
    };

    if !supports_strict_mode {
        if *strict == StrictSampling::Require {
            bail!(
                "Tool \"{}\" requires JSON-schema constrained sampling, but strict tools are unsupported.",
                tool.name
            );
        }
        return Ok(plain_tool(&tool.input_schema));
    }

    match crate::runtime::make_strict_json_schema(&tool.input_schema) {
        Ok(parameters) => Ok(json!({
            "type": "function",
            "function": {
                "name": tool.name,
                "description": tool.description,
                "parameters": parameters,
                "strict": true
            }
        })),
        Err(_) if matches!(strict, StrictSampling::Prefer) => Ok(plain_tool(&tool.input_schema)),
        Err(error) => bail!(
            "Tool \"{}\" requires JSON-schema constrained sampling, but {error}.",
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
    base_url: &str,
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
    if let Some(attribution) = identity.and_then(|identity| identity.attribution.as_ref()) {
        let host = reqwest::Url::parse(base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        if base_url.contains("openrouter.ai") {
            insert_mistral_attribution_headers(&mut headers, attribution, "openrouter")?;
        } else if host.as_deref() == Some("integrate.api.nvidia.com") {
            insert_mistral_attribution_headers(&mut headers, attribution, "nvidia")?;
        } else if host.as_deref() == Some("opencode.ai") {
            insert_mistral_attribution_headers(&mut headers, attribution, "opencode")?;
        }
    }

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

fn insert_mistral_attribution_headers(
    headers: &mut HeaderMap,
    attribution: &ClientAttribution,
    target: &str,
) -> Result<()> {
    match target {
        "openrouter" => {
            insert_mistral_header(headers, "HTTP-Referer", &attribution.url)?;
            insert_mistral_header(headers, "X-OpenRouter-Title", &attribution.name)?;
            if let Some(categories) = attribution
                .categories
                .as_ref()
                .filter(|categories| !categories.is_empty())
            {
                insert_mistral_header(headers, "X-OpenRouter-Categories", &categories.join(","))?;
            }
        }
        "nvidia" => {
            let mut chars = attribution.name.chars();
            let origin = chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default();
            insert_mistral_header(headers, "X-BILLING-INVOKE-ORIGIN", &origin)?;
        }
        "opencode" => {
            insert_mistral_header(headers, "x-opencode-client", &attribution.name)?;
        }
        _ => {}
    }
    Ok(())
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

fn mistral_frame_data(frame: &str) -> Option<String> {
    let data = join_data_lines(
        data_line_values(frame).map(|line| line.trim_start_matches(is_ecmascript_whitespace)),
    )?;
    let trimmed = data.trim_matches(is_ecmascript_whitespace);
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == data.len() {
        Some(data)
    } else {
        Some(trimmed.to_owned())
    }
}

/// Pi uses JavaScript `String.trim`/`trimStart` when converting Mistral input.
/// Rust's `char::is_whitespace` includes U+0085 and excludes U+FEFF.
fn is_ecmascript_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn replay_mistral_assistant_content(
    text: &str,
    tool_calls: &[ToolCall],
    replay: Option<&crate::runtime::model::PiAssistantMessage>,
    model: &str,
) -> Vec<PiAssistantContent> {
    let Some(replay) = replay.filter(|replay| !replay.content.is_empty()) else {
        let mut content = Vec::with_capacity(tool_calls.len() + usize::from(!text.is_empty()));
        if !text.is_empty() {
            content.push(PiAssistantContent::Text(PiTextContent {
                text: text.to_owned(),
                text_signature: None,
            }));
        }
        content.extend(tool_calls.iter().map(|call| {
            PiAssistantContent::ToolCall(PiToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.input.as_object().cloned().unwrap_or_default(),
                thought_signature: None,
                namespace: None,
                arguments_error: call.arguments_error.clone(),
            })
        }));
        return content;
    };

    let same_source = replay.provider == "mistral"
        && replay.api == "mistral-conversations"
        && replay.model == model;
    replay
        .content
        .iter()
        .filter_map(|block| match block {
            PiAssistantContent::Thinking(thinking) => {
                if !same_source
                    || (thinking.redacted != Some(true)
                        && thinking.thinking_signature.is_none()
                        && thinking.thinking.trim().is_empty())
                {
                    None
                } else {
                    Some(PiAssistantContent::Thinking(thinking.clone()))
                }
            }
            PiAssistantContent::Text(text) => {
                let mut text = text.clone();
                if !same_source {
                    text.text_signature = None;
                }
                Some(PiAssistantContent::Text(text))
            }
            PiAssistantContent::ToolCall(call) => {
                let mut call = call.clone();
                if !same_source {
                    call.thought_signature = None;
                }
                Some(PiAssistantContent::ToolCall(call))
            }
        })
        .collect()
}

fn assistant_turn_is_incomplete(
    stop_reason: Option<&str>,
    replay: Option<&crate::runtime::model::PiAssistantMessage>,
) -> bool {
    matches!(stop_reason, Some("error" | "aborted"))
        || replay.is_some_and(|replay| {
            matches!(
                replay.stop_reason,
                crate::runtime::model::PiStopReason::Error
                    | crate::runtime::model::PiStopReason::Aborted
            )
        })
}

/// Apply the transcript repair rules from pi-ai's `transformMessages`.
fn transform_mistral_transcript(messages: &[Message], model: &str) -> Vec<Message> {
    let mut id_normalizer = MistralToolCallIdNormalizer::default();
    let mut transformed = Vec::with_capacity(messages.len());
    for message in messages {
        let mut message = message.clone();
        match &mut message {
            Message::Assistant {
                tool_calls, replay, ..
            } => {
                let same_source = replay.as_ref().is_some_and(|replay| {
                    replay.provider == "mistral"
                        && replay.api == "mistral-conversations"
                        && replay.model == model
                });
                if !same_source {
                    if let Some(replay) =
                        replay.as_mut().filter(|replay| !replay.content.is_empty())
                    {
                        for block in &mut replay.content {
                            if let PiAssistantContent::ToolCall(call) = block {
                                call.id = id_normalizer.normalize(&call.id);
                            }
                        }
                    } else {
                        for call in tool_calls {
                            call.id = id_normalizer.normalize(&call.id);
                        }
                    }
                }
            }
            Message::ToolResult { id, .. } => {
                *id = id_normalizer.normalize_if_mapped(id);
            }
            Message::User(_)
            | Message::UserAt { .. }
            | Message::UserWithImages { .. }
            | Message::Developer { .. }
            | Message::Notification { .. } => {}
        }
        transformed.push(message);
    }

    let mut result = Vec::with_capacity(transformed.len());
    let mut pending_tool_calls = Vec::<(String, String)>::new();
    let mut existing_tool_result_ids = HashSet::<String>::new();
    let mut dropped_tool_call_ids = HashSet::<String>::new();
    let mut after_dropped_assistant = false;

    for message in &transformed {
        match message {
            Message::Assistant {
                tool_calls,
                stop_reason,
                replay,
                text,
                ..
            } => {
                close_mistral_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                if assistant_turn_is_incomplete(stop_reason.as_deref(), replay.as_ref()) {
                    for call in tool_calls {
                        dropped_tool_call_ids.insert(call.id.clone());
                    }
                    if let Some(replay) = replay {
                        for block in &replay.content {
                            if let PiAssistantContent::ToolCall(call) = block {
                                dropped_tool_call_ids.insert(call.id.clone());
                            }
                        }
                    }
                    after_dropped_assistant = true;
                    continue;
                }
                after_dropped_assistant = false;
                let calls =
                    replay_mistral_assistant_content(text, tool_calls, replay.as_ref(), model)
                        .into_iter()
                        .filter_map(|block| match block {
                            PiAssistantContent::ToolCall(call) => Some((call.id, call.name)),
                            PiAssistantContent::Text(_) | PiAssistantContent::Thinking(_) => None,
                        })
                        .collect::<Vec<_>>();
                for (id, _) in &calls {
                    dropped_tool_call_ids.remove(id);
                }
                if !calls.is_empty() {
                    pending_tool_calls = calls
                        .iter()
                        .map(|(id, name)| (id.clone(), name.clone()))
                        .collect();
                    existing_tool_result_ids.clear();
                }
                result.push(message.clone());
            }
            Message::ToolResult { id, .. } => {
                if (after_dropped_assistant && pending_tool_calls.is_empty())
                    || dropped_tool_call_ids.contains(id.as_str())
                {
                    continue;
                }
                existing_tool_result_ids.insert(id.clone());
                result.push(message.clone());
            }
            Message::User(_)
            | Message::UserAt { .. }
            | Message::UserWithImages { .. }
            | Message::Developer { .. }
            | Message::Notification { .. } => {
                close_mistral_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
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
                replay: None,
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
    // Pi accepts any finite cached-token count and clamps it to the prompt
    // size (mistral-conversations.ts:547-566).
    let cache_read_tokens = raw_cached_tokens
        .and_then(Value::as_f64)
        .filter(|tokens| tokens.is_finite())
        .unwrap_or_default()
        .clamp(0.0, reported_input_tokens as f64) as u64;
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
        cost: None,
        cache_write_1h_tokens: None,
        reasoning_tokens: None,
        total_tokens: if total_tokens > 0 {
            total_tokens
        } else {
            input_tokens
                .saturating_add(output_tokens)
                .saturating_add(cache_read_tokens)
        },
    })
}

fn clamp_mistral_max_tokens(max_tokens: u64, context_tokens: u64, context_window: u64) -> u64 {
    if context_window == 0 {
        return max_tokens.max(1);
    }

    let ratio_margin = context_tokens
        .saturating_mul(MISTRAL_CONTEXT_SAFETY_PERCENT)
        .saturating_add(MISTRAL_CONTEXT_SAFETY_DENOMINATOR - 1)
        / MISTRAL_CONTEXT_SAFETY_DENOMINATOR;
    let margin = MISTRAL_CONTEXT_SAFETY_TOKENS.max(ratio_margin);
    let mut room = context_window.saturating_sub(context_tokens.saturating_add(margin));
    if room < MISTRAL_MIN_OUTPUT_WITH_RATIO_MARGIN {
        room = MISTRAL_MIN_OUTPUT_WITH_RATIO_MARGIN.min(
            context_window
                .saturating_sub(context_tokens.saturating_add(MISTRAL_CONTEXT_SAFETY_TOKENS)),
        );
    }
    max_tokens.min(room.max(1))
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

fn push_text(fragment: &str, text: &mut String, on_text: &mut TextCallback<'_>) -> Result<()> {
    if fragment.is_empty() {
        return Ok(());
    }
    text.push_str(fragment);
    on_text(fragment)
}

enum MistralContentBlock {
    Text(String),
    Thinking(String),
    ToolCall(usize),
}

/// Closes the trailing text or thinking block, mirroring Pi's `finishCurrentBlock`.
fn finish_mistral_block(
    content: &[MistralContentBlock],
    on_stream_event: &mut StreamEventCallback<'_>,
) -> Result<()> {
    let Some(block) = content.last() else {
        return Ok(());
    };
    let content_index = content.len() - 1;
    match block {
        MistralContentBlock::Text(text) => {
            on_stream_event(AssistantStreamEvent::TextEnd {
                content_index,
                content: text.clone(),
            })?;
        }
        MistralContentBlock::Thinking(thinking) => {
            on_stream_event(AssistantStreamEvent::ThinkingEnd {
                content_index,
                content: thinking.clone(),
            })?;
        }
        MistralContentBlock::ToolCall(_) => {}
    }
    Ok(())
}

fn append_mistral_text(
    fragment: &str,
    text: &mut String,
    content: &mut Vec<MistralContentBlock>,
    on_text: &mut TextCallback<'_>,
    on_stream_event: &mut StreamEventCallback<'_>,
) -> Result<()> {
    if fragment.is_empty() {
        return Ok(());
    }
    let starts_block = !matches!(content.last(), Some(MistralContentBlock::Text(_)));
    if starts_block {
        finish_mistral_block(content, on_stream_event)?;
    }
    push_text(fragment, text, on_text)?;
    match content.last_mut() {
        Some(MistralContentBlock::Text(current)) => current.push_str(fragment),
        _ => content.push(MistralContentBlock::Text(fragment.to_owned())),
    }
    let content_index = content.len() - 1;
    if starts_block {
        on_stream_event(AssistantStreamEvent::TextStart { content_index })?;
    }
    on_stream_event(AssistantStreamEvent::TextDelta {
        content_index,
        delta: fragment.to_owned(),
    })
}

fn append_mistral_thinking(
    fragment: &str,
    content: &mut Vec<MistralContentBlock>,
    on_stream_event: &mut StreamEventCallback<'_>,
) -> Result<()> {
    if fragment.is_empty() {
        return Ok(());
    }
    let starts_block = !matches!(content.last(), Some(MistralContentBlock::Thinking(_)));
    if starts_block {
        finish_mistral_block(content, on_stream_event)?;
    }
    match content.last_mut() {
        Some(MistralContentBlock::Thinking(current)) => current.push_str(fragment),
        _ => content.push(MistralContentBlock::Thinking(fragment.to_owned())),
    }
    let content_index = content.len() - 1;
    if starts_block {
        on_stream_event(AssistantStreamEvent::ThinkingStart { content_index })?;
    }
    on_stream_event(AssistantStreamEvent::ThinkingDelta {
        content_index,
        delta: fragment.to_owned(),
    })
}

fn mistral_tool_result_content(
    fallback_text: &str,
    replay: Option<&crate::runtime::model::PiToolResultMessage>,
    is_error: bool,
    supports_images: bool,
) -> (Vec<Value>, Vec<Value>) {
    let mut text_parts = Vec::new();
    let mut image_parts = Vec::new();
    let mut has_images = false;
    let omitted_image_placeholder = "(tool image omitted: model does not support images)";
    let mut previous_was_omitted_image = false;

    if let Some(replay) = replay {
        for part in &replay.content {
            match part {
                crate::runtime::model::PiInputContent::Text(text) => {
                    text_parts.push(text.text.clone());
                    previous_was_omitted_image = text.text == omitted_image_placeholder;
                }
                crate::runtime::model::PiInputContent::Image(image) => {
                    if supports_images {
                        has_images = true;
                        image_parts.push(json!({
                            "type": "image_url",
                            "imageUrl": format!("data:{};base64,{}", image.mime_type, image.data)
                        }));
                    } else if !previous_was_omitted_image {
                        // `transformMessages` replaces unsupported tool images before the
                        // adapter joins the result's text blocks.
                        text_parts.push(omitted_image_placeholder.to_owned());
                        previous_was_omitted_image = true;
                    }
                }
            }
        }
    } else {
        text_parts.push(fallback_text.to_owned());
    }

    let text = if replay.is_some() {
        text_parts.join("\n")
    } else {
        fallback_text.to_owned()
    };
    let formatted_text =
        build_mistral_tool_result_text(&text, has_images, supports_images, is_error);
    (
        vec![json!({"type": "text", "text": formatted_text})],
        image_parts,
    )
}

fn build_mistral_tool_result_text(
    text: &str,
    has_images: bool,
    supports_images: bool,
    is_error: bool,
) -> String {
    let trimmed = text.trim_matches(is_ecmascript_whitespace);
    let error_prefix = if is_error { "[tool error] " } else { "" };
    if !trimmed.is_empty() {
        let image_suffix = if has_images && !supports_images {
            "\n[tool image omitted: model does not support images]"
        } else {
            ""
        };
        return format!("{error_prefix}{trimmed}{image_suffix}");
    }

    if has_images {
        if supports_images {
            return format!("{error_prefix}(see attached image)");
        }
        return format!("{error_prefix}(image omitted: model does not support images)");
    }
    format!("{error_prefix}(no tool output)")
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

    fn normalize_if_mapped(&self, id: &str) -> String {
        self.ids.get(id).cloned().unwrap_or_else(|| id.to_owned())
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
        let (input, arguments_error) = parse_tool_call_arguments(&self.arguments);
        Ok(ToolCall {
            id: self.id,
            name: self.name,
            input,
            arguments_error,
        })
    }
}

/// Merges one tool-call delta and reports the position of the call it merged
/// into together with the argument fragment that delta appended.
fn merge_tool_delta(calls: &mut Vec<StreamedToolCall>, delta: &Value) -> Result<(usize, String)> {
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
            // Pi keys each delta with `index ?? callId`. An indexed call must
            // not be matched by its derived ID when a later delta omits index:
            // those are different keys in Pi's Map and open separate calls.
            .unwrap_or_else(|| call.index.is_none() && call.id == id)
    });

    let function = delta.get("function");
    let name = function
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = function.and_then(|value| value.get("arguments"));
    let argument_fragment = match arguments {
        Some(Value::String(fragment)) => fragment.clone(),
        Some(value) if mistral_js_truthy(value) => serde_json::to_string(
            &crate::runtime::classifier::js_order_classifier_value(value.clone()),
        )?,
        // Pi uses `JSON.stringify(arguments || {})`, so falsy or absent chunks append `{}`.
        _ => "{}".to_owned(),
    };

    // Resolve the index before taking the mutable borrow so the length read
    // does not overlap it.
    let call_index = position.unwrap_or(calls.len());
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
    Ok((call_index, argument_fragment))
}

fn mistral_js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_none_or(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn mistral_tool_arguments(value: &Value) -> String {
    if !mistral_js_truthy(value) {
        return "{}".to_owned();
    }
    crate::runtime::classifier::js_order_classifier_value(value.clone()).to_string()
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        future::Future,
        pin::Pin,
        sync::{Arc, Mutex},
    };

    use super::*;
    use crate::runtime::{ProviderResponseBody, ProviderTransport};

    #[derive(Default)]
    struct ScriptedTransport {
        responses: Mutex<VecDeque<(u16, String)>>,
        requests: Mutex<Vec<ProviderHttpRequest>>,
    }

    impl ScriptedTransport {
        fn with_responses(responses: Vec<(u16, String)>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl ProviderTransport for ScriptedTransport {
        fn send<'a>(
            &'a self,
            request: ProviderHttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>> {
            self.requests.lock().unwrap().push(request);
            let (status, payload) = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((200, String::new()));
            Box::pin(async move {
                let (sender, body) = ProviderResponseBody::channel(1);
                let _ = sender.send(Ok(payload.into_bytes())).await;
                drop(sender);
                Ok(ProviderHttpResponse {
                    metadata: ProviderResponse {
                        status,
                        status_text: None,
                        headers: Default::default(),
                    },
                    body,
                })
            })
        }
    }

    fn provider() -> MistralProvider {
        MistralProvider {
            client: Client::new(),
            model: "mistral-test".to_owned(),
            base_url: "https://api.mistral.ai".to_owned(),
            api_key: "test-key".to_owned(),
            compat: None,
        }
    }

    fn sse(payload: Value) -> String {
        format!("data: {payload}\n\n")
    }

    fn completion_body(reason: &str, usage: Value) -> String {
        [
            sse(json!({
                "id": "chatcmpl_1",
                "choices": [{"delta": {"content": "hello"}, "finish_reason": Value::Null}],
                "usage": usage,
            })),
            sse(json!({
                "id": "chatcmpl_1",
                "choices": [{"delta": {}, "finish_reason": reason}],
            })),
            "data: [DONE]\n\n".to_owned(),
        ]
        .concat()
    }

    async fn complete(
        transport: Arc<ScriptedTransport>,
        options: ProviderRequestOptions,
    ) -> (Result<Completion>, Vec<AssistantStreamEvent>) {
        let mut events = Vec::new();
        let result = provider()
            .complete_with_stream_events(
                &[Message::User("go".to_owned())],
                "system",
                &[],
                &ProviderRequestOptions {
                    http_transport: Some(transport),
                    ..options
                },
                &mut |_| Ok(()),
                &mut |event| {
                    events.push(event);
                    Ok(())
                },
            )
            .await;
        (result, events)
    }

    #[tokio::test]
    async fn stream_emits_start_before_the_first_payload_and_reports_usage() {
        let transport = Arc::new(ScriptedTransport::with_responses(vec![(
            200,
            completion_body(
                "stop",
                json!({
                    "prompt_tokens": 12,
                    "completion_tokens": 3,
                    "total_tokens": 17,
                    "prompt_tokens_details": {"cached_tokens": 2},
                }),
            ),
        )]));
        let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
        let completion = completion.expect("Mistral completion");

        assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AssistantStreamEvent::Start))
                .count(),
            1
        );
        assert_eq!(completion.text, "hello");
        assert_eq!(completion.stop_reason.as_deref(), Some("stop"));
        let usage = completion.usage.expect("usage");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.cache_read_tokens, 2);
        assert_eq!(usage.output_tokens, 3);
        assert_eq!(usage.total_tokens, 17);
    }

    #[tokio::test]
    async fn stream_maps_stop_reasons_and_rejects_unknown_reasons() {
        for (reason, expected) in [
            ("stop", "stop"),
            ("length", "length"),
            ("model_length", "length"),
            ("tool_calls", "toolUse"),
        ] {
            let transport = Arc::new(ScriptedTransport::with_responses(vec![(
                200,
                completion_body(reason, json!({})),
            )]));
            let (completion, _) = complete(transport, ProviderRequestOptions::default()).await;
            let completion = completion.expect("Mistral completion");
            assert_eq!(completion.stop_reason.as_deref(), Some(expected));
            assert_eq!(completion.error_message, None);
        }

        let transport = Arc::new(ScriptedTransport::with_responses(vec![(
            200,
            completion_body("mystery", json!({})),
        )]));
        let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
        let completion = completion.expect("Mistral completion");
        assert_eq!(completion.stop_reason.as_deref(), Some("error"));
        assert!(
            completion
                .error_message
                .as_deref()
                .is_some_and(|message| message.contains("mystery"))
        );
        assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
    }

    #[tokio::test]
    async fn error_before_first_payload_still_emits_start() {
        let transport = Arc::new(ScriptedTransport::with_responses(vec![(
            200,
            "data: not-json\n\n".to_owned(),
        )]));
        let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
        assert!(completion.is_err());
        assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
    }

    #[tokio::test]
    async fn ignores_retry_options_and_sends_timeout_and_cache_key() {
        let transport = Arc::new(ScriptedTransport::with_responses(vec![
            (500, "server exploded".to_owned()),
            (200, completion_body("stop", json!({}))),
        ]));
        let (completion, events) = complete(
            transport.clone(),
            ProviderRequestOptions {
                max_retries: Some(3),
                timeout_ms: Some(1_234),
                cache_retention: Some(CacheRetention::Long),
                session_id: Some("session-1".to_owned()),
                ..Default::default()
            },
        )
        .await;
        assert!(completion.is_err());
        // Mistral does not implement automatic retries.
        let requests = transport.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].timeout_ms, Some(1_234));
        assert_eq!(
            requests[0].headers.get("x-affinity").map(String::as_str),
            Some("session-1")
        );
        let body: Value = serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["prompt_cache_key"], "session-1");
        assert!(events.is_empty(), "HTTP errors must not start the stream");
    }

    #[tokio::test]
    async fn non_2xx_error_body_read_honors_cancellation() {
        struct HangingErrorTransport;

        impl ProviderTransport for HangingErrorTransport {
            fn send<'a>(
                &'a self,
                _request: ProviderHttpRequest,
            ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>>
            {
                Box::pin(async {
                    let (sender, body) = ProviderResponseBody::channel(1);
                    tokio::spawn(async move {
                        std::future::pending::<()>().await;
                        drop(sender);
                    });
                    Ok(ProviderHttpResponse {
                        metadata: ProviderResponse {
                            status: 500,
                            status_text: Some("Internal Server Error".to_owned()),
                            headers: BTreeMap::new(),
                        },
                        body,
                    })
                })
            }
        }

        let provider = provider();
        let signal = crate::runtime::CancellationToken::new();
        let cancel_handle = signal.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel_handle.cancel();
        });
        let options = ProviderRequestOptions {
            http_transport: Some(Arc::new(HangingErrorTransport)),
            signal: Some(signal),
            timeout_ms: Some(5_000),
            ..Default::default()
        };
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            provider.complete_with_stream_events(
                &[Message::User("hi".to_owned())],
                "",
                &[],
                &options,
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            ),
        )
        .await
        .expect("abort must interrupt stalled error body read")
        .expect_err("aborted error read must fail");
        assert!(
            error.to_string().contains("aborted"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn injected_stalled_sse_stream_honors_timeout() {
        struct HangingSseTransport;

        impl ProviderTransport for HangingSseTransport {
            fn send<'a>(
                &'a self,
                _request: ProviderHttpRequest,
            ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>>
            {
                Box::pin(async {
                    let (sender, body) = ProviderResponseBody::channel(1);
                    tokio::spawn(async move {
                        std::future::pending::<()>().await;
                        drop(sender);
                    });
                    Ok(ProviderHttpResponse {
                        metadata: ProviderResponse {
                            status: 200,
                            status_text: Some("OK".to_owned()),
                            headers: BTreeMap::new(),
                        },
                        body,
                    })
                })
            }
        }

        let provider = provider();
        let options = ProviderRequestOptions {
            http_transport: Some(Arc::new(HangingSseTransport)),
            timeout_ms: Some(40),
            ..Default::default()
        };
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            provider.complete_with_stream_events(
                &[Message::User("hi".to_owned())],
                "",
                &[],
                &options,
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            ),
        )
        .await
        .expect("timeout must interrupt stalled SSE stream")
        .expect_err("timed out stream must fail");
        assert!(
            error.to_string().contains("timed out"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn mistral_transcript_drops_orphaned_results_but_keeps_reused_tool_call_ids() {
        let messages = vec![
            Message::User("first".to_owned()),
            Message::Assistant {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_0".to_owned(),
                    name: "read".to_owned(),
                    input: json!({}),
                    arguments_error: None,
                }],
                usage: None,
                stop_reason: Some("aborted".to_owned()),
                response_id: None,
                replay: None,
            },
            Message::ToolResult {
                id: "call_0".to_owned(),
                content: "stale result".to_owned(),
                is_error: false,
                replay: None,
            },
            Message::User("retry".to_owned()),
            Message::Assistant {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_0".to_owned(),
                    name: "read".to_owned(),
                    input: json!({}),
                    arguments_error: None,
                }],
                usage: None,
                stop_reason: Some("toolUse".to_owned()),
                response_id: None,
                replay: None,
            },
            Message::ToolResult {
                id: "call_0".to_owned(),
                content: "fresh result".to_owned(),
                is_error: false,
                replay: None,
            },
        ];

        let repaired = transform_mistral_transcript(&messages, "mistral-large-latest");
        let tool_results = repaired
            .iter()
            .filter_map(|message| match message {
                Message::ToolResult { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(tool_results, vec!["fresh result"]);
    }
}

#[cfg(test)]
mod strict_tool_tests {
    use super::*;
    use crate::runtime::tool_sampling::{ConstrainedSampling, StrictSampling};

    fn strict_tool(policy: StrictSampling) -> ToolSpec {
        ToolSpec {
            name: "lookup".to_owned(),
            description: "Look up a value".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            }),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema { strict: policy }),
            execution_mode: None,
        }
    }

    #[test]
    fn strict_tools_are_opt_in() {
        let tool = strict_tool(StrictSampling::Prefer);
        let plain = mistral_function_tool(&tool, false).expect("plain tool");
        assert_eq!(plain["function"]["strict"], false);
        let strict = mistral_function_tool(&tool, true).expect("strict tool");
        assert_eq!(strict["function"]["strict"], true);
    }

    #[test]
    fn required_strict_tools_are_rejected_without_support() {
        let tool = strict_tool(StrictSampling::Require);
        let error = mistral_function_tool(&tool, false).expect_err("strict tool must be rejected");
        assert!(
            error
                .to_string()
                .contains("requires JSON-schema constrained sampling")
        );
    }
}
