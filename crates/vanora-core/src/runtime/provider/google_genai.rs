//! Google Generative AI (`google-generative-ai`) streaming adapter.
//!
//! This adapter talks to the native Gemini `streamGenerateContent` endpoint
//! directly. It intentionally uses the REST/SSE wire protocol so the Rust
//! client does not need the JavaScript `@google/genai` SDK.

use std::{
    collections::{BTreeMap, HashMap},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use reqwest::{
    Client, Response, Url,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde_json::{Map, Value, json};

use crate::runtime::{
    AssistantStreamEvent, ClientIdentity, ProviderCallContext, ProviderHttpMethod,
    ProviderHttpRequest, ProviderHttpResponse, ProviderRequestOptions, ProviderResponse,
    ProviderUsage, StandardUserAgent, UserAgentMode,
    model::{
        Completion, Message, PiAssistantContent, PiAssistantMessage, PiInputContent, PiTextContent,
        PiThinkingContent, PiToolCall, PiToolResultMessage, ToolCall, ToolSpec,
        normalize_tool_call_arguments,
    },
    model_catalog::{ModelRecord, find_model},
};

use super::callbacks::{StreamEventCallback, TextCallback};
use super::request::apply_on_payload_hook;
use super::retry;
use super::sse::{self, SseFramer, SseFraming, join_data_lines};
use super::{GoogleThinkingLevel, ThinkingBudgets, ThinkingLevel, ToolChoice};

static TOOL_CALL_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Native Google Generative AI REST adapter.
pub(crate) struct GoogleGenAiProvider {
    pub client: Client,
    pub provider: String,
    pub model: String,
    /// API root, usually `https://generativelanguage.googleapis.com/v1beta`.
    pub base_url: String,
    pub api_key: String,
    pub model_headers: HeaderMap,
}

impl GoogleGenAiProvider {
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
            .map(|key| key.expose_secret())
            .unwrap_or(self.api_key.as_str());
        if api_key.is_empty() {
            bail!("No API key for provider: {}", self.provider);
        }

        if options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
        {
            bail!("Google Generative AI request was aborted");
        }
        let model_record = find_model(&self.provider, &self.model)
            .or_else(|| find_model("google", &self.model))
            .or_else(|| find_model("google-generative-ai", &self.model));
        let supports_images = model_record.as_ref().is_none_or(|model| {
            model
                .capabilities
                .input_modalities
                .iter()
                .any(|modality| modality == "image")
        });
        let contents = google_contents(
            messages,
            &self.provider,
            "google-generative-ai",
            &self.model,
            model_record
                .as_ref()
                .and_then(|model| model.compat.as_ref()),
            supports_images,
        )?;
        let mut config = Map::new();
        if !system.is_empty() {
            config.insert(
                "systemInstruction".to_owned(),
                json!({"parts": [{"text": system}]}),
            );
        }
        if let Some(temperature) = options.temperature {
            if !temperature.is_finite() {
                bail!("Google Generative AI temperature must be a finite number");
            }
            config.insert("temperature".to_owned(), json!(temperature));
        }
        if let Some(max_tokens) = options.max_tokens {
            config.insert("maxOutputTokens".to_owned(), json!(max_tokens));
        }
        if let Some(thinking_config) =
            google_thinking_config(&self.model, model_record.as_ref(), options)?
        {
            config.insert("thinkingConfig".to_owned(), thinking_config);
        }
        if !tools.is_empty() {
            let supports_strict_sampling = model_record
                .as_ref()
                .and_then(|record| record.compat.as_ref())
                .and_then(|compat| compat.get("supportsStrictMode"))
                .and_then(Value::as_bool)
                .unwrap_or_else(|| supports_google_strict_tool_sampling(&self.model));
            let mut uses_strict_sampling = false;
            let function_declarations = tools
                .iter()
                .map(|tool| {
                    let (schema, strict) = google_tool_schema(tool, supports_strict_sampling)?;
                    uses_strict_sampling |= strict;
                    Ok(json!({
                        "name": tool.name,
                        "description": google_tool_description(tool),
                        "parametersJsonSchema": schema,
                    }))
                })
                .collect::<Result<Vec<_>>>()?;
            let function_calling_mode =
                google_function_calling_mode(options.tool_choice.as_ref(), uses_strict_sampling)?;
            config.insert(
                "tools".to_owned(),
                json!([{"functionDeclarations": function_declarations}]),
            );
            if let Some(mode) = function_calling_mode {
                config.insert(
                    "toolConfig".to_owned(),
                    json!({"functionCallingConfig": {"mode": mode}}),
                );
            }
        }
        // Keep the SDK parameter shape for on_payload. In Pi, `model` is a
        // path parameter and `config` is flattened into the REST request body.
        config.insert("automaticContinuation".to_owned(), json!(false));
        let mut payload = json!({
            "model": self.model,
            "contents": contents,
            "config": Value::Object(config),
        });
        let call_context = ProviderCallContext {
            provider: self.provider.clone(),
            api: "google-generative-ai".to_owned(),
            model: self.model.clone(),
        };
        apply_on_payload_hook(options.on_payload.as_ref(), &mut payload, &call_context).await?;
        let (request_model, body) = google_params_to_rest_body(&payload, "Google Generative AI")?;
        let endpoint = stream_endpoint(&self.base_url, &request_model)?;
        let bearer_headers = HeaderMap::new();
        let response = send_google_request(SendGoogleRequestParams {
            client: &self.client,
            endpoint,
            auth: if self.provider == super::vanora_api::ID {
                GoogleRequestAuth::BearerWithHeaders {
                    token: api_key,
                    headers: &bearer_headers,
                }
            } else {
                GoogleRequestAuth::ApiKey(api_key)
            },
            body: &body,
            options,
            base_url: &self.base_url,
            model_headers: &self.model_headers,
            provider: &self.provider,
            provider_label: "Google Generative AI",
        })
        .await?;
        if let Some(hook) = options.on_response.as_ref() {
            let metadata = response_metadata(&response);
            hook(&metadata, &call_context).await?;
        }
        let response =
            check_google_response(response, options.signal.as_ref(), "Google Generative AI")
                .await?;
        // The response headers are in hand, so the assistant stream has started
        // even if the first SSE payload never arrives or fails to parse.
        on_stream_event(AssistantStreamEvent::Start)?;

        let mut text = String::new();
        let mut calls = Vec::new();
        let mut content = Vec::new();
        let mut seen_ids = HashMap::<String, ()>::new();
        let mut finish_reason: Option<String> = None;
        let mut usage = None;
        let mut response_id = None;
        let mut response_model = None;
        let mut stream = GoogleSseReader::new(response);
        let mut text_callback_error = None;
        let stream_result: Result<()> = async {
            while let Some(event) = stream.next_event(options.signal.as_ref()).await? {
                if event == "[DONE]" {
                    continue;
                }
                let payload: Value = serde_json::from_str(&event)
                    .context("parse Google Generative AI stream event")?;
                check_google_stream_error(&payload)?;
                if let Some(hook) = options.on_provider_stream_event.as_ref() {
                    hook(&payload, &call_context).await?;
                }
                if let Some(raw_usage) = payload.get("usageMetadata").and_then(google_genai_usage) {
                    usage = Some(raw_usage);
                }
                if response_id.is_none() {
                    response_id = payload
                        .get("responseId")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned);
                }
                if response_model.is_none() {
                    response_model = payload
                        .get("modelVersion")
                        .and_then(Value::as_str)
                        .filter(|model| !model.is_empty())
                        .map(str::to_owned);
                }

                let Some(candidate) = payload
                    .get("candidates")
                    .and_then(Value::as_array)
                    .and_then(|candidates| candidates.first())
                else {
                    check_google_prompt_block(&payload)?;
                    continue;
                };

                if let Some(parts) = candidate
                    .get("content")
                    .and_then(|content| content.get("parts"))
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        let is_thought = part.get("thought").and_then(Value::as_bool) == Some(true);
                        let thought_signature = part
                            .get("thoughtSignature")
                            .and_then(Value::as_str)
                            .filter(|signature| !signature.is_empty())
                            .map(str::to_owned);
                        if let Some(fragment) = part.get("text").and_then(Value::as_str) {
                            let open_index = google_open_stream_block(&content, is_thought);
                            let content_index = open_index.unwrap_or(content.len());
                            if open_index.is_none() {
                                on_stream_event(if is_thought {
                                    AssistantStreamEvent::ThinkingStart { content_index }
                                } else {
                                    AssistantStreamEvent::TextStart { content_index }
                                })?;
                            }
                            append_google_text_content(
                                &mut content,
                                is_thought,
                                fragment,
                                thought_signature.clone(),
                            );
                            if !is_thought && !fragment.is_empty() {
                                text.push_str(fragment);
                                if let Err(error) = on_text(fragment) {
                                    text_callback_error = Some(error);
                                    bail!("Google Generative AI text callback failed");
                                }
                            }
                            on_stream_event(if is_thought {
                                AssistantStreamEvent::ThinkingDelta {
                                    content_index,
                                    delta: fragment.to_owned(),
                                }
                            } else {
                                AssistantStreamEvent::TextDelta {
                                    content_index,
                                    delta: fragment.to_owned(),
                                }
                            })?;
                        }

                        if let Some(function_call) = part
                            .get("functionCall")
                            .filter(|function_call| !function_call.is_null())
                        {
                            // Pi closes the open text or thinking block before it
                            // appends the function call block.
                            emit_google_stream_block_end(&content, on_stream_event)?;
                            let name = function_call
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let provided_id = function_call.get("id").and_then(Value::as_str);
                            let id = match provided_id {
                                Some(id) if !id.is_empty() && !seen_ids.contains_key(id) => {
                                    id.to_owned()
                                }
                                _ => fresh_tool_call_id(name),
                            };
                            seen_ids.insert(id.clone(), ());
                            let (input, arguments_error) = match function_call.get("args") {
                                None | Some(Value::Null) => {
                                    crate::runtime::model::missing_tool_arguments(name)
                                }
                                Some(value) => normalize_tool_call_arguments(value.clone()),
                            };
                            let arguments = input.as_object().cloned().unwrap_or_default();
                            let content_index = content.len();
                            content.push(PiAssistantContent::ToolCall(PiToolCall {
                                id: id.clone(),
                                name: name.to_owned(),
                                arguments,
                                thought_signature,
                                namespace: None,
                                arguments_error: arguments_error.clone(),
                            }));
                            on_stream_event(AssistantStreamEvent::ToolCallStart {
                                content_index,
                                id: id.clone(),
                                name: name.to_owned(),
                                arguments: String::new(),
                            })?;
                            // Google sends the whole argument object in one part, so
                            // the single delta carries the serialized object.
                            on_stream_event(AssistantStreamEvent::ToolCallDelta {
                                content_index,
                                delta: input.to_string(),
                            })?;
                            on_stream_event(AssistantStreamEvent::ToolCallEnd {
                                content_index,
                                id: id.clone(),
                                name: name.to_owned(),
                                arguments: input.clone(),
                                arguments_error: arguments_error.clone(),
                            })?;
                            calls.push(ToolCall {
                                id,
                                name: name.to_owned(),
                                input,
                                arguments_error,
                            });
                        }
                    }
                }

                if let Some(reason) = candidate
                    .get("finishReason")
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.is_empty())
                {
                    finish_reason = Some(reason.to_owned());
                }
            }
            Ok(())
        }
        .await;

        if let Some(error) = text_callback_error {
            return Err(error);
        }
        if let Err(error) = stream_result {
            let aborted = options
                .signal
                .as_ref()
                .is_some_and(|signal| signal.is_cancelled());
            return Ok(google_genai_stream_error_completion(
                GoogleGenaiStreamErrorCompletionParams {
                    text,
                    tool_calls: calls,
                    usage,
                    response_id,
                    content,
                    response_model,
                    raw_stop_reason: finish_reason,
                    error,
                    aborted,
                },
            ));
        }

        // Pi reports the final text or thinking block once the stream ends.
        emit_google_stream_block_end(&content, on_stream_event)?;

        // The stream reader stops polling once it observes EOF, so a signal
        // cancelled after the final read would otherwise be missed here. Pi
        // checks the signal after consuming the SDK stream before accepting its
        // final stop reason.
        if options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
        {
            return Ok(google_genai_stream_error_completion(
                GoogleGenaiStreamErrorCompletionParams {
                    text,
                    tool_calls: calls,
                    usage,
                    response_id,
                    content,
                    response_model,
                    raw_stop_reason: finish_reason,
                    error: anyhow::anyhow!("Request was aborted"),
                    aborted: true,
                },
            ));
        }

        let Some(reason) = finish_reason.as_deref() else {
            return Ok(google_genai_stream_error_completion(
                GoogleGenaiStreamErrorCompletionParams {
                    text,
                    tool_calls: calls,
                    usage,
                    response_id,
                    content,
                    response_model,
                    raw_stop_reason: finish_reason,
                    error: anyhow::anyhow!(
                        "Google Generative AI stream ended without a finish reason"
                    ),
                    aborted: false,
                },
            ));
        };
        let (stop_reason, error_message) = match google_finish_reason(reason, !calls.is_empty()) {
            Ok(outcome) => outcome,
            Err(error) => {
                return Ok(google_genai_stream_error_completion(
                    GoogleGenaiStreamErrorCompletionParams {
                        text,
                        tool_calls: calls,
                        usage,
                        response_id,
                        content,
                        response_model,
                        raw_stop_reason: finish_reason,
                        error,
                        aborted: false,
                    },
                ));
            }
        };

        Ok(Completion {
            text,
            tool_calls: calls,
            usage,
            cost_multiplier: None,
            stop_reason: Some(stop_reason.to_owned()),
            response_id,
            content,
            response_model,
            raw_stop_reason: Some(reason.to_owned()),
            error_message,
            // Google reports candidate finishReason, not an explicit endTurn flag.
            end_turn: None,
            ..Completion::default()
        })
    }
}

