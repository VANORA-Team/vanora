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
    CacheRetention, ClientAttribution, ClientIdentity, MistralPromptMode, MistralReasoningEffort,
    ProviderCallContext, ProviderHeaders, ProviderHttpMethod, ProviderHttpRequest,
    ProviderHttpResponse, ProviderRequestOptions, ProviderResponse, ProviderResponseBody,
    ProviderUsage, StandardUserAgent, ThinkingLevel, UserAgentMode,
    model::{
        Completion, Message, PiAssistantContent, PiTextContent, PiThinkingContent, PiToolCall,
        ToolCall, ToolSpec, parse_tool_call_arguments,
    },
    model_catalog::{ModelRecord, find_model},
};

use super::ToolChoice;
use super::request::apply_on_payload_hook;

const MISTRAL_TOOL_CALL_ID_LENGTH: usize = 9;
const MAX_MISTRAL_ERROR_BODY_CHARS: usize = 4000;
const MISTRAL_CONTEXT_SAFETY_TOKENS: u64 = 4096;
const MISTRAL_CONTEXT_SAFETY_PERCENT: u64 = 15;
const MISTRAL_CONTEXT_SAFETY_DENOMINATOR: u64 = 100;
const MISTRAL_MIN_OUTPUT_WITH_RATIO_MARGIN: u64 = 32768;
const MISTRAL_ESTIMATED_IMAGE_CHARS: u64 = 4800;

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
        // Pi's simple-stream adapter defaults maxTokens to the model's catalog
        // limit, then leaves context room for the request and a safety margin.
        let request_max_tokens = options
            .max_tokens
            .map(u64::from)
            .or_else(|| model_record.as_ref().map(|model| model.max_output_tokens));
        let context_tokens = request_max_tokens
            .map(|_| estimate_mistral_context_tokens(messages, system, tools, &self.model));
        let messages = transform_mistral_transcript(messages, &self.model);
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
                            // Pi replaces unsupported image blocks before converting the
                            // remaining multimodal content into Mistral text chunks.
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
            MistralResponse::Injected(response)
        } else {
            let send = self
                .client
                .post(endpoint)
                .headers(headers)
                .body(body)
                .send();
            let response = await_mistral_headers(send, options, timeout_ms).await??;
            MistralResponse::Reqwest(response)
        };
        let metadata = response.metadata();
        if let Some(hook) = options.on_response.as_ref() {
            hook(&metadata, &call_context).await?;
        }
        let mut response = response;
        if !(200..300).contains(&metadata.status) {
            let body = response.read_all_body().await?;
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
                    Value::String(fragment) => {
                        append_mistral_text(fragment, &mut text, &mut content_order, on_text)?
                    }
                    Value::Array(chunks) => {
                        for chunk in chunks {
                            if let Some(fragment) = chunk.as_str() {
                                append_mistral_text(
                                    fragment,
                                    &mut text,
                                    &mut content_order,
                                    on_text,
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
                                        append_mistral_thinking(&fragment, &mut content_order);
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
                    merge_tool_delta(&mut tool_calls, tool_delta)?;
                    if tool_calls.len() > call_count {
                        content_order.push(MistralContentBlock::ToolCall(call_count));
                    }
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
    Injected(ProviderHttpResponse),
}

impl MistralResponse {
    fn metadata(&self) -> ProviderResponse {
        match self {
            Self::Injected(response) => response.metadata.clone(),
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
            Self::Reqwest(response) => response
                .chunk()
                .await
                .map(|chunk| chunk.map(|chunk| chunk.to_vec())),
            Self::Injected(response) => response.body.next_chunk().await.transpose(),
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
            if signal.is_some_and(|signal| signal.is_cancelled()) {
                bail!("Mistral request was aborted");
            }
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
        .map(|line| line.trim_start_matches(is_ecmascript_whitespace))
        .collect::<Vec<_>>();
    let data = data.join("\n");
    (!data.trim_matches(is_ecmascript_whitespace).is_empty())
        .then(|| data.trim_matches(is_ecmascript_whitespace).to_owned())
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
    replay: Option<&crate::model::PiAssistantMessage>,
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
    replay: Option<&crate::model::PiAssistantMessage>,
) -> bool {
    matches!(stop_reason, Some("error" | "aborted"))
        || replay.is_some_and(|replay| {
            matches!(
                replay.stop_reason,
                crate::model::PiStopReason::Error | crate::model::PiStopReason::Aborted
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
            Message::User(_) | Message::UserWithImages { .. } => {}
        }
        transformed.push(message);
    }

    let mut result = Vec::with_capacity(transformed.len());
    let mut pending_tool_calls = Vec::<(String, String)>::new();
    let mut existing_tool_result_ids = HashSet::<String>::new();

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
                    continue;
                }
                let calls =
                    replay_mistral_assistant_content(text, tool_calls, replay.as_ref(), model)
                        .into_iter()
                        .filter_map(|block| match block {
                            PiAssistantContent::ToolCall(call) => Some((call.id, call.name)),
                            PiAssistantContent::Text(_) | PiAssistantContent::Thinking(_) => None,
                        })
                        .collect::<Vec<_>>();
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

fn estimate_mistral_context_tokens(
    messages: &[Message],
    system: &str,
    tools: &[ToolSpec],
    model: &str,
) -> u64 {
    let last_usage = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, message)| match message {
            Message::Assistant {
                usage: Some(usage),
                stop_reason,
                replay,
                ..
            } if !assistant_turn_is_incomplete(stop_reason.as_deref(), replay.as_ref()) => {
                let tokens = if usage.total_tokens > 0 {
                    usage.total_tokens
                } else {
                    usage
                        .input_tokens
                        .saturating_add(usage.output_tokens)
                        .saturating_add(usage.cache_read_tokens)
                        .saturating_add(usage.cache_write_tokens)
                };
                (tokens > 0).then_some((index, tokens))
            }
            _ => None,
        });

    if let Some((index, tokens)) = last_usage {
        return messages[index + 1..].iter().fold(tokens, |total, message| {
            total.saturating_add(estimate_mistral_message_tokens(message, model))
        });
    }

    messages.iter().fold(
        estimate_mistral_text_tokens(system).saturating_add(estimate_mistral_tools_tokens(tools)),
        |total, message| total.saturating_add(estimate_mistral_message_tokens(message, model)),
    )
}

fn estimate_mistral_tools_tokens(tools: &[ToolSpec]) -> u64 {
    if tools.is_empty() {
        return 0;
    }
    let declarations = tools
        .iter()
        .map(|tool| {
            let mut declaration = json!({
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.input_schema
            });
            if let Some(sampling) = tool.constrained_sampling.as_ref() {
                declaration["constrainedSampling"] = match sampling {
                    crate::tool_sampling::ConstrainedSampling::JsonSchema { strict } => json!({
                        "type": "json_schema",
                        "strict": match strict {
                            crate::tool_sampling::StrictSampling::Prefer => "prefer",
                            crate::tool_sampling::StrictSampling::Require => "require",
                        }
                    }),
                    crate::tool_sampling::ConstrainedSampling::Grammar {
                        openai_lark,
                        openai_regex,
                    } => {
                        let mut variants = serde_json::Map::new();
                        if let Some(definition) = openai_lark {
                            variants.insert("openai_lark".to_owned(), json!(definition));
                        }
                        if let Some(definition) = openai_regex {
                            variants.insert("openai_regex".to_owned(), json!(definition));
                        }
                        json!({"type": "grammar", "variants": variants})
                    }
                };
            }
            declaration
        })
        .collect::<Vec<_>>();
    estimate_mistral_text_tokens(&Value::Array(declarations).to_string())
}

fn estimate_mistral_message_tokens(message: &Message, model: &str) -> u64 {
    let chars = match message {
        Message::User(content) => ecmascript_string_length(content),
        Message::UserWithImages { text, images } => ecmascript_string_length(text)
            .saturating_add((images.len() as u64).saturating_mul(MISTRAL_ESTIMATED_IMAGE_CHARS)),
        Message::Assistant {
            text,
            tool_calls,
            replay,
            ..
        } => replay_mistral_assistant_content(text, tool_calls, replay.as_ref(), model)
            .iter()
            .fold(0_u64, |total, block| {
                total.saturating_add(match block {
                    PiAssistantContent::Text(text) => ecmascript_string_length(&text.text),
                    PiAssistantContent::Thinking(thinking) => {
                        ecmascript_string_length(&thinking.thinking)
                    }
                    PiAssistantContent::ToolCall(call) => total_mistral_tool_call_chars(call),
                })
            }),
        Message::ToolResult {
            content, replay, ..
        } => replay.as_ref().map_or_else(
            || ecmascript_string_length(content),
            |result| {
                result.content.iter().fold(0_u64, |total, part| {
                    total.saturating_add(match part {
                        crate::model::PiInputContent::Text(text) => {
                            ecmascript_string_length(&text.text)
                        }
                        crate::model::PiInputContent::Image(_) => MISTRAL_ESTIMATED_IMAGE_CHARS,
                    })
                })
            },
        ),
    };
    estimate_mistral_text_tokens_from_chars(chars)
}

fn total_mistral_tool_call_chars(call: &PiToolCall) -> u64 {
    ecmascript_string_length(&call.name).saturating_add(ecmascript_string_length(
        &mistral_tool_arguments(&Value::Object(call.arguments.clone())),
    ))
}

fn estimate_mistral_text_tokens(text: &str) -> u64 {
    estimate_mistral_text_tokens_from_chars(ecmascript_string_length(text))
}

fn estimate_mistral_text_tokens_from_chars(chars: u64) -> u64 {
    // Pi estimates ceil(chars / 3.5) tokens.
    chars.saturating_mul(2).saturating_add(6) / 7
}

fn ecmascript_string_length(text: &str) -> u64 {
    text.encode_utf16().count() as u64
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

enum MistralContentBlock {
    Text(String),
    Thinking(String),
    ToolCall(usize),
}

fn append_mistral_text<F>(
    fragment: &str,
    text: &mut String,
    content: &mut Vec<MistralContentBlock>,
    on_text: &mut F,
) -> Result<()>
where
    F: FnMut(&str) -> Result<()>,
{
    if fragment.is_empty() {
        return Ok(());
    }
    push_text(fragment, text, on_text)?;
    match content.last_mut() {
        Some(MistralContentBlock::Text(current)) => current.push_str(fragment),
        _ => content.push(MistralContentBlock::Text(fragment.to_owned())),
    }
    Ok(())
}

fn append_mistral_thinking(fragment: &str, content: &mut Vec<MistralContentBlock>) {
    if fragment.is_empty() {
        return;
    }
    match content.last_mut() {
        Some(MistralContentBlock::Thinking(current)) => current.push_str(fragment),
        _ => content.push(MistralContentBlock::Thinking(fragment.to_owned())),
    }
}

fn mistral_tool_result_content(
    fallback_text: &str,
    replay: Option<&crate::model::PiToolResultMessage>,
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
                crate::model::PiInputContent::Text(text) => {
                    text_parts.push(text.text.clone());
                    previous_was_omitted_image = text.text == omitted_image_placeholder;
                }
                crate::model::PiInputContent::Image(image) => {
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
        Some(value) if mistral_js_truthy(value) => {
            serde_json::to_string(&crate::classifier::js_order_classifier_value(value.clone()))?
        }
        // Pi uses `JSON.stringify(arguments || {})`, so falsy or absent chunks append `{}`.
        _ => "{}".to_owned(),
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
    crate::classifier::js_order_classifier_value(value.clone()).to_string()
}