/// Partial stream state reported when a Google GenAI or Vertex AI stream fails.
pub(super) struct GoogleGenaiStreamErrorCompletionParams {
    pub(super) text: String,
    pub(super) tool_calls: Vec<ToolCall>,
    pub(super) usage: Option<ProviderUsage>,
    pub(super) response_id: Option<String>,
    pub(super) content: Vec<PiAssistantContent>,
    pub(super) response_model: Option<String>,
    pub(super) raw_stop_reason: Option<String>,
    pub(super) error: anyhow::Error,
    pub(super) aborted: bool,
}

pub(super) fn google_genai_stream_error_completion(
    params: GoogleGenaiStreamErrorCompletionParams,
) -> Completion {
    let GoogleGenaiStreamErrorCompletionParams {
        text,
        tool_calls,
        usage,
        response_id,
        content,
        response_model,
        raw_stop_reason,
        error,
        aborted,
    } = params;
    Completion {
        text,
        tool_calls,
        usage,
        cost_multiplier: None,
        stop_reason: Some(if aborted { "aborted" } else { "error" }.to_owned()),
        response_id,
        content,
        response_model,
        raw_stop_reason,
        error_message: Some(error.to_string()),
        stream_error: Some(error),
        end_turn: None,
        ..Completion::default()
    }
}

/// Index of the text or thinking block that a streamed fragment extends, or
/// `None` when the fragment opens a new block at `content.len()`.
pub(super) fn google_open_stream_block(
    content: &[PiAssistantContent],
    is_thought: bool,
) -> Option<usize> {
    match (content.last(), is_thought) {
        (Some(PiAssistantContent::Thinking(_)), true)
        | (Some(PiAssistantContent::Text(_)), false) => Some(content.len() - 1),
        _ => None,
    }
}

/// Close the text or thinking block a stream ended on, so its end event carries
/// the final content. Tool blocks are complete when they are pushed.
pub(super) fn emit_google_stream_block_end(
    content: &[PiAssistantContent],
    on_stream_event: &mut StreamEventCallback<'_>,
) -> Result<()> {
    let Some(content_index) = content.len().checked_sub(1) else {
        return Ok(());
    };
    match &content[content_index] {
        PiAssistantContent::Text(block) => on_stream_event(AssistantStreamEvent::TextEnd {
            content_index,
            content: block.text.clone(),
        }),
        PiAssistantContent::Thinking(block) => on_stream_event(AssistantStreamEvent::ThinkingEnd {
            content_index,
            content: block.thinking.clone(),
        }),
        _ => Ok(()),
    }
}

pub(super) fn append_google_text_content(
    content: &mut Vec<PiAssistantContent>,
    is_thought: bool,
    fragment: &str,
    thought_signature: Option<String>,
) {
    match (content.last_mut(), is_thought) {
        (Some(PiAssistantContent::Thinking(block)), true) => {
            block.thinking.push_str(fragment);
            if thought_signature.is_some() {
                block.thinking_signature = thought_signature;
            }
        }
        (Some(PiAssistantContent::Text(block)), false) => {
            block.text.push_str(fragment);
            if thought_signature.is_some() {
                block.text_signature = thought_signature;
            }
        }
        (_, true) => content.push(PiAssistantContent::Thinking(PiThinkingContent {
            thinking: fragment.to_owned(),
            thinking_signature: thought_signature,
            redacted: None,
        })),
        (_, false) => content.push(PiAssistantContent::Text(PiTextContent {
            text: fragment.to_owned(),
            text_signature: thought_signature,
        })),
    }
}

/// Convert structured Pi tool output into Google's function response text and image parts.
/// Unsupported model images become the same visible placeholder Pi inserts before conversion.
pub(super) fn google_tool_result_content(
    replay: Option<&PiToolResultMessage>,
    fallback_text: &str,
    supports_images: bool,
) -> (String, Vec<Value>) {
    let Some(replay) = replay else {
        return (fallback_text.to_owned(), Vec::new());
    };

    const OMITTED_IMAGE: &str = "(tool image omitted: model does not support images)";
    let mut text_parts = Vec::new();
    let mut image_parts = Vec::new();
    let mut last_was_omitted_image = false;
    for block in &replay.content {
        match block {
            PiInputContent::Text(block) => {
                text_parts.push(block.text.as_str());
                last_was_omitted_image = false;
            }
            PiInputContent::Image(image) if supports_images => {
                image_parts.push(json!({
                    "inlineData": {
                        "mimeType": image.mime_type,
                        "data": image.data,
                    }
                }));
                last_was_omitted_image = false;
            }
            PiInputContent::Image(_) if !last_was_omitted_image => {
                text_parts.push(OMITTED_IMAGE);
                last_was_omitted_image = true;
            }
            PiInputContent::Image(_) => {}
        }
    }
    (text_parts.join("\n"), image_parts)
}

/// A boolean provider-behavior override from a model's catalog metadata.
fn compat_flag(compat: Option<&Value>, key: &str) -> Option<bool> {
    compat
        .and_then(|compat| compat.get(key))
        .and_then(Value::as_bool)
}

/// Match Pi's Google SDK behavior for multimodal function response parts.
pub(super) fn supports_multimodal_function_response(model_id: &str) -> bool {
    let model_id = model_id.to_ascii_lowercase();
    let Some(version) = model_id
        .strip_prefix("gemini-live-")
        .or_else(|| model_id.strip_prefix("gemini-"))
    else {
        return true;
    };
    let major = version
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    major.parse::<u32>().map_or(true, |major| major >= 3)
}

/// Both GenerateContent endpoints report candidate finish reasons. Recognized
/// failures retain the diagnostic used by the agent's retry classifier.
pub(super) fn google_finish_reason(
    reason: &str,
    has_calls: bool,
) -> Result<(&'static str, Option<String>)> {
    match reason {
        "STOP" if has_calls => Ok(("toolUse", None)),
        "STOP" => Ok(("stop", None)),
        // The agent does not transparently resume a continuation token.
        "MAX_TOKENS" | "CONTINUATION" => Ok(("length", None)),
        "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "SAFETY"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT"
        | "IMAGE_RECITATION"
        | "IMAGE_OTHER"
        | "RECITATION"
        | "FINISH_REASON_UNSPECIFIED"
        | "OTHER"
        | "LANGUAGE"
        | "MALFORMED_FUNCTION_CALL"
        | "UNEXPECTED_TOOL_CALL"
        | "TOO_MANY_TOOL_CALLS"
        | "NO_IMAGE"
        | "MISSING_THOUGHT_SIGNATURE"
        | "MALFORMED_RESPONSE"
        | "ESCALATION"
        | "PUP_LIMITED_DISABLED"
        | "MODEL_ARMOR" => Ok(("error", Some(format!("Provider stopped with: {reason}")))),
        other => bail!("Unhandled stop reason: {other}"),
    }
}

pub(super) fn check_google_stream_error(payload: &Value) -> Result<()> {
    if let Some(error) = payload.get("error").filter(|error| error.is_object()) {
        let code = error.get("code").and_then(Value::as_f64);
        if code.is_some_and(|code| (400.0..600.0).contains(&code)) {
            let status = error
                .get("status")
                .map_or_else(|| "undefined".to_owned(), google_js_string);
            // @google/genai 2.32.0 throws this before yielding a stream chunk,
            // so Pi's onProviderStreamEvent does not observe API errors.
            bail!("got status: {status}. {payload}");
        }
    }
    Ok(())
}

/// Fail a response whose prompt Google blocked. It has no candidate, only the reason. The error
/// names that reason and nothing the agent takes for a failure worth retrying, because the same
/// prompt is blocked again.
pub(super) fn check_google_prompt_block(payload: &Value) -> Result<()> {
    let reason = payload
        .pointer("/promptFeedback/blockReason")
        .and_then(Value::as_str);
    if let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
        bail!("Google blocked the prompt: {reason}");
    }
    Ok(())
}

fn google_js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Array(values) => values
            .iter()
            .map(|value| match value {
                Value::Null => String::new(),
                value => google_js_string(value),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

#[derive(Clone, Copy)]
pub(super) enum GoogleRequestAuth<'a> {
    ApiKey(&'a str),
    BearerWithHeaders {
        token: &'a str,
        headers: &'a HeaderMap,
    },
}

/// Convert Pi's `@google/genai` parameter object into the REST request body.
/// The SDK hook receives `{ model, contents, config }`; native REST places
/// generation settings under `generationConfig` and moves the other request
/// fields to the body root.
pub(super) fn google_params_to_rest_body(
    payload: &Value,
    provider_label: &str,
) -> Result<(String, Value)> {
    let request_model = payload
        .get("model")
        .and_then(Value::as_str)
        .with_context(|| format!("{provider_label} on_payload must preserve a string model"))?
        .to_owned();
    let contents = payload
        .get("contents")
        .cloned()
        .with_context(|| format!("{provider_label} on_payload must preserve contents"))?;
    let mut body = Map::from_iter([("contents".to_owned(), contents)]);
    let mut generation_config = Map::new();

    if let Some(config) = payload.get("config") {
        let config = config
            .as_object()
            .with_context(|| format!("{provider_label} on_payload config must be an object"))?;
        for (key, value) in config {
            match key.as_str() {
                // SDK-only controls have no representation in the one-request
                // REST API. Pi disables automatic continuation by default.
                "automaticContinuation" | "abortSignal" | "httpOptions" => {}
                // Request fields outside GenerateContentConfig.generationConfig.
                "systemInstruction" | "tools" | "toolConfig" | "safetySettings"
                | "cachedContent" | "labels" | "modelArmorConfig" => {
                    body.insert(key.clone(), value.clone());
                }
                // Accept the old native body shape as an alias while keeping
                // Pi's SDK parameter shape visible to the hook.
                "generationConfig" => {
                    let nested = value.as_object().with_context(|| {
                        format!("{provider_label} on_payload generationConfig must be an object")
                    })?;
                    generation_config.extend(nested.clone());
                }
                _ => {
                    generation_config.insert(key.clone(), value.clone());
                }
            }
        }
    }
    if !generation_config.is_empty() {
        body.insert(
            "generationConfig".to_owned(),
            Value::Object(generation_config),
        );
    }

    Ok((request_model, Value::Object(body)))
}

pub(super) struct SendGoogleRequestParams<'a> {
    pub(super) client: &'a Client,
    pub(super) endpoint: Url,
    pub(super) auth: GoogleRequestAuth<'a>,
    pub(super) body: &'a Value,
    pub(super) options: &'a ProviderRequestOptions,
    pub(super) base_url: &'a str,
    pub(super) model_headers: &'a HeaderMap,
    pub(super) provider: &'a str,
    pub(super) provider_label: &'a str,
}

pub(super) async fn send_google_request(
    params: SendGoogleRequestParams<'_>,
) -> Result<GoogleResponse> {
    let SendGoogleRequestParams {
        client,
        endpoint,
        auth,
        body,
        options,
        base_url,
        model_headers,
        provider,
        provider_label,
    } = params;
    let max_retries = options.max_retries.unwrap_or_default();
    let mut retries = 0_u32;
    let body = serde_json::to_vec(body).context("encode Google request payload")?;
    loop {
        if options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
        {
            bail!("{provider_label} request was aborted");
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        match auth {
            GoogleRequestAuth::ApiKey(api_key) => {
                headers.insert(
                    HeaderName::from_static("x-goog-api-key"),
                    HeaderValue::from_str(api_key).context("invalid Google API key header")?,
                );
            }
            GoogleRequestAuth::BearerWithHeaders { token, .. } => {
                let authorization = format!("Bearer {token}");
                headers.insert(
                    reqwest::header::AUTHORIZATION,
                    HeaderValue::from_str(&authorization)
                        .context("invalid Google ADC authorization header")?,
                );
            }
        }
        for (name, value) in google_identity_headers(base_url, options.identity.as_ref()) {
            let name = HeaderName::from_bytes(name.as_bytes())
                .context("invalid Google identity header name")?;
            let value =
                HeaderValue::from_str(&value).context("invalid Google identity header value")?;
            headers.insert(name, value);
        }
        for (name, value) in model_headers {
            headers.insert(name.clone(), value.clone());
        }
        // Pi's OpenCode provider wrapper adds this routing header to every
        // API adapter before dispatch, including Google Generative AI.
        // Caller header keys suppress the wrapper default case-insensitively;
        // caller values are still applied below and take precedence.
        let has_opencode_session_override = options.headers.as_ref().is_some_and(|overrides| {
            overrides
                .keys()
                .any(|name| name.eq_ignore_ascii_case("x-opencode-session"))
        });
        if matches!(provider, "opencode" | "opencode-go")
            && !has_opencode_session_override
            && let Some(session_id) = options
                .session_id
                .as_deref()
                .filter(|session_id| !session_id.is_empty())
        {
            headers.insert(
                HeaderName::from_static("x-opencode-session"),
                HeaderValue::from_str(session_id)
                    .context("invalid OpenCode session header value")?,
            );
        }
        if let Some(request_headers) = &options.headers {
            for (name, value) in request_headers {
                let name = HeaderName::from_bytes(name.as_bytes())
                    .with_context(|| format!("invalid Google request header name {name:?}"))?;
                if let Some(value) = value {
                    let value = HeaderValue::from_str(value).with_context(|| {
                        format!("invalid Google request header value for {name}")
                    })?;
                    headers.insert(name, value);
                } else {
                    headers.remove(name);
                }
            }
        }
        if let GoogleRequestAuth::BearerWithHeaders {
            headers: auth_headers,
            ..
        } = auth
        {
            // ADC auth headers are defaults applied after caller overrides, as
            // GoogleAuth does in Pi. A caller value wins; a null override first
            // removes the model value and lets this credential default return.
            for (name, value) in auth_headers {
                if !headers.contains_key(name) {
                    headers.insert(name.clone(), value.clone());
                }
            }
        }
        let wire_headers = headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_owned(), value.to_owned()))
            })
            .collect::<BTreeMap<_, _>>();
        let sent = if let Some(transport) = options.http_transport.as_ref() {
            let request = ProviderHttpRequest {
                method: ProviderHttpMethod::Post,
                url: endpoint.to_string(),
                headers: wire_headers,
                body: Some(body.clone()),
                timeout_ms: options.timeout_ms,
            };
            let send = transport.send(request);
            let response = await_google_send(send, options, provider_label).await;
            response.map(|response| GoogleResponse::Injected {
                response,
                provider_label: provider_label.to_owned(),
            })
        } else {
            let request = client
                .post(endpoint.clone())
                .headers(headers)
                .body(body.clone());
            let send = async move { request.send().await.map_err(anyhow::Error::from) };
            await_google_send(send, options, provider_label)
                .await
                .map(GoogleResponse::Reqwest)
        };
        match sent {
            Ok(response)
                if retries < max_retries
                    && if provider_label == "Google Generative AI" {
                        is_retryable_by_status(&response)
                    } else {
                        is_retryable_response(&response)
                    } =>
            {
                // Pi's GenAI SDK errors omit response headers. Its retry wrapper
                // adds `headers: undefined`, so x-should-retry and Retry-After
                // are unavailable to the shared retry policy.
                let delay = if provider_label == "Google Generative AI" {
                    retry::backoff_delay(retries)
                } else {
                    retry_delay(&response, retries, options.max_retry_delay_ms)?
                };
                retries += 1;
                drop(response);
                sleep_before_retry(delay, options.signal.as_ref(), provider_label).await?;
            }
            Ok(response) => return Ok(response),
            Err(error) => return Err(error).context(format!("send {provider_label} request")),
        }
    }
}

/// Wait for the response headers. The configured timeout ends with them, because the answer that
/// follows can stream for longer; the HTTP idle timeout covers a stream that stalls.
async fn await_google_send<F, T>(
    send: F,
    options: &ProviderRequestOptions,
    provider_label: &str,
) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    let send = async {
        if let Some(timeout_ms) = options.timeout_ms {
            tokio::time::timeout(Duration::from_millis(timeout_ms), send)
                .await
                .map_err(|_| {
                    anyhow::anyhow!(
                        "{provider_label} response headers timed out after {timeout_ms}ms"
                    )
                })?
        } else {
            send.await
        }
    };
    if let Some(signal) = options.signal.as_ref() {
        tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("{provider_label} request was aborted"),
            result = send => result,
        }
    } else {
        send.await
    }
}

pub(super) enum GoogleResponse {
    Reqwest(Response),
    Injected {
        response: ProviderHttpResponse,
        provider_label: String,
    },
}

impl GoogleResponse {
    pub(super) fn metadata(&self) -> ProviderResponse {
        match self {
            Self::Reqwest(response) => response_metadata_from_reqwest(response),
            Self::Injected { response, .. } => response.metadata.clone(),
        }
    }

    pub(super) fn status(&self) -> u16 {
        self.metadata().status
    }

    fn header(&self, name: &str) -> Option<String> {
        self.metadata()
            .headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    }

    pub(super) async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Reqwest(response) => response
                .chunk()
                .await
                .context("read Google streaming response")
                .map(|chunk| chunk.map(|chunk| chunk.to_vec())),
            Self::Injected {
                response,
                provider_label,
            } => response.body.next_streamed_chunk(provider_label).await,
        }
    }

    pub(super) async fn read_all_body(
        &mut self,
        signal: Option<&crate::runtime::CancellationToken>,
        provider_label: &str,
    ) -> Result<String> {
        let mut body = Vec::new();
        loop {
            let next = self.next_chunk();
            let chunk = if let Some(signal) = signal {
                tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("{provider_label} request was aborted"),
                    chunk = next => chunk?,
                }
            } else {
                next.await?
            };
            let Some(chunk) = chunk else {
                break;
            };
            body.extend_from_slice(&chunk);
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
}

fn is_retryable_response(response: &GoogleResponse) -> bool {
    match response.header("x-should-retry").as_deref() {
        Some("true") => true,
        Some("false") => false,
        _ => is_retryable_by_status(response),
    }
}

fn is_retryable_by_status(response: &GoogleResponse) -> bool {
    let status = response.status();
    matches!(status, 408 | 409 | 429) || status >= 500
}

fn retry_delay(
    response: &GoogleResponse,
    retry_index: u32,
    max_retry_delay_ms: Option<u64>,
) -> Result<Duration> {
    let server_delay_ms = response
        .header("retry-after-ms")
        .as_deref()
        .and_then(parse_float_prefix)
        .filter(|value| value.is_finite())
        .or_else(|| {
            let value = response.header("retry-after")?;
            parse_float_prefix(&value)
                .filter(|seconds| seconds.is_finite())
                .map(|seconds| seconds * 1_000.0)
                .or_else(|| http_date_retry_delay_ms(&value))
        });
    if let Some(delay_ms) = server_delay_ms {
        let limit = max_retry_delay_ms.unwrap_or(60_000);
        if limit > 0 && delay_ms > limit as f64 {
            bail!("Google provider requested a retry delay of {delay_ms}ms (maximum: {limit}ms)");
        }
        return Duration::try_from_secs_f64(delay_ms.max(0.0) / 1_000.0)
            .context("Google provider requested an unrepresentable retry delay");
    }
    Ok(retry::backoff_delay(retry_index))
}

fn parse_float_prefix(value: &str) -> Option<f64> {
    let value = value.trim_start();
    if value.starts_with("Infinity") || value.starts_with("+Infinity") {
        return Some(f64::INFINITY);
    }
    if value.starts_with("-Infinity") {
        return Some(f64::NEG_INFINITY);
    }

    let bytes = value.as_bytes();
    let mut index = usize::from(
        bytes
            .first()
            .is_some_and(|byte| *byte == b'+' || *byte == b'-'),
    );
    let mut has_digit = false;
    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        has_digit = true;
        index += 1;
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            has_digit = true;
            index += 1;
        }
    }
    if !has_digit {
        return None;
    }

    if bytes
        .get(index)
        .is_some_and(|byte| *byte == b'e' || *byte == b'E')
    {
        let mut exponent_end = index + 1;
        if bytes
            .get(exponent_end)
            .is_some_and(|byte| *byte == b'+' || *byte == b'-')
        {
            exponent_end += 1;
        }
        let first_exponent_digit = exponent_end;
        while bytes.get(exponent_end).is_some_and(u8::is_ascii_digit) {
            exponent_end += 1;
        }
        if exponent_end > first_exponent_digit {
            index = exponent_end;
        }
    }
    value[..index].parse().ok()
}

fn http_date_retry_delay_ms(value: &str) -> Option<f64> {
    // Match the three HTTP-date forms accepted by Pi's Date.parse fallback:
    // IMF-fixdate, obsolete RFC 850, and ANSI C asctime.
    let value = value.trim();
    let (day, month, time, year) = if let Some((_, fields)) = value.split_once(", ") {
        let fields = fields.split_whitespace().collect::<Vec<_>>();
        if fields.first().is_some_and(|date| date.contains('-')) {
            if fields.len() != 3 || !fields[2].eq_ignore_ascii_case("GMT") {
                return None;
            }
            let mut date = fields[0].split('-');
            let day = date.next()?.parse::<u32>().ok()?;
            let month = parse_english_month(date.next()?)?;
            let short_year = date.next()?.parse::<i64>().ok()?;
            if date.next().is_some() || !(0..=99).contains(&short_year) {
                return None;
            }
            let year = if short_year < 50 {
                2_000 + short_year
            } else {
                1_900 + short_year
            };
            (day, month, fields[1], year)
        } else {
            if fields.len() != 5 || !fields[4].eq_ignore_ascii_case("GMT") {
                return None;
            }
            (
                fields[0].parse::<u32>().ok()?,
                parse_english_month(fields[1])?,
                fields[3],
                fields[2].parse::<i64>().ok()?,
            )
        }
    } else {
        let fields = value.split_whitespace().collect::<Vec<_>>();
        if fields.len() != 5 {
            return None;
        }
        (
            fields[2].parse::<u32>().ok()?,
            parse_english_month(fields[1])?,
            fields[3],
            fields[4].parse::<i64>().ok()?,
        )
    };
    let (hour, minute, second) = parse_http_time(time)?;
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let target_seconds = (days_from_civil(year, month, day) as f64 * 86_400.0)
        + f64::from(hour * 3_600 + minute * 60 + second);
    let now_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some(((target_seconds - now_seconds) * 1_000.0).max(0.0))
}

fn parse_english_month(month: &str) -> Option<u32> {
    match month {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

fn parse_http_time(time: &str) -> Option<(u32, u32, u32)> {
    let mut fields = time.split(':');
    let result = (
        fields.next()?.parse::<u32>().ok()?,
        fields.next()?.parse::<u32>().ok()?,
        fields.next()?.parse::<u32>().ok()?,
    );
    fields.next().is_none().then_some(result)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let year_of_era = year - era * 400;
    let month = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

pub(super) async fn sleep_before_retry(
    delay: Duration,
    signal: Option<&crate::runtime::CancellationToken>,
    provider_label: &str,
) -> Result<()> {
    retry::sleep_unless_aborted(
        delay,
        signal,
        &format!("{provider_label} request was aborted"),
    )
    .await
}

pub(super) fn google_identity_headers(
    base_url: &str,
    identity: Option<&ClientIdentity>,
) -> BTreeMap<String, String> {
    let user_agent = match identity.and_then(|identity| identity.user_agent.as_ref()) {
        Some(UserAgentMode::Custom { custom }) => custom.clone(),
        Some(UserAgentMode::Standard(StandardUserAgent::Short)) => "vanora".to_owned(),
        Some(UserAgentMode::Standard(StandardUserAgent::Detailed)) | None => {
            let version = identity
                .and_then(|identity| identity.version.as_deref())
                .unwrap_or(env!("CARGO_PKG_VERSION"));
            format!(
                "vanora/{version} ({}; rust; {})",
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        }
    };
    let mut headers = BTreeMap::from([("user-agent".to_owned(), user_agent)]);
    let Some(attribution) = identity.and_then(|identity| identity.attribution.as_ref()) else {
        return headers;
    };
    let host = Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    if host == "openrouter.ai" || host.ends_with(".openrouter.ai") {
        headers.insert("HTTP-Referer".to_owned(), attribution.url.clone());
        headers.insert("X-OpenRouter-Title".to_owned(), attribution.name.clone());
        if let Some(categories) = attribution
            .categories
            .as_ref()
            .filter(|values| !values.is_empty())
        {
            headers.insert("X-OpenRouter-Categories".to_owned(), categories.join(","));
        }
    } else if host == "integrate.api.nvidia.com" {
        let mut characters = attribution.name.chars();
        let origin = characters
            .next()
            .map(|first| first.to_uppercase().chain(characters).collect::<String>())
            .unwrap_or_default();
        headers.insert("X-BILLING-INVOKE-ORIGIN".to_owned(), origin);
    } else if host == "opencode.ai" || host.ends_with(".opencode.ai") {
        headers.insert("x-opencode-client".to_owned(), attribution.name.clone());
    }
    headers
}

fn response_metadata_from_reqwest(response: &Response) -> ProviderResponse {
    ProviderResponse {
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
    }
}

pub(super) fn response_metadata(response: &GoogleResponse) -> ProviderResponse {
    response.metadata()
}

pub(super) async fn check_google_response(
    mut response: GoogleResponse,
    signal: Option<&crate::runtime::CancellationToken>,
    provider_label: &str,
) -> Result<GoogleResponse> {
    let metadata = response.metadata();
    if (200..300).contains(&metadata.status) {
        return Ok(response);
    }
    let status = metadata.status;
    let body = response.read_all_body(signal, provider_label).await?;
    let message = if response
        .header("content-type")
        .is_some_and(|content_type| content_type.contains("application/json"))
    {
        serde_json::from_str::<Value>(&body)
            .context(format!("parse {provider_label} error response"))?
            .to_string()
    } else {
        // @google/genai wraps text errors in the same JSON shape before
        // raising ApiError; Pi then surfaces ApiError.message unchanged.
        let status_text = metadata.status_text.unwrap_or_else(|| {
            reqwest::StatusCode::from_u16(status)
                .ok()
                .and_then(|status| status.canonical_reason())
                .unwrap_or_default()
                .to_owned()
        });
        format!(
            "{{\"error\":{{\"message\":{},\"code\":{status},\"status\":{}}}}}",
            serde_json::to_string(&body)?,
            serde_json::to_string(&status_text)?
        )
    };
    bail!("{message}")
}

pub(super) struct GoogleSseReader {
    response: GoogleResponse,
    framer: SseFramer,
}

impl GoogleSseReader {
    pub(super) fn new(response: GoogleResponse) -> Self {
        Self {
            response,
            framer: SseFramer::new(SseFraming::AnyLineEnding),
        }
    }

    pub(super) async fn next_event(
        &mut self,
        signal: Option<&crate::runtime::CancellationToken>,
    ) -> Result<Option<String>> {
        if self.framer.is_finished() {
            return Ok(None);
        }
        loop {
            if let Some(frame) = self.framer.next_frame() {
                if let Some(data) = google_frame_data(&frame) {
                    return Ok(Some(data));
                }
                continue;
            }
            let chunk = if let Some(signal) = signal {
                tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("Google Generative AI request was aborted"),
                    chunk = self.response.next_chunk() => chunk?,
                }
            } else {
                self.response.next_chunk().await?
            };
            let Some(chunk) = chunk else {
                self.framer.finish();
                // @google/genai 2.32.0 rejects a non-whitespace tail instead
                // of silently accepting a stream that ended mid-event.
                let tail = String::from_utf8_lossy(self.framer.pending());
                if !tail
                    .trim_matches(|character: char| {
                        matches!(
                            character,
                            '\u{0009}'
                                | '\u{000a}'
                                | '\u{000b}'
                                | '\u{000c}'
                                | '\u{000d}'
                                | '\u{0020}'
                                | '\u{00a0}'
                                | '\u{1680}'
                                | '\u{2000}'
                                ..='\u{200a}'
                                    | '\u{2028}'
                                    | '\u{2029}'
                                    | '\u{202f}'
                                    | '\u{205f}'
                                    | '\u{3000}'
                                    | '\u{feff}'
                        )
                    })
                    .is_empty()
                {
                    bail!("Incomplete JSON segment at the end");
                }
                return Ok(None);
            };
            // The pinned @google/genai SDK checks both each raw Fetch chunk
            // and each parsed SSE data payload for API error objects.
            if let Ok(payload) = serde_json::from_slice::<Value>(&chunk) {
                check_google_stream_error(&payload)?;
            }
            // @google/genai splits events at any pair of CRLF, CR, or LF line
            // endings, which is the eager-CR framing.
            self.framer.push(&chunk)?;
        }
    }
}

fn google_frame_data(frame: &str) -> Option<String> {
    // @google/genai decodes each event with TextDecoder, which removes a UTF-8
    // BOM at the beginning of the event.
    let frame = frame.strip_prefix('\u{feff}').unwrap_or(frame);
    join_data_lines(frame.split(['\r', '\n']).filter_map(|line| {
        let (name, value) = sse::field(line)?;
        (name == "data").then_some(value)
    }))
}

/// Map Pi's provider-neutral tool selection to Gemini's function-calling mode.
fn google_function_calling_mode(
    choice: Option<&ToolChoice>,
    uses_strict_sampling: bool,
) -> Result<Option<&'static str>> {
    match choice {
        None if uses_strict_sampling => Ok(Some("VALIDATED")),
        None => Ok(None),
        Some(ToolChoice::Auto) if uses_strict_sampling => Ok(Some("VALIDATED")),
        Some(ToolChoice::Auto) => Ok(Some("AUTO")),
        Some(ToolChoice::None) => Ok(Some("NONE")),
        Some(ToolChoice::Any | ToolChoice::Required) => Ok(Some("ANY")),
        Some(ToolChoice::Function { .. }) => {
            bail!("Google Generative AI does not support named function tool choice")
        }
    }
}

pub(super) fn google_tool_description(tool: &ToolSpec) -> &str {
    if tool.name == "tool_call" {
        "Call a tool returned by an earlier tool_search. Supply its exact name and pass arguments as a JSON string containing one object. Use \"{}\" for no parameters. Call top-level tools directly."
    } else {
        &tool.description
    }
}

/// Return the provider schema for one tool and whether strict sampling was applied.
pub(super) fn google_tool_schema(
    tool: &ToolSpec,
    supports_strict_sampling: bool,
) -> Result<(Value, bool)> {
    use crate::runtime::tool_sampling::{
        ConstrainedSampling, StrictSampling, make_strict_json_schema,
    };

    if tool.name == "tool_call" {
        // A validated Gemini function call cannot express arbitrary target keys
        // as a closed object. Only the bridge accepts JSON-encoded arguments.
        let mut schema = tool.input_schema.clone();
        schema["properties"]["arguments"] = json!({
            "type":"string",
            "description":r#"Encode target fields as a JSON string. With no parameters, send {"arguments":"{}"}."#,
        });
        return Ok((schema, false));
    }
    let strict = match tool.constrained_sampling.as_ref() {
        Some(ConstrainedSampling::JsonSchema { strict }) => strict,
        _ => return Ok((rewrite_const_as_enum(&tool.input_schema), false)),
    };

    if !supports_strict_sampling {
        if matches!(strict, StrictSampling::Require) {
            bail!(
                "Tool {:?} requires JSON-schema constrained sampling, but strict tools are unsupported",
                tool.name
            );
        }
        return Ok((rewrite_const_as_enum(&tool.input_schema), false));
    }

    match make_strict_json_schema(&tool.input_schema) {
        Ok(schema) => Ok((rewrite_const_as_enum(&schema), true)),
        Err(_error) if matches!(strict, StrictSampling::Prefer) => {
            Ok((rewrite_const_as_enum(&tool.input_schema), false))
        }
        Err(error) => bail!(
            "Tool {:?} requires JSON-schema constrained sampling, but {error}",
            tool.name
        ),
    }
}

/// Pi enables Gemini strict sampling for Gemini 3 and later model IDs.
pub(super) fn supports_google_strict_tool_sampling(model_id: &str) -> bool {
    let model_id = model_id.to_ascii_lowercase();
    let Some(version) = model_id
        .strip_prefix("gemini-live-")
        .or_else(|| model_id.strip_prefix("gemini-"))
    else {
        return false;
    };
    let major = version
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    major.parse::<u32>().is_ok_and(|major| major >= 3)
}

/// Build Gemini's generation configuration from the request options supported by Pi.
pub(super) fn google_thinking_config(
    model_id: &str,
    model: Option<&ModelRecord>,
    options: &ProviderRequestOptions,
) -> Result<Option<Value>> {
    let supports_reasoning = model
        .map(|model| model.capabilities.reasoning)
        .unwrap_or_else(|| infer_google_reasoning_support(model_id));
    if !supports_reasoning {
        // Pi only adds thinkingConfig when the model advertises reasoning.
        return Ok(None);
    }

    // Catalog metadata decides for renamed and custom models; the id
    // heuristics only cover records that carry no metadata.
    let use_level = compat_flag(
        model.and_then(|model| model.compat.as_ref()),
        "googleThinkingLevel",
    )
    .unwrap_or_else(|| uses_google_thinking_level(model_id));
    let level_map = model.and_then(|model| model.thinking_level_map.as_ref());
    if let Some(thinking) = options.google_thinking.as_ref() {
        if !thinking.enabled {
            return disabled_google_thinking_config(level_map, use_level).map(Some);
        }

        let mut config = Map::from_iter([("includeThoughts".to_owned(), json!(true))]);
        if let Some(level) = thinking.level {
            config.insert(
                "thinkingLevel".to_owned(),
                json!(google_explicit_thinking_level(level)),
            );
        } else if let Some(budget) = thinking.budget_tokens {
            config.insert("thinkingBudget".to_owned(), json!(budget));
        }
        return Ok(Some(Value::Object(config)));
    }

    if let Some(requested_level) = options.reasoning {
        let requested = thinking_level_name(requested_level);
        let clamped_level = clamp_google_thinking_level(requested, level_map);
        let resolved_level = resolve_google_thinking_level(clamped_level, level_map)?;
        if use_level {
            Ok(Some(json!({
                "includeThoughts": true,
                "thinkingLevel": google_api_thinking_level(resolved_level),
            })))
        } else {
            Ok(Some(json!({
                "includeThoughts": true,
                "thinkingBudget": google_thinking_budget(
                    model_id,
                    resolved_level,
                    options.thinking_budgets.as_ref(),
                ),
            })))
        }
    } else if !use_level {
        // Pi's streamSimple explicitly disables token-budget thinking by default.
        Ok(Some(json!({"thinkingBudget": 0})))
    } else {
        // Gemini 3+ may not support fully disabled thinking. Pi clamps "off"
        // through the model's supported-level map and uses that minimum instead.
        let fallback_level = clamp_google_thinking_level("off", level_map);
        if fallback_level == "off" {
            Ok(Some(json!({"thinkingBudget": 0})))
        } else {
            let resolved_level = resolve_google_thinking_level(fallback_level, level_map)?;
            Ok(Some(json!({
                "thinkingLevel": google_api_thinking_level(resolved_level),
            })))
        }
    }
}

fn disabled_google_thinking_config(
    level_map: Option<&std::collections::BTreeMap<String, Option<String>>>,
    use_level: bool,
) -> Result<Value> {
    if !use_level {
        return Ok(json!({"thinkingBudget": 0}));
    }

    // Gemini 3 may not support disabling thinking. Match Pi's model-level
    // clamp: use the first supported level when `off` is unavailable.
    let fallback_level = clamp_google_thinking_level("off", level_map);
    if fallback_level == "off" {
        Ok(json!({"thinkingBudget": 0}))
    } else {
        let resolved_level = resolve_google_thinking_level(fallback_level, level_map)?;
        Ok(json!({
            "thinkingLevel": google_api_thinking_level(resolved_level),
        }))
    }
}

pub(super) fn google_explicit_thinking_level(level: GoogleThinkingLevel) -> &'static str {
    match level {
        GoogleThinkingLevel::ThinkingLevelUnspecified => "THINKING_LEVEL_UNSPECIFIED",
        GoogleThinkingLevel::Minimal => "MINIMAL",
        GoogleThinkingLevel::Low => "LOW",
        GoogleThinkingLevel::Medium => "MEDIUM",
        GoogleThinkingLevel::High => "HIGH",
        GoogleThinkingLevel::Xhigh => "XHIGH",
    }
}

const GOOGLE_THINKING_LEVELS: [&str; 7] =
    ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

pub(super) fn thinking_level_name(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
        ThinkingLevel::Persistent => "persistent",
    }
}

/// Mirror Pi's clampThinkingLevel behavior, including model-specific mappings.
fn clamp_google_thinking_level<'a>(
    requested: &'a str,
    level_map: Option<&std::collections::BTreeMap<String, Option<String>>>,
) -> &'a str {
    if requested == "persistent" {
        if matches!(
            level_map.and_then(|map| map.get("persistent")),
            Some(Some(_))
        ) {
            return "persistent";
        }
        return clamp_google_thinking_level("medium", level_map);
    }
    let requested_index = GOOGLE_THINKING_LEVELS
        .iter()
        .position(|level| *level == requested)
        .unwrap_or(0);
    let supported = |level: &str| match level_map.and_then(|map| map.get(level)) {
        Some(None) => false,
        Some(Some(_)) | None if level == "xhigh" || level == "max" => {
            matches!(level_map.and_then(|map| map.get(level)), Some(Some(_)))
        }
        _ => true,
    };

    if supported(requested) {
        return requested;
    }
    if let Some(level) = GOOGLE_THINKING_LEVELS
        .iter()
        .skip(requested_index + 1)
        .copied()
        .find(|level| supported(level))
    {
        return level;
    }
    GOOGLE_THINKING_LEVELS[..requested_index]
        .iter()
        .rev()
        .copied()
        .find(|level| supported(level))
        .unwrap_or("off")
}

fn resolve_google_thinking_level(
    level: &str,
    level_map: Option<&std::collections::BTreeMap<String, Option<String>>>,
) -> Result<&'static str> {
    let mapped = level_map
        .and_then(|map| map.get(level))
        .and_then(Option::as_deref)
        .unwrap_or(level)
        .to_ascii_lowercase();
    match mapped.as_str() {
        "minimal" => Ok("minimal"),
        "low" => Ok("low"),
        "medium" => Ok("medium"),
        "high" => Ok("high"),
        "xhigh" => Ok("xhigh"),
        _ => bail!("unsupported Google thinking level mapping {level:?} -> {mapped:?}"),
    }
}

fn google_api_thinking_level(level: &str) -> &'static str {
    match level {
        "minimal" => "MINIMAL",
        "low" => "LOW",
        "medium" => "MEDIUM",
        "high" => "HIGH",
        "xhigh" => "XHIGH",
        _ => unreachable!("resolved Google thinking level is validated"),
    }
}

/// Match Pi's model-specific token budgets for Gemini 2.5, or -1 for dynamic.
fn google_thinking_budget(
    model_id: &str,
    level: &str,
    custom_budgets: Option<&ThinkingBudgets>,
) -> i64 {
    let custom = custom_budgets.and_then(|budgets| match level {
        "minimal" => budgets.minimal,
        "low" => budgets.low,
        "medium" => budgets.medium,
        "high" | "xhigh" => budgets.high,
        _ => None,
    });
    if let Some(budget) = custom {
        return i64::from(budget);
    }

    let model_id = model_id.to_ascii_lowercase();
    let defaults = if model_id.contains("2.5-pro") {
        Some([128, 2_048, 8_192, 32_768])
    } else if model_id.contains("2.5-flash-lite") {
        Some([512, 2_048, 8_192, 24_576])
    } else if model_id.contains("2.5-flash") {
        Some([128, 2_048, 8_192, 24_576])
    } else {
        None
    };
    match (defaults, level) {
        (Some(budgets), "minimal") => budgets[0],
        (Some(budgets), "low") => budgets[1],
        (Some(budgets), "medium") => budgets[2],
        (Some(budgets), "high" | "xhigh") => budgets[3],
        _ => -1,
    }
}

fn infer_google_reasoning_support(model_id: &str) -> bool {
    let model_id = model_id.to_ascii_lowercase();
    model_id.contains("2.5")
        || model_id.contains("thinking")
        || uses_google_thinking_level(&model_id)
}

fn uses_google_thinking_level(model_id: &str) -> bool {
    let model_id = model_id.to_ascii_lowercase();
    if matches!(
        model_id.as_str(),
        "gemini-flash-latest" | "gemini-flash-lite-latest"
    ) || model_id.contains("gemma4")
        || model_id.contains("gemma-4")
    {
        return true;
    }

    // Pi's `usesGoogleThinkingLevel` checks unanchored regular expressions, so
    // custom IDs such as `google/gemini-3.1-pro-preview` keep the Gemini wire
    // format too. A catalog lookup may not recognize those IDs, but the model
    // name still carries the API's thinking-level capability.
    for (start, _) in model_id.match_indices("gemini-") {
        let version = &model_id[start + "gemini-".len()..];
        let mut parts = version.splitn(2, '-');
        let numeric = parts.next().unwrap_or_default();
        let suffix = parts.next().unwrap_or_default();
        let major = numeric.split('.').next().unwrap_or_default();
        if major == "3"
            && (suffix.starts_with("pro") || suffix.starts_with("flash"))
            && (numeric == "3"
                || numeric.strip_prefix("3.").is_some_and(|minor| {
                    !minor.is_empty() && minor.chars().all(|c| c.is_ascii_digit())
                }))
        {
            return true;
        }
        if major.parse::<u32>().is_ok_and(|major| major >= 4) {
            return true;
        }
    }
    false
}

/// Construct the streaming endpoint while allowing a configured API root to
/// include its version prefix (as Pi's Google provider does).
fn stream_endpoint(base_url: &str, model: &str) -> Result<Url> {
    let mut url = Url::parse(base_url.trim_end_matches('/'))
        .context("parse Google Generative AI base URL")?;

    // Match @google/genai's tModel(): callers may pass a bare model ID or a
    // model resource path, and reserved path/query delimiters are rejected.
    if model.is_empty() {
        bail!("model is required and must be a string");
    }
    if model.contains("..") || model.contains('?') || model.contains('&') {
        bail!("invalid model parameter");
    }
    let model_path = if model.starts_with("models/") || model.starts_with("tunedModels/") {
        model.to_owned()
    } else {
        format!("models/{model}")
    };
    let path = format!(
        "{}/{}:streamGenerateContent",
        url.path().trim_end_matches('/'),
        model_path
    );
    url.set_path(&path);

    // The SDK uses URLSearchParams.set("alt", "sse"): replace the first
    // existing alt value and remove later duplicates, while retaining other
    // query parameters from a custom base URL.
    let query_pairs = url
        .query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    let mut updated_pairs = Vec::with_capacity(query_pairs.len() + 1);
    let mut replaced_alt = false;
    for (name, value) in query_pairs {
        if name == "alt" {
            if !replaced_alt {
                updated_pairs.push((name, "sse".to_owned()));
                replaced_alt = true;
            }
        } else {
            updated_pairs.push((name, value));
        }
    }
    if !replaced_alt {
        updated_pairs.push(("alt".to_owned(), "sse".to_owned()));
    }
    {
        let mut query = url.query_pairs_mut();
        query.clear();
        for (name, value) in updated_pairs {
            query.append_pair(&name, &value);
        }
    }
    Ok(url)
}

/// Convert the core transcript to Gemini Content objects. Assistant replay
/// keeps ordered rich parts and applies Pi's same-source signature rules.
/// Tool results remain text-only in the current Rust message representation.
fn google_contents(
    messages: &[Message],
    provider: &str,
    api: &str,
    model: &str,
    compat: Option<&Value>,
    supports_images: bool,
) -> Result<Vec<Value>> {
    let mut contents = Vec::new();
    let mut tool_names = HashMap::<String, String>::new();
    let include_tool_ids =
        compat_flag(compat, "googleToolCallIds").unwrap_or_else(|| requires_tool_call_id(model));
    let mut normalized_ids = HashMap::<String, String>::new();
    let mut pending_tool_calls = Vec::<(String, String)>::new();
    let mut tool_results = HashMap::<String, ()>::new();
    let mut dropped_tool_call_ids = std::collections::HashSet::<String>::new();
    let mut after_dropped_assistant = false;

    for message in messages {
        match message {
            Message::Developer { text, .. } => {
                append_missing_tool_results(
                    &mut contents,
                    &pending_tool_calls,
                    &tool_results,
                    include_tool_ids,
                    &normalized_ids,
                );
                pending_tool_calls.clear();
                tool_results.clear();
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
                contents.push(json!({
                    "role": "user",
                    "parts": [{"text": crate::runtime::model::developer_turn_text(text)}]
                }));
            }
            Message::User(content)
            | Message::UserAt { text: content, .. }
            | Message::Notification { text: content, .. } => {
                append_missing_tool_results(
                    &mut contents,
                    &pending_tool_calls,
                    &tool_results,
                    include_tool_ids,
                    &normalized_ids,
                );
                pending_tool_calls.clear();
                tool_results.clear();
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
                contents.push(json!({
                    "role": "user",
                    "parts": [{"text": message.text_for_provider(content)}],
                }));
            }
            Message::UserWithImages { text, images, .. } => {
                append_missing_tool_results(
                    &mut contents,
                    &pending_tool_calls,
                    &tool_results,
                    include_tool_ids,
                    &normalized_ids,
                );
                pending_tool_calls.clear();
                tool_results.clear();
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
                let image_parts = if supports_images {
                    images.len()
                } else {
                    usize::from(!images.is_empty())
                };
                let mut parts = Vec::with_capacity(image_parts + usize::from(!text.is_empty()));
                if !text.is_empty() {
                    parts.push(json!({"text": text}));
                }
                if supports_images {
                    parts.extend(images.iter().map(|image| {
                        json!({
                            "inlineData": {
                                "mimeType": image.mime_type,
                                "data": image.data
                            }
                        })
                    }));
                } else if !images.is_empty() {
                    parts.push(json!({
                        "text": "(image omitted: model does not support images)"
                    }));
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "user", "parts": parts}));
                }
            }
            Message::Assistant {
                text,
                tool_calls,
                stop_reason,
                replay,
                ..
            } => {
                append_missing_tool_results(
                    &mut contents,
                    &pending_tool_calls,
                    &tool_results,
                    include_tool_ids,
                    &normalized_ids,
                );
                pending_tool_calls.clear();
                tool_results.clear();

                // Pi's transcript transformer drops incomplete assistant turns
                // so they are not replayed as model input.
                if matches!(stop_reason.as_deref(), Some("error" | "aborted")) {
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

                let parts = google_assistant_parts(GoogleAssistantPartsParams {
                    replay: replay.as_deref(),
                    text,
                    tool_calls,
                    provider,
                    api,
                    model,
                    include_tool_ids,
                    normalized_ids: &mut normalized_ids,
                    tool_names: &mut tool_names,
                    pending_tool_calls: &mut pending_tool_calls,
                });
                for (call_id, _) in &pending_tool_calls {
                    dropped_tool_call_ids.remove(call_id.as_str());
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "model", "parts": parts}));
                }
            }
            Message::ToolResult {
                id,
                content,
                is_error,
                replay,
            } => {
                if (after_dropped_assistant && pending_tool_calls.is_empty())
                    || dropped_tool_call_ids.contains(id.as_str())
                {
                    continue;
                }
                let name = replay
                    .as_ref()
                    .map(|replay| replay.tool_name.as_str())
                    .or_else(|| tool_names.get(id).map(String::as_str))
                    .with_context(|| {
                        format!("Google function response {id:?} has no matching function call")
                    })?;
                if pending_tool_calls.iter().any(|(call_id, _)| call_id == id) {
                    tool_results.insert(id.clone(), ());
                }
                let (text_result, image_parts) =
                    google_tool_result_content(replay.as_deref(), content, supports_images);
                let has_text = !text_result.trim().is_empty();
                let has_images = !image_parts.is_empty();
                let response_value = if has_text {
                    text_result
                } else if has_images {
                    "(see attached image)".to_owned()
                } else {
                    String::new()
                };
                let response = if *is_error {
                    json!({"error": response_value})
                } else {
                    json!({"output": response_value})
                };
                let multimodal_function_response =
                    compat_flag(compat, "googleMultimodalFunctionResponse")
                        .unwrap_or_else(|| supports_multimodal_function_response(model));
                let mut function_response = json!({"name": name, "response": response});
                if has_images && multimodal_function_response {
                    function_response["parts"] = json!(image_parts);
                }
                let mut function_response_part = json!({"functionResponse": function_response});
                if include_tool_ids {
                    let wire_id = normalized_ids
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| id.clone());
                    function_response_part["functionResponse"]["id"] = json!(wire_id);
                }
                append_google_function_response_part(&mut contents, function_response_part);
                if has_images && !multimodal_function_response {
                    let mut parts = vec![json!({"text": "Tool result image:"})];
                    parts.extend(image_parts);
                    contents.push(json!({"role": "user", "parts": parts}));
                }
            }
            Message::Archived(_) => {}
        }
    }

    append_missing_tool_results(
        &mut contents,
        &pending_tool_calls,
        &tool_results,
        include_tool_ids,
        &normalized_ids,
    );
    Ok(contents)
}

/// Convert rich assistant history to Gemini parts while applying Pi's
/// provider/API/model signature boundary and retaining legacy session support.
pub(super) struct GoogleAssistantPartsParams<'a> {
    pub(super) replay: Option<&'a PiAssistantMessage>,
    pub(super) text: &'a str,
    pub(super) tool_calls: &'a [ToolCall],
    pub(super) provider: &'a str,
    pub(super) api: &'a str,
    pub(super) model: &'a str,
    pub(super) include_tool_ids: bool,
    pub(super) normalized_ids: &'a mut HashMap<String, String>,
    pub(super) tool_names: &'a mut HashMap<String, String>,
    pub(super) pending_tool_calls: &'a mut Vec<(String, String)>,
}

pub(super) fn google_assistant_parts(params: GoogleAssistantPartsParams<'_>) -> Vec<Value> {
    let GoogleAssistantPartsParams {
        replay,
        text,
        tool_calls,
        provider,
        api,
        model,
        include_tool_ids,
        normalized_ids,
        tool_names,
        pending_tool_calls,
    } = params;
    let content = google_replay_content(replay, text, tool_calls, provider, api, model);
    let same_source = replay.is_some_and(|replay| {
        replay.provider == provider && replay.api == api && replay.model == model
    });
    let mut parts = Vec::with_capacity(content.len());
    for block in content {
        match block {
            PiAssistantContent::Text(block) => {
                if block.text.trim().is_empty() && block.text_signature.is_none() {
                    continue;
                }
                let mut part = json!({"text": block.text});
                if let Some(signature) = block.text_signature {
                    part["thoughtSignature"] = json!(signature);
                }
                parts.push(part);
            }
            PiAssistantContent::Thinking(block) => {
                if block.thinking.trim().is_empty() && block.thinking_signature.is_none() {
                    continue;
                }
                let mut part = json!({"thought": true, "text": block.thinking});
                if let Some(signature) = block.thinking_signature {
                    part["thoughtSignature"] = json!(signature);
                }
                parts.push(part);
            }
            PiAssistantContent::ToolCall(call) => {
                let wire_id = if include_tool_ids && !same_source {
                    normalize_tool_call_id(&call.id)
                } else {
                    call.id.clone()
                };
                normalized_ids.insert(call.id.clone(), wire_id.clone());
                tool_names.insert(call.id.clone(), call.name.clone());
                pending_tool_calls.push((call.id.clone(), call.name.clone()));

                let mut function_call = json!({
                    "name": call.name,
                    "args": call.arguments,
                });
                if include_tool_ids {
                    function_call["id"] = json!(wire_id);
                }
                let mut part = json!({"functionCall": function_call});
                if let Some(signature) = call.thought_signature {
                    part["thoughtSignature"] = json!(signature);
                }
                parts.push(part);
            }
        }
    }
    parts
}

pub(super) fn google_replay_content(
    replay: Option<&PiAssistantMessage>,
    text: &str,
    tool_calls: &[ToolCall],
    provider: &str,
    api: &str,
    model: &str,
) -> Vec<PiAssistantContent> {
    let Some(replay) = replay else {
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

    let same_source = replay.provider == provider && replay.api == api && replay.model == model;
    replay
        .content
        .iter()
        .filter_map(|block| match block {
            PiAssistantContent::Text(block) => {
                let signature = same_source
                    .then_some(block.text_signature.as_deref())
                    .flatten()
                    .filter(|signature| valid_google_thought_signature(signature))
                    .map(str::to_owned);
                Some(PiAssistantContent::Text(PiTextContent {
                    text: block.text.clone(),
                    text_signature: signature,
                }))
            }
            PiAssistantContent::Thinking(block) if same_source => {
                let signature = block
                    .thinking_signature
                    .as_deref()
                    // Interactions signs an entire thought step with an opaque
                    // string. GenerateContent signatures are protobuf bytes.
                    .filter(|signature| {
                        if api == "google-interactions" {
                            !signature.is_empty()
                        } else {
                            valid_google_thought_signature(signature)
                        }
                    })
                    .map(str::to_owned);
                if block.thinking.trim().is_empty() && signature.is_none() {
                    return None;
                }
                Some(PiAssistantContent::Thinking(PiThinkingContent {
                    thinking: block.thinking.clone(),
                    thinking_signature: signature,
                    redacted: None,
                }))
            }
            PiAssistantContent::Thinking(_) => None,
            PiAssistantContent::ToolCall(call) => {
                let mut call = call.clone();
                if !same_source
                    || call
                        .thought_signature
                        .as_deref()
                        .is_some_and(|signature| !valid_google_thought_signature(signature))
                {
                    call.thought_signature = None;
                }
                Some(PiAssistantContent::ToolCall(call))
            }
        })
        .collect()
}

/// Protobuf JSON accepts both standard and URL-safe base64 alphabets.
fn valid_google_thought_signature(signature: &str) -> bool {
    if signature.is_empty() || !signature.len().is_multiple_of(4) {
        return false;
    }
    let unpadded_length = signature.trim_end_matches('=').len();
    let padding_length = signature.len() - unpadded_length;
    padding_length <= 2
        && signature.as_bytes()[..unpadded_length]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'-' | b'_'))
        && signature.as_bytes()[unpadded_length..]
            .iter()
            .all(|byte| *byte == b'=')
}

fn append_missing_tool_results(
    contents: &mut Vec<Value>,
    pending_tool_calls: &[(String, String)],
    tool_results: &HashMap<String, ()>,
    include_tool_ids: bool,
    normalized_ids: &HashMap<String, String>,
) {
    for (id, name) in pending_tool_calls {
        if !tool_results.contains_key(id) {
            append_function_response(
                contents,
                name,
                id,
                json!({"error": "No result provided"}),
                include_tool_ids,
                normalized_ids,
            );
        }
    }
}

fn append_function_response(
    contents: &mut Vec<Value>,
    name: &str,
    id: &str,
    response_value: Value,
    include_tool_ids: bool,
    normalized_ids: &HashMap<String, String>,
) {
    let mut response = json!({"name": name, "response": response_value});
    if include_tool_ids {
        let wire_id = normalized_ids
            .get(id)
            .cloned()
            .unwrap_or_else(|| id.to_owned());
        response["id"] = json!(wire_id);
    }
    let function_response = json!({"functionResponse": response});

    append_google_function_response_part(contents, function_response);
}

pub(super) fn append_google_function_response_part(
    contents: &mut Vec<Value>,
    function_response: Value,
) {
    // Google requires function responses from the same tool turn to be sent
    // together as parts of a single user Content.
    if let Some(last) = contents.last_mut().filter(|last| {
        last.get("role").and_then(Value::as_str) == Some("user")
            && last
                .get("parts")
                .and_then(Value::as_array)
                .is_some_and(|parts| {
                    parts
                        .iter()
                        .any(|part| part.get("functionResponse").is_some())
                })
    }) {
        if let Some(parts) = last.get_mut("parts").and_then(Value::as_array_mut) {
            parts.push(function_response);
        }
    } else {
        contents.push(json!({
            "role": "user",
            "parts": [function_response],
        }));
    }
}

pub(super) fn requires_tool_call_id(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    if model.starts_with("claude-") || model.starts_with("gpt-oss-") {
        return true;
    }
    model
        .strip_prefix("gemini-live-")
        .or_else(|| model.strip_prefix("gemini-"))
        .and_then(|rest| {
            let digits: String = rest
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect();
            (!digits.is_empty()).then_some(digits)
        })
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 3)
}

fn normalize_tool_call_id(id: &str) -> String {
    // Pi's regex and subsequent slice operate on UTF-16 code units. Replacing
    // each unit before truncating keeps IDs consistent for non-BMP characters.
    id.encode_utf16()
        .take(64)
        .map(|unit| {
            if unit <= 0x7f {
                let character = unit as u8 as char;
                if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                    return character;
                }
            }
            '_'
        })
        .collect()
}

fn fresh_tool_call_id(name: &str) -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    let sequence = TOOL_CALL_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
    format!(
        "{}_{}_{}",
        normalize_tool_call_id(name),
        timestamp,
        sequence
    )
}

pub(super) fn google_genai_usage(value: &Value) -> Option<ProviderUsage> {
    let value = value.as_object()?;
    let prompt_tokens = value
        .get("promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let cached_tokens = value
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let candidate_tokens = value
        .get("candidatesTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let thought_tokens = value
        .get("thoughtsTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    Some(ProviderUsage {
        input_tokens: prompt_tokens.saturating_sub(cached_tokens),
        output_tokens: candidate_tokens.saturating_add(thought_tokens),
        cache_read_tokens: cached_tokens,
        cache_read_unreported: value
            .get("cachedContentTokenCount")
            .and_then(Value::as_u64)
            .is_none(),
        cache_write_unreported: true,
        cache_write_tokens: 0,
        cost: None,
        cache_write_1h_tokens: None,
        reasoning_tokens: Some(thought_tokens),
        total_tokens: value
            .get("totalTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
    })
}

const JSON_SCHEMA_NAME_MAPS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
    "dependencies",
];

const JSON_SCHEMA_SUBSCHEMAS: &[&str] = &[
    "additionalProperties",
    "unevaluatedProperties",
    "propertyNames",
    "items",
    "prefixItems",
    "additionalItems",
    "unevaluatedItems",
    "contains",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "if",
    "then",
    "else",
    "contentSchema",
];

fn rewrite_const_as_enum(schema: &Value) -> Value {
    rewrite_schema(schema, false)
}

fn rewrite_schema(schema: &Value, is_name_map: bool) -> Value {
    match schema {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| rewrite_schema(item, false))
                .collect(),
        ),
        Value::Object(object) => {
            let mut result = Map::new();
            for (key, value) in object {
                let rewritten = if JSON_SCHEMA_SUBSCHEMAS.contains(&key.as_str()) {
                    rewrite_schema(value, false)
                } else if JSON_SCHEMA_NAME_MAPS.contains(&key.as_str()) {
                    rewrite_schema(value, true)
                } else if is_name_map {
                    rewrite_schema(value, false)
                } else {
                    value.clone()
                };
                result.insert(key.clone(), rewritten);
            }
            if !is_name_map
                && !result.contains_key("enum")
                && let Some(constant @ (Value::String(_) | Value::Number(_))) =
                    result.remove("const")
            {
                result.insert("enum".to_owned(), Value::Array(vec![constant]));
            }
            Value::Object(result)
        }
        other => other.clone(),
    }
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
    use crate::runtime::{
        CacheRetention, ConstrainedSampling, ProviderResponseBody, ProviderTransport,
        StrictSampling,
    };

    #[derive(Default)]
    struct CaptureTransport {
        requests: Mutex<Vec<ProviderHttpRequest>>,
    }

    impl ProviderTransport for CaptureTransport {
        fn send<'a>(
            &'a self,
            request: ProviderHttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>> {
            self.requests.lock().unwrap().push(request);
            Box::pin(async move {
                let (sender, body) = ProviderResponseBody::channel(1);
                drop(sender);
                Ok(ProviderHttpResponse {
                    metadata: ProviderResponse {
                        status: 200,
                        status_text: None,
                        headers: BTreeMap::new(),
                    },
                    body,
                })
            })
        }
    }

    #[tokio::test]
    async fn opencode_session_header_uses_provider_context() {
        let transport = Arc::new(CaptureTransport::default());
        let options = ProviderRequestOptions {
            session_id: Some("session-123".to_owned()),
            http_transport: Some(transport.clone()),
            ..Default::default()
        };
        let client = Client::new();
        let endpoint =
            Url::parse("https://example.test/v1beta/models/gemini:streamGenerateContent").unwrap();
        let body = json!({"contents": []});
        let model_headers = HeaderMap::new();
        send_google_request(SendGoogleRequestParams {
            client: &client,
            endpoint,
            auth: GoogleRequestAuth::ApiKey("test-key"),
            body: &body,
            options: &options,
            base_url: "https://example.test",
            model_headers: &model_headers,
            provider: "opencode",
            provider_label: "Google Generative AI",
        })
        .await
        .unwrap();

        let requests = transport.requests.lock().unwrap();
        assert_eq!(
            requests[0]
                .headers
                .get("x-opencode-session")
                .map(String::as_str),
            Some("session-123")
        );
    }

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

    fn provider() -> GoogleGenAiProvider {
        GoogleGenAiProvider {
            client: Client::new(),
            provider: "google".to_owned(),
            model: "gemini-test".to_owned(),
            base_url: "https://example.test/v1beta".to_owned(),
            api_key: "test-key".to_owned(),
            model_headers: HeaderMap::new(),
        }
    }

    fn sse(payload: Value) -> String {
        format!("data: {payload}\n\n")
    }

    // Exercise both sides of an Interactions tool turn through the same HTTP fixture
    // as GenerateContent. These protocols use different endpoints and replay formats.
    #[tokio::test]
    async fn google_interactions_replays_signed_calls_and_reports_usage() -> Result<()> {
        use crate::runtime::provider::ProviderClient;

        let first = [
            json!({"event_type":"step.start", "index":0, "step":{"type":"thought"}}),
            json!({"event_type":"step.delta", "index":0, "delta":{"type":"thought_signature","signature":"signed-"}}),
            json!({"event_type":"step.delta", "index":0, "delta":{"type":"thought_signature","signature":"step"}}),
            json!({"event_type":"step.stop", "index":0}),
            json!({"event_type":"step.start", "index":1, "step":{"type":"function_call","id":"c1","name":"lookup"}}),
            json!({"event_type":"step.delta", "index":1, "delta":{"type":"arguments_delta","arguments":"{\"key\":"}}),
            json!({"event_type":"step.delta", "index":1, "delta":{"type":"arguments_delta","arguments":"17}"}}),
            json!({"event_type":"step.stop", "index":1}),
            json!({"event_type":"interaction.completed","interaction":{"id":"turn-1","status":"requires_action","usage":{
                "total_input_tokens":13,"total_cached_tokens":4,"total_output_tokens":6,"total_thought_tokens":2,"total_tokens":21
            }}}),
        ].into_iter().map(sse).collect();
        let follow = [
            json!({"event_type":"step.start","index":0,"step":{"type":"model_output"}}),
            json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":"found"}}),
            json!({"event_type":"step.stop","index":0}),
            json!({"event_type":"interaction.completed","interaction":{"status":"completed"}}),
        ]
        .into_iter()
        .map(sse)
        .collect();
        let transport = Arc::new(ScriptedTransport::with_responses(vec![
            (200, first),
            (200, follow),
        ]));
        let options = ProviderRequestOptions {
            http_transport: Some(transport.clone()),
            ..Default::default()
        };
        let provider = ProviderClient::new(
            "google".parse()?,
            Some("google-interactions".parse()?),
            "gemini-test",
            "test-key".to_owned(),
            Some("https://example.test/v1beta".to_owned()),
            None,
            None,
        )?;
        let mut messages = vec![Message::User("look it up".to_owned())];
        let tools = [ToolSpec {
            name: "lookup".to_owned(),
            description: "Look up a record".to_owned(),
            input_schema: json!({"type":"object","properties":{"key":{"type":"integer"}}}),
            constrained_sampling: None,
            execution_mode: None,
        }];
        let result = provider
            .complete(&messages, "system", &tools, &options, &mut |_| Ok(()))
            .await?;
        assert_eq!(result.stop_reason.as_deref(), Some("toolUse"));
        assert_eq!(result.tool_calls[0].input, json!({"key":17}));
        let usage = result.usage.as_ref().expect("usage for tool call");
        assert_eq!(
            (
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens,
                usage.reasoning_tokens,
                usage.total_tokens
            ),
            (9, 8, 4, Some(2), 21)
        );
        let (provider_id, api, model) = provider.history_identity();
        let replay = result.to_pi_assistant_message(provider_id, api, model, None, "", 0, None);
        messages.push(Message::Assistant {
            text: result.text,
            tool_calls: result.tool_calls,
            usage: result.usage,
            stop_reason: result.stop_reason,
            response_id: result.response_id,
            replay: Some(Box::new(replay)),
        });
        messages.push(Message::ToolResult {
            id: "c1".to_owned(),
            content: "match".to_owned(),
            is_error: false,
            replay: None,
        });
        let mut streamed = String::new();
        let result = provider
            .complete(&messages, "system", &tools, &options, &mut |text| {
                streamed.push_str(text);
                Ok(())
            })
            .await?;
        assert_eq!(result.stop_reason.as_deref(), Some("stop"));
        assert_eq!(streamed, "found");
        let requests = transport.requests.lock().unwrap();
        let request = requests.last().unwrap();
        assert_eq!(request.url, "https://example.test/v1beta/interactions");
        assert_eq!(request.headers["x-goog-api-key"], "test-key");
        assert!(!request.headers.contains_key("authorization"));
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap())?;
        assert_eq!(body["store"], false);
        assert_eq!(body["tools"][0]["name"], "lookup");
        assert_eq!(
            body["input"][1],
            json!({"type":"thought","signature":"signed-step"})
        );
        assert_eq!(
            body["input"][2],
            json!({"type":"function_call","id":"c1","name":"lookup","arguments":{"key":17}})
        );
        assert_eq!(
            body["input"][3],
            json!({"type":"function_result","call_id":"c1","name":"lookup","result":"match"})
        );
        Ok(())
    }

    #[tokio::test]
    async fn google_interactions_preserves_truncated_output_without_reporting_success() -> Result<()>
    {
        let body = sse(json!({"event_type":"step.start","index":0,"step":{"type":"model_output"}}))
            + &sse(
                json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":"partial"}}),
            )
            + "data: [DONE]\n\n";
        let options = ProviderRequestOptions {
            http_transport: Some(Arc::new(ScriptedTransport::with_responses(vec![(
                200, body,
            )]))),
            ..Default::default()
        };
        let provider = crate::runtime::provider::ProviderClient::new(
            "google".parse()?,
            Some("google-interactions".parse()?),
            "gemini-test",
            "test-key".to_owned(),
            None,
            None,
            None,
        )?;
        let result = provider
            .complete(
                &[Message::User("go".to_owned())],
                "",
                &[],
                &options,
                &mut |_| Ok(()),
            )
            .await?;
        assert_eq!(result.text, "partial");
        assert_eq!(result.stop_reason.as_deref(), Some("error"));
        assert!(result.stream_error.is_some());
        Ok(())
    }

    fn stream_body(reason: &str) -> String {
        sse(json!({
            "responseId": "resp-1",
            "modelVersion": "gemini-test",
            "candidates": [{
                "content": {"parts": [{"text": "hello"}]},
                "finishReason": reason
            }],
            "usageMetadata": {
                "promptTokenCount": 12,
                "cachedContentTokenCount": 2,
                "candidatesTokenCount": 3,
                "thoughtsTokenCount": 1,
                "totalTokenCount": 18
            }
        }))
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
    async fn stream_starts_before_payload_and_reports_usage_and_stop_reason() {
        let transport = Arc::new(ScriptedTransport::with_responses(vec![(
            200,
            stream_body("STOP"),
        )]));
        let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
        let completion = completion.expect("Google Generative AI completion");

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
        assert_eq!(completion.raw_stop_reason.as_deref(), Some("STOP"));
        let usage = completion.usage.expect("usage");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.cache_read_tokens, 2);
        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.reasoning_tokens, Some(1));
        assert_eq!(usage.total_tokens, 18);
    }

    #[tokio::test]
    async fn maps_finish_reasons_to_stop_reasons() {
        for (reason, expected, error) in [
            ("STOP", "stop", false),
            ("MAX_TOKENS", "length", false),
            ("CONTINUATION", "length", false),
            ("SAFETY", "error", true),
            ("MALFORMED_RESPONSE", "error", true),
        ] {
            let transport = Arc::new(ScriptedTransport::with_responses(vec![(
                200,
                stream_body(reason),
            )]));
            let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
            let completion = completion.expect("Google Generative AI completion");
            assert_eq!(completion.stop_reason.as_deref(), Some(expected));
            assert_eq!(completion.error_message.is_some(), error);
            if error {
                // Retry classification uses this provider diagnostic.
                assert_eq!(
                    completion.error_message.unwrap(),
                    format!("Provider stopped with: {reason}")
                );
            }
            assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
        }
    }

    // A tool follow-up is the first request that must send back the model's signature.
    #[tokio::test]
    async fn google_tool_replay_preserves_url_safe_signatures() -> Result<()> {
        let turn = sse(json!({"candidates":[{
            "content":{"parts":[{"functionCall":{"name":"tool_call","id":"t1","args":{"name":"todo","arguments":"{}"}},"thoughtSignature":"a-_b"}]},
            "finishReason":"STOP"
        }]}));
        let transport = Arc::new(ScriptedTransport::with_responses(vec![
            (200, turn),
            (200, stream_body("STOP")),
        ]));
        let (result, _) = complete(transport.clone(), ProviderRequestOptions::default()).await;
        let result = result?;
        let replay = result.to_pi_assistant_message(
            "google",
            "google-generative-ai",
            "gemini-test",
            None,
            "",
            0,
            None,
        );
        let messages = [
            Message::Assistant {
                text: result.text,
                tool_calls: result.tool_calls,
                usage: result.usage,
                stop_reason: result.stop_reason,
                response_id: result.response_id,
                replay: Some(Box::new(replay)),
            },
            Message::ToolResult {
                id: "t1".to_owned(),
                content: "done".to_owned(),
                is_error: false,
                replay: None,
            },
        ];
        provider()
            .complete_with_stream_events(
                &messages,
                "system",
                &[crate::runtime::tools::definitions()
                    .into_iter()
                    .find(|t| t.name == "tool_call")
                    .unwrap()],
                &ProviderRequestOptions {
                    http_transport: Some(transport.clone()),
                    ..Default::default()
                },
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            )
            .await?;
        let requests = transport.requests.lock().unwrap();
        let body: Value =
            serde_json::from_slice(requests.last().unwrap().body.as_deref().unwrap())?;
        assert_eq!(body["contents"][0]["parts"][0]["thoughtSignature"], "a-_b");
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["properties"]["arguments"]
                ["type"],
            "string"
        );
        assert_eq!(
            body["contents"][0]["parts"][0]["functionCall"]["args"]["arguments"],
            "{}"
        );
        assert_eq!(
            body["contents"][1]["parts"][0]["functionResponse"]["name"],
            "tool_call"
        );
        Ok(())
    }

    #[tokio::test]
    async fn error_before_first_payload_still_emits_start() {
        let transport = Arc::new(ScriptedTransport::with_responses(vec![(
            200,
            "data: not-json\n\n".to_owned(),
        )]));
        let (completion, events) = complete(transport, ProviderRequestOptions::default()).await;
        let completion = completion.expect("stream failures become error completions");
        assert_eq!(completion.stop_reason.as_deref(), Some("error"));
        assert!(matches!(events.first(), Some(AssistantStreamEvent::Start)));
    }

    #[tokio::test]
    async fn retries_transient_statuses_and_forwards_timeout() {
        let transport = Arc::new(ScriptedTransport::with_responses(vec![
            (500, r#"{"error":{"message":"boom"}}"#.to_owned()),
            (200, stream_body("STOP")),
        ]));
        let (completion, _) = complete(
            transport.clone(),
            ProviderRequestOptions {
                max_retries: Some(1),
                timeout_ms: Some(4_321),
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            },
        )
        .await;
        let completion = completion.expect("retried Google Generative AI completion");
        assert_eq!(completion.stop_reason.as_deref(), Some("stop"));
        let requests = transport.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|request| request.timeout_ms == Some(4_321))
        );
        let body: Value = serde_json::from_slice(requests[1].body.as_deref().unwrap()).unwrap();
        // Cache retention is a Pi Messages / cache-capable-provider option and
        // does not add fields to a Google request.
        assert!(body.get("cacheRetention").is_none());
        assert!(body.get("cachedContent").is_none());
    }

    #[tokio::test]
    async fn compat_supports_strict_mode_overrides_model_name_heuristic() {
        let model_id = "custom-unversioned-gemini-strict";
        crate::runtime::model_catalog::replace_dynamic_provider_models(
            "google",
            vec![crate::runtime::ModelRecord {
                provider: "google".to_owned(),
                id: model_id.to_owned(),
                name: "Custom Strict Gemini".to_owned(),
                api: "google-generative-ai".to_owned(),
                base_url: Some("https://example.test/v1beta".to_owned()),
                context_window: 128_000,
                max_output_tokens: 8_192,
                capabilities: crate::runtime::ModelCapabilities {
                    input_modalities: vec!["text".to_owned()],
                    output_modalities: vec!["text".to_owned()],
                    reasoning: false,
                    tools: Some(true),
                    structured_output: Some(true),
                },
                cost: crate::runtime::ModelCost::default(),
                thinking_level_map: None,
                prompt_cache: None,
                input_limits: None,
                headers: Default::default(),
                compat: Some(json!({"supportsStrictMode": true})),
                extra: Default::default(),
            }],
        );
        let transport = Arc::new(ScriptedTransport::with_responses(vec![(
            200,
            stream_body("STOP"),
        )]));
        let tool = ToolSpec {
            name: "lookup".to_owned(),
            description: "Look up a record".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            }),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema {
                strict: StrictSampling::Require,
            }),
            execution_mode: None,
        };
        let mut p = provider();
        p.model = model_id.to_owned();
        let completion = p
            .complete_with_stream_events(
                &[Message::User("go".to_owned())],
                "system",
                &[tool],
                &ProviderRequestOptions {
                    http_transport: Some(transport.clone()),
                    ..Default::default()
                },
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            )
            .await
            .expect("compat.supportsStrictMode=true enables strict tool sampling");
        assert_eq!(completion.stop_reason.as_deref(), Some("stop"));
        let requests = transport.requests.lock().unwrap();
        let body: Value = serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body["toolConfig"]["functionCallingConfig"]["mode"],
            "VALIDATED"
        );
        crate::runtime::model_catalog::replace_dynamic_provider_models("google", Vec::new());
    }

    #[test]
    fn google_thinking_config_uses_catalog_model_and_contents_drop_orphaned_tool_results() {
        let model = find_model("google", "gemini-3.1-pro-preview")
            .expect("gemini-3.1-pro-preview in catalog");
        let default_cfg = google_thinking_config(
            "gemini-3.1-pro-preview",
            Some(&model),
            &ProviderRequestOptions::default(),
        )
        .unwrap()
        .expect("thinking config");
        assert!(
            default_cfg.get("thinkingBudget").is_none(),
            "Gemini 3.1 Pro must clamp default off to a supported thinkingLevel, got {default_cfg}"
        );
        assert!(default_cfg.get("thinkingLevel").is_some(), "{default_cfg}");

        // Catalog metadata decides for renamed and custom models, in both
        // directions, without touching the id heuristic.
        let mut renamed = model.clone();
        renamed.id = "renamed-gemini".to_owned();
        renamed.compat = Some(json!({"googleThinkingLevel": true}));
        let renamed_cfg = google_thinking_config(
            "renamed-gemini",
            Some(&renamed),
            &ProviderRequestOptions::default(),
        )
        .unwrap()
        .expect("thinking config");
        assert!(renamed_cfg.get("thinkingLevel").is_some(), "{renamed_cfg}");

        let mut revoked = renamed.clone();
        revoked.compat = Some(json!({"googleThinkingLevel": false}));
        let revoked_cfg = google_thinking_config(
            "renamed-gemini",
            Some(&revoked),
            &ProviderRequestOptions::default(),
        )
        .unwrap()
        .expect("thinking config");
        assert!(revoked_cfg.get("thinkingBudget").is_some(), "{revoked_cfg}");

        let messages = vec![
            Message::User("hi".to_owned()),
            Message::Assistant {
                text: String::new(),
                tool_calls: vec![crate::runtime::model::ToolCall {
                    id: "call-err".to_owned(),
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
                id: "call-err".to_owned(),
                content: "cancelled".to_owned(),
                is_error: true,
                replay: None,
            },
        ];
        let contents = google_contents(
            &messages,
            "google",
            "google-generative-ai",
            "gemini-2.5-flash",
            None,
            true,
        )
        .expect("orphaned tool result after aborted assistant must be skipped");
        assert_eq!(contents.len(), 1);
    }
}
