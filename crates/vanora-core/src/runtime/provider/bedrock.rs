//! Native Amazon Bedrock ConverseStream adapter.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use aws_config::{BehaviorVersion, Region};
use aws_sdk_bedrockruntime::{
    Client,
    config::{Credentials, SharedCredentialsProvider, Token},
    types::{
        AnyToolChoice, AutoToolChoice, CachePointBlock, CachePointType, CacheTtl, ContentBlock,
        ContentBlockDelta, ContentBlockStart, ConversationRole, ConverseStreamOutput, ImageBlock,
        ImageFormat, ImageSource, InferenceConfiguration, Message as BedrockMessage,
        ReasoningContentBlock, ReasoningTextBlock, SpecificToolChoice, StopReason,
        SystemContentBlock, TokenUsage, Tool, ToolChoice as BedrockToolChoice, ToolConfiguration,
        ToolInputSchema, ToolResultBlock, ToolResultContentBlock, ToolResultStatus,
        ToolSpecification, ToolUseBlock,
    },
};
use aws_smithy_runtime_api::box_error::BoxError;
use aws_smithy_runtime_api::client::{
    auth::AuthSchemeId,
    interceptors::Intercept,
    orchestrator::{HttpRequest, HttpResponse},
    runtime_components::RuntimeComponents,
};
use aws_smithy_types::config_bag::ConfigBag;
use aws_smithy_types::{Blob, Document, Number, body::SdkBody};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};
use tokio::sync::OnceCell;

use crate::runtime::{
    AssistantStreamEvent, BedrockThinkingDisplay, CacheRetention, ClientIdentity,
    ConstrainedSampling, OnResponseHook, ProviderCallContext, ProviderRequestOptions,
    ProviderResponse, ProviderUsage, StrictSampling, ThinkingLevel, ToolChoice, UserAgentMode,
    make_strict_json_schema,
    model::{
        Completion, Message, PiAssistantContent, PiAssistantMessageDiagnostic, PiImageContent,
        PiInputContent, PiTextContent, PiThinkingContent, PiToolCall, ToolCall,
        ToolCallArgumentsStream, ToolSpec,
    },
    model_catalog::{ModelRecord, find_model},
};

use super::callbacks::{StreamEventCallback, TextCallback};
use super::estimate;
use super::strict_tool_limits::{
    has_exceeded as has_exceeded_strict_tool_limits,
    mark_exceeded as mark_strict_tool_limits_exceeded,
};

const EMPTY_TEXT_PLACEHOLDER: &str = "<empty>";
const NON_VISION_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const REDACTED_THINKING_PLACEHOLDER: &str = "[Reasoning redacted]";
const BEDROCK_DATA_RETENTION_DOCS_URL: &str =
    "https://docs.aws.amazon.com/bedrock/latest/userguide/data-retention.html";
const MAX_BEDROCK_ERROR_BODY_CHARS: usize = 4_000;
const BEDROCK_CONTEXT_SAFETY_TOKENS: u64 = 4_096;
const BEDROCK_CONTEXT_SAFETY_RATIO_PERCENT: u64 = 15;
const BEDROCK_MIN_OUTPUT_WITH_RATIO_MARGIN: u64 = 32_768;
const THINKING_BINDING_CONTROLS_BETA: &str = "thinking-binding-controls-2026-08-01";
const STRICT_TOOL_LIMIT_ERROR_MESSAGES: &[&str] = &[
    "The compiled grammar is too large",
    "Too many strict tools (",
    "Schemas contains too many parameters with union types (",
];

/// Bedrock client settings. `api_key` is a bearer token; when it is absent the
/// AWS SDK default credential chain resolves ambient environment, profile,
/// web identity, container, and instance-role credentials.
pub(crate) struct BedrockProvider {
    model: String,
    endpoint: Option<String>,
    api_key: Option<String>,
    region: Option<String>,
    profile: Option<String>,
    client: OnceCell<Client>,
}

impl BedrockProvider {
    pub(crate) fn new(
        model: impl Into<String>,
        endpoint: Option<String>,
        api_key: Option<String>,
        region: Option<String>,
        profile: Option<String>,
    ) -> Self {
        Self {
            model: model.into(),
            endpoint,
            api_key,
            region,
            profile,
            client: OnceCell::new(),
        }
    }

    pub(crate) async fn complete_with_stream_events(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        if options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
        {
            bail!("Bedrock request was aborted");
        }
        let resolve_client = async {
            if options.api_key.is_some()
                || options.bearer_token.is_some()
                || options.region.is_some()
                || options.profile.is_some()
                || options
                    .env
                    .as_ref()
                    .is_some_and(|values| !values.is_empty())
            {
                build_client(self, options).await
            } else {
                self.client().await.cloned()
            }
        };
        let client = if let Some(signal) = options.signal.as_ref() {
            tokio::select! {
                biased;
                _ = signal.cancelled() => bail!("Bedrock request was aborted"),
                result = resolve_client => result?,
            }
        } else {
            resolve_client.await?
        };
        let model_record = find_model("amazon-bedrock", &self.model);
        // Pi's transformMessages lowers images to a placeholder when the
        // selected model's catalog entry does not advertise image input.
        // Unknown model IDs keep the pass-through behavior because their
        // supported modalities are not known locally.
        let supports_images = model_record.as_ref().is_none_or(|model| {
            model
                .capabilities
                .input_modalities
                .iter()
                .any(|modality| modality == "image")
        });
        let cache_retention = resolve_cache_retention(options);
        let cache_prompt = cache_retention != CacheRetention::None
            && supports_prompt_caching(&self.model, model_record.as_ref(), options);
        let long_cache_ttl = cache_retention == CacheRetention::Long;
        let context_tokens = estimate::estimate_context_tokens(messages, system, tools);
        let is_claude_model = is_anthropic_claude_model(&self.model, model_record.as_ref());
        let base_max_tokens = model_record
            .as_ref()
            .map(|model| {
                let requested_max_tokens = options
                    .max_tokens
                    .map(u64::from)
                    .unwrap_or(model.max_output_tokens);
                clamp_bedrock_max_tokens(requested_max_tokens, context_tokens, model.context_window)
            })
            .or_else(|| options.max_tokens.map(u64::from));
        let thinking_adjustment = adjust_claude_thinking_budget(
            &self.model,
            model_record.as_ref(),
            options,
            base_max_tokens,
            context_tokens,
        );
        let effective_max_tokens = thinking_adjustment
            .as_ref()
            .map(|adjustment| adjustment.max_tokens)
            .or(base_max_tokens);
        // Pi's inferenceMaxTokens is the caller's maxTokens, else the catalog
        // ceiling for Claude models only
        // (packages/ai/src/api/bedrock-converse-stream.ts); other Converse
        // schemas reject a maxTokens the caller never requested.
        let inference_max_tokens = if options.max_tokens.is_some() || is_claude_model {
            effective_max_tokens
        } else {
            None
        };
        let inference_config = inference_configuration(options, inference_max_tokens)?;
        let additional_model_request_fields = additional_model_request_fields(
            &self.model,
            model_record.as_ref(),
            options,
            thinking_adjustment.as_ref(),
        )?;
        let request_metadata = bedrock_request_metadata(options);
        let supports_reasoning_replay = model_record
            .as_ref()
            .and_then(|record| record.compat.as_ref())
            .and_then(|compat| compat.get("supportsReasoningReplay"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let request_messages = bedrock_messages(
            messages,
            cache_prompt,
            long_cache_ttl,
            supports_images,
            &self.model,
            is_claude_model,
            supports_reasoning_replay,
        )?;
        let mut request_system = Vec::new();
        if !system.is_empty() {
            request_system.push(SystemContentBlock::Text(system.to_owned()));
            if cache_prompt {
                request_system.push(SystemContentBlock::CachePoint(cache_point(long_cache_ttl)?));
            }
        }
        let supports_strict_mode = model_record
            .as_ref()
            .and_then(|record| record.compat.as_ref())
            .and_then(|compat| compat.get("supportsStrictMode"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut disable_preferred_strict_tools =
            has_exceeded_strict_tool_limits(options.session_id.as_deref());
        let (mut response, response_headers) = loop {
            let (tool_config, has_preferred_strict_tools) = build_tool_config(
                tools,
                options.tool_choice.as_ref(),
                supports_strict_mode,
                disable_preferred_strict_tools,
            )?;
            let mut request = client
                .converse_stream()
                .model_id(&self.model)
                .inference_config(inference_config.clone());
            if let Some(metadata) = request_metadata.as_ref() {
                for (key, value) in metadata {
                    request = request.request_metadata(key.clone(), value.clone());
                }
            }
            for message in request_messages.iter().cloned() {
                request = request.messages(message);
            }
            for block in request_system.iter().cloned() {
                request = request.system(block);
            }
            if let Some(tool_config) = tool_config.as_ref() {
                request = request.tool_config(tool_config.clone());
            }
            if let Some(fields) = additional_model_request_fields.as_ref() {
                request = request.additional_model_request_fields(fields.clone());
            }

            let payload_override = if let Some(hook) = options.on_payload.as_ref() {
                let context = bedrock_call_context(&self.model);
                let mut payload = bedrock_request_payload(
                    &self.model,
                    &request_messages,
                    &request_system,
                    &inference_config,
                    tool_config.as_ref(),
                    additional_model_request_fields.as_ref(),
                    request_metadata.as_ref(),
                )?;
                super::request::apply_on_payload_hook(Some(hook), &mut payload, &context).await?;
                let payload = payload
                    .as_object()
                    .context("Bedrock on_payload hook must return an object")?;
                let model_id = payload
                    .get("modelId")
                    .and_then(Value::as_str)
                    .filter(|model_id| !model_id.is_empty())
                    .context("Bedrock on_payload hook must preserve a non-empty modelId")?
                    .to_owned();
                let body_payload = Value::Object(
                    payload
                        .iter()
                        .filter(|(key, _)| is_converse_stream_body_field(key))
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                );
                Some((
                    model_id,
                    serde_json::to_vec(&body_payload).context("encode Bedrock on_payload body")?,
                ))
            } else {
                None
            };

            if options
                .signal
                .as_ref()
                .is_some_and(|signal| signal.is_cancelled())
            {
                bail!("Bedrock request was aborted");
            }

            let response_headers = Arc::new(Mutex::new(None));
            let mut customized = request
                .customize()
                .interceptor(BedrockResponseCapture(Arc::clone(&response_headers)));
            if let Some((model_id, body)) = payload_override {
                customized = customized.map_request(move |mut request: HttpRequest| {
                    rewrite_bedrock_model_path(&mut request, &model_id)
                        .map_err(|error| BedrockRequestMapError(format!("{error:#}")))?;
                    *request.body_mut() = SdkBody::from(body.clone());
                    request
                        .headers_mut()
                        .try_insert("content-length", body.len().to_string())
                        .map_err(|error| BedrockRequestMapError(format!("{error:#}")))?;
                    Ok::<_, BedrockRequestMapError>(request)
                });
            }
            let custom_headers =
                request_headers(options.headers.as_ref(), options.identity.as_ref());
            if !custom_headers.is_empty() {
                customized = customized.map_request(move |mut request: HttpRequest| {
                    for (name, value) in &custom_headers {
                        if is_reserved_header(name) {
                            continue;
                        }
                        request
                            .headers_mut()
                            .try_insert(name.clone(), value.clone())
                            .map_err(|error| BedrockRequestMapError(format!("{error:#}")))?;
                    }
                    Ok::<_, BedrockRequestMapError>(request)
                });
            }
            let send = customized.send();
            let result = if let Some(signal) = options.signal.as_ref() {
                tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("Bedrock request was aborted"),
                    result = send => result,
                }
            } else {
                send.await
            };
            match result {
                Ok(response) => break (response, response_headers),
                Err(error)
                    if !disable_preferred_strict_tools
                        && has_preferred_strict_tools
                        && is_strict_tool_limit_error(&error) =>
                {
                    disable_preferred_strict_tools = true;
                    mark_strict_tool_limits_exceeded(options.session_id.as_deref());
                }
                Err(error) => return Err(format_bedrock_sdk_error(&error)),
            }
        };
        let response_metadata = response_headers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let response_request_id = response_metadata
            .as_ref()
            .and_then(bedrock_response_request_id);
        if let Some(hook) = options.on_response.as_ref() {
            let response = response_metadata
                .as_ref()
                .context("Bedrock SDK did not expose response metadata to the response hook")?;
            invoke_response_hook(hook, response, &self.model).await?;
        }
        // The response headers are in hand, so the assistant stream has started
        // even if the first event never arrives or fails to parse.
        on_stream_event(AssistantStreamEvent::Start)?;
        let mut text = String::new();
        let mut tool_calls = BTreeMap::<i32, PartialToolCall>::new();
        let mut tool_call_content_indices = BTreeMap::<i32, usize>::new();
        let mut content = Vec::<PiAssistantContent>::new();
        let mut open_blocks = BTreeMap::<i32, BedrockOpenBlock>::new();
        let mut stop_reason = None;
        let mut raw_stop_reason = None;
        let mut error_message = None;
        let mut usage = None;
        let mut stream_error_code = None;
        let mut stream_error_request_id = None;

        let call_context = bedrock_call_context(&self.model);
        let stream_result: Result<()> = async {
            loop {
                let next_event = if let Some(signal) = options.signal.as_ref() {
                    tokio::select! {
                        biased;
                        _ = signal.cancelled() => bail!("Bedrock request was aborted"),
                        result = response.stream.recv() => result,
                    }
                } else {
                    response.stream.recv().await
                };
                let Some(event) = next_event.map_err(|error| {
                    let (error_code, request_id) = bedrock_stream_error_metadata(&error);
                    stream_error_code = error_code;
                    stream_error_request_id = request_id;
                    format_bedrock_error(&error)
                })? else {
                    break;
                };
                if let Some(hook) = options.on_provider_stream_event.as_ref() {
                    let payload = bedrock_stream_event_value(&event);
                    hook(&payload, &call_context).await?;
                }
                match event {
                ConverseStreamOutput::MessageStart(event) => {
                    if !matches!(event.role(), ConversationRole::Assistant) {
                        bail!(
                            "Unexpected assistant message start but Bedrock returned another role"
                        );
                    }
                }
                ConverseStreamOutput::ContentBlockStart(event) => {
                    match event.start() {
                        Some(ContentBlockStart::ToolUse(tool_use)) => {
                            let index = event.content_block_index();
                            let id = tool_use.tool_use_id().to_owned();
                            if tool_calls
                                .insert(
                                    index,
                                    PartialToolCall {
                                        id: id.clone(),
                                        name: tool_use.name().to_owned(),
                                        arguments: ToolCallArgumentsStream::default(),
                                        complete: false,
                                    },
                                )
                                .is_some()
                            {
                                bail!("Bedrock reopened tool-use content block {index}");
                            }
                            let content_index = content.len();
                            let name = tool_use.name().to_owned();
                            content.push(PiAssistantContent::ToolCall(PiToolCall {
                                id: id.clone(),
                                name: name.clone(),
                                arguments: serde_json::Map::new(),
                                thought_signature: None,
                                namespace: None,
                                arguments_error: None,
                            }));
                            tool_call_content_indices.insert(index, content_index);
                            open_blocks.insert(
                                index,
                                BedrockOpenBlock {
                                    content_index,
                                    kind: BedrockOpenBlockKind::Tool,
                                },
                            );
                            on_stream_event(AssistantStreamEvent::ToolCallStart {
                                content_index,
                                id,
                                name,
                                arguments: String::new(),
                            })?;
                        }
                        // Pi's Bedrock adapter ignores non-tool content-block starts.
                        Some(ContentBlockStart::Image(_) | ContentBlockStart::ToolResult(_)) => {}
                        Some(_) => {}
                        None => {}
                    }
                }
                ConverseStreamOutput::ContentBlockDelta(event) => {
                    let index = event.content_block_index();
                    match event.delta() {
                        Some(ContentBlockDelta::Text(fragment)) => {
                            if let std::collections::btree_map::Entry::Vacant(e) = open_blocks.entry(index) {
                                let content_index = content.len();
                                content.push(PiAssistantContent::Text(PiTextContent {
                                    text: String::new(),
                                    text_signature: None,
                                }));
                                e.insert(BedrockOpenBlock {
                                        content_index,
                                        kind: BedrockOpenBlockKind::Text,
                                    });
                                // Converse never starts text blocks, so Pi opens
                                // them from the first text delta.
                                on_stream_event(AssistantStreamEvent::TextStart {
                                    content_index,
                                })?;
                            }
                            if let Some(open) = open_blocks.get(&index)
                                && matches!(&open.kind, BedrockOpenBlockKind::Text)
                                && let Some(PiAssistantContent::Text(block)) =
                                    content.get_mut(open.content_index)
                            {
                                block.text.push_str(fragment);
                                on_stream_event(AssistantStreamEvent::TextDelta {
                                    content_index: open.content_index,
                                    delta: fragment.to_owned(),
                                })?;
                            }
                            text.push_str(fragment);
                            on_text(fragment)?;
                        }
                        Some(ContentBlockDelta::ToolUse(delta)) => {
                            if let Some(partial) = tool_calls.get_mut(&index) {
                                partial.arguments.append(delta.input());
                            }
                            if let Some(open) = open_blocks.get(&index)
                                && matches!(&open.kind, BedrockOpenBlockKind::Tool)
                            {
                                on_stream_event(AssistantStreamEvent::ToolCallDelta {
                                    content_index: open.content_index,
                                    delta: delta.input().to_owned(),
                                })?;
                            }
                        }
                        // Pi retains text, signatures, and opaque encrypted reasoning bytes.
                        Some(ContentBlockDelta::ReasoningContent(reasoning)) => {
                            if let std::collections::btree_map::Entry::Vacant(e) = open_blocks.entry(index) {
                                let content_index = content.len();
                                content.push(PiAssistantContent::Thinking(PiThinkingContent {
                                    thinking: String::new(),
                                    thinking_signature: Some(String::new()),
                                    redacted: None,
                                }));
                                e.insert(BedrockOpenBlock {
                                        content_index,
                                        kind: BedrockOpenBlockKind::Thinking {
                                            redacted_content: Vec::new(),
                                        },
                                    });
                                on_stream_event(AssistantStreamEvent::ThinkingStart {
                                    content_index,
                                })?;
                            }
                            let reasoning_text = reasoning.as_text().ok().cloned();
                            let signature = reasoning.as_signature().ok().cloned();
                            let redacted_content = reasoning
                                .as_redacted_content()
                                .ok()
                                .map(|bytes| bytes.as_ref().to_vec());
                            if let Some(open) = open_blocks.get_mut(&index)
                                && let BedrockOpenBlockKind::Thinking {
                                    redacted_content: redacted_chunks,
                                } = &mut open.kind
                                && let Some(PiAssistantContent::Thinking(block)) =
                                    content.get_mut(open.content_index)
                            {
                                if let Some(reasoning_text) = reasoning_text {
                                    block.thinking.push_str(&reasoning_text);
                                    on_stream_event(AssistantStreamEvent::ThinkingDelta {
                                        content_index: open.content_index,
                                        delta: reasoning_text,
                                    })?;
                                }
                                if let Some(signature) = signature
                                    && block.redacted != Some(true)
                                {
                                    block
                                        .thinking_signature
                                        .get_or_insert_with(String::new)
                                        .push_str(&signature);
                                }
                                if let Some(redacted_content) = redacted_content
                                    && !redacted_content.is_empty()
                                {
                                    if block.redacted != Some(true) {
                                        block.redacted = Some(true);
                                        block.thinking_signature = Some(String::new());
                                        block.thinking.push_str(REDACTED_THINKING_PLACEHOLDER);
                                        on_stream_event(AssistantStreamEvent::ThinkingDelta {
                                            content_index: open.content_index,
                                            delta: REDACTED_THINKING_PLACEHOLDER.to_owned(),
                                        })?;
                                    }
                                    redacted_chunks.extend(redacted_content);
                                }
                            }
                        }
                        Some(ContentBlockDelta::Image(_)) => {}
                        // Pi's optional delta checks treat an empty delta event
                        // as a no-op, so keep consuming the stream.
                        None => {}
                        Some(_) => {}
                    }
                }
                ConverseStreamOutput::MessageStop(event) => {
                    let raw_reason = event.stop_reason().as_str();
                    raw_stop_reason = Some(raw_reason.to_owned());
                    let (mapped_reason, mapped_error) = map_stop_reason(Some(event.stop_reason()))?;
                    stop_reason = Some(mapped_reason.to_owned());
                    error_message = mapped_error;
                }
                ConverseStreamOutput::Metadata(event) => {
                    if let Some(raw_usage) = event.usage() {
                        usage = Some(bedrock_usage(raw_usage)?);
                    }
                }
                ConverseStreamOutput::ContentBlockStop(event) => {
                    if let Some(mut open) = open_blocks.remove(&event.content_block_index()) {
                        flush_bedrock_redacted_content(&mut open, &mut content);
                        match &open.kind {
                            BedrockOpenBlockKind::Text => {
                                let block_content = match content.get(open.content_index) {
                                    Some(PiAssistantContent::Text(block)) => block.text.clone(),
                                    _ => String::new(),
                                };
                                on_stream_event(AssistantStreamEvent::TextEnd {
                                    content_index: open.content_index,
                                    content: block_content,
                                })?;
                            }
                            BedrockOpenBlockKind::Thinking { .. } => {
                                let block_content = match content.get(open.content_index) {
                                    Some(PiAssistantContent::Thinking(block)) => {
                                        block.thinking.clone()
                                    }
                                    _ => String::new(),
                                };
                                on_stream_event(AssistantStreamEvent::ThinkingEnd {
                                    content_index: open.content_index,
                                    content: block_content,
                                })?;
                            }
                            BedrockOpenBlockKind::Tool => {
                                if let Some(partial) =
                                    tool_calls.get_mut(&event.content_block_index())
                                {
                                    partial.complete = true;
                                    on_stream_event(AssistantStreamEvent::ToolCallEnd {
                                        content_index: open.content_index,
                                        id: partial.id.clone(),
                                        name: partial.name.clone(),
                                        arguments: partial.arguments.partial(),
                                        arguments_error: None,
                                    })?;
                                }
                            }
                        }
                    }
                }
                // The TypeScript adapter only handles the event variants above and
                // silently skips unknown future variants.
                _ => {}
                }
            }
            Ok(())
        }
        .await;
        let mut stream_error = stream_result.err().map(|error| format!("{error:#}"));
        if options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
        {
            stop_reason = Some("aborted".to_owned());
            if stream_error.is_none() {
                stream_error = Some("Request was aborted".to_owned());
            }
        } else if stream_error.is_some() {
            stop_reason = Some("error".to_owned());
        }
        if stop_reason.is_none() {
            stop_reason = Some("error".to_owned());
            stream_error
                .get_or_insert_with(|| "Bedrock stream ended without a stop reason".to_owned());
        }
        if let Some(error) = stream_error {
            error_message = Some(error);
        }
        let normalized_stop_reason = stop_reason.unwrap_or_else(|| "error".to_owned());
        let diagnostics = if normalized_stop_reason == "error" {
            bedrock_failure_diagnostic(
                stream_error_code.as_deref(),
                stream_error_request_id
                    .as_deref()
                    .or(response_request_id.as_deref()),
            )
            .into_iter()
            .collect()
        } else {
            Vec::new()
        };
        for open in open_blocks.values_mut() {
            flush_bedrock_redacted_content(open, &mut content);
        }
        let tool_calls = tool_calls
            .into_iter()
            .map(|(block_index, partial)| {
                let tool_call = partial.finish()?;
                let content_index = tool_call_content_indices
                    .get(&block_index)
                    .copied()
                    .context("Bedrock tool content index is missing")?;
                let PiAssistantContent::ToolCall(content_call) = content
                    .get_mut(content_index)
                    .context("Bedrock tool content index is invalid")?
                else {
                    bail!("Bedrock tool content index does not refer to a tool call");
                };
                content_call.arguments = tool_call.input.as_object().cloned().unwrap_or_default();
                content_call.arguments_error = tool_call.arguments_error.clone();
                Ok(tool_call)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Completion {
            text,
            tool_calls,
            usage,
            cost_multiplier: None,
            stop_reason: Some(normalized_stop_reason),
            // Pi uses Bedrock's request ID only in failure diagnostics; the
            // ConverseStream response does not expose a model response ID.
            response_id: None,
            content,
            raw_stop_reason,
            error_message,
            diagnostics,
            ..Completion::default()
        })
    }

    async fn client(&self) -> Result<&Client> {
        let default_options = ProviderRequestOptions::default();
        self.client
            .get_or_try_init(|| async { build_client(self, &default_options).await })
            .await
    }
}

/// The AWS SDK's default HTTPS client is built on aws-lc, a second rustls backend with a C build.
/// vanora links ring as its only provider, so Bedrock and the credential chain (SSO, STS, IMDS)
/// use a ring-based client instead.
fn ring_https_client() -> aws_smithy_runtime_api::client::http::SharedHttpClient {
    use aws_smithy_http_client::tls::{Provider, rustls_provider::CryptoMode};
    aws_smithy_http_client::Builder::new()
        .tls_provider(Provider::Rustls(CryptoMode::Ring))
        .build_https()
}

async fn build_client(
    provider: &BedrockProvider,
    options: &ProviderRequestOptions,
) -> Result<Client> {
    let selected_profile = nonempty(options.profile.as_deref())
        .or_else(|| explicit_provider_env_value(options, "AWS_PROFILE"))
        .or_else(|| nonempty(provider.profile.as_deref()));
    // Pi lets an explicitly selected/scoped profile win over ambient keys, but
    // when AWS_PROFILE comes only from the process environment, explicit
    // AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY still take precedence. Preserve
    // the distinction instead of treating every profile source as explicit.
    let configured_profile = selected_profile.clone().or_else(|| read_env("AWS_PROFILE"));
    let has_ambient_profile = provider_env_value(options, "AWS_PROFILE").is_some();
    let (endpoint, region) = resolve_endpoint_and_region(provider, has_ambient_profile, options);

    let http_client = ring_https_client();
    let mut config_loader =
        aws_config::defaults(BehaviorVersion::latest()).http_client(http_client.clone());
    if let Some(profile) = configured_profile.as_deref() {
        config_loader = config_loader.profile_name(profile);
    }
    if let Some(region) = region {
        config_loader = config_loader.region(Region::new(region));
    }
    let shared_config = config_loader.load().await;
    let mut config = aws_sdk_bedrockruntime::config::Builder::from(&shared_config);
    if let Some(endpoint) = endpoint {
        config = config.endpoint_url(endpoint);
    }

    let skip_auth = provider_env_value(options, "AWS_BEDROCK_SKIP_AUTH").as_deref() == Some("1");
    if skip_auth {
        let credentials = Credentials::new(
            "dummy-access-key",
            "dummy-secret-key",
            None,
            None,
            "AWS_BEDROCK_SKIP_AUTH",
        );
        config = config.credentials_provider(SharedCredentialsProvider::new(credentials));
    } else if let Some(profile) = selected_profile {
        // AWS SDK's default Rust chain checks environment credentials before
        // the profile provider. Pi's explicit profile selection takes priority
        // over ambient AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY values.
        // A standalone provider gets no HTTP client or region from the shared config. SSO and
        // assume-role profiles need the client, and assume-role also calls STS in the region.
        let credentials = aws_config::profile::ProfileFileCredentialsProvider::builder()
            .configure(
                &aws_config::provider_config::ProviderConfig::without_region()
                    .with_region(shared_config.region().cloned())
                    .with_http_client(http_client.clone()),
            )
            .profile_name(profile)
            .build();
        config = config.credentials_provider(SharedCredentialsProvider::new(credentials));
    } else if let Some((access_key_id, secret_access_key, session_token)) =
        configured_bedrock_credentials(options)
    {
        let credentials = Credentials::new(
            access_key_id,
            secret_access_key,
            session_token,
            None,
            "provider request environment",
        );
        config = config.credentials_provider(SharedCredentialsProvider::new(credentials));
    }
    if !skip_auth {
        let token = options
            .bearer_token
            .as_ref()
            .map(|key| key.expose_secret())
            .and_then(|key| nonempty(Some(key)))
            .or_else(|| {
                options
                    .api_key
                    .as_ref()
                    .map(|key| key.expose_secret())
                    .and_then(|key| nonempty(Some(key)))
            })
            .or_else(|| {
                provider
                    .api_key
                    .as_deref()
                    .and_then(|key| nonempty(Some(key)))
            })
            .or_else(|| provider_env_value(options, "AWS_BEARER_TOKEN_BEDROCK"));
        if let Some(token) = token {
            config = config
                .bearer_token(Token::new(token, None))
                .auth_scheme_preference([AuthSchemeId::from("httpBearerAuth")]);
        }
    }

    Ok(Client::from_conf(config.build()))
}

fn resolve_endpoint_and_region(
    provider: &BedrockProvider,
    has_ambient_profile: bool,
    options: &ProviderRequestOptions,
) -> (Option<String>, Option<String>) {
    let model_region = region_from_model_arn(&provider.model);
    let configured_region = nonempty(options.region.as_deref())
        .or_else(|| explicit_provider_env_value(options, "AWS_REGION"))
        .or_else(|| explicit_provider_env_value(options, "AWS_DEFAULT_REGION"))
        .or_else(|| nonempty(provider.region.as_deref()))
        .or_else(|| read_env("AWS_REGION"))
        .or_else(|| read_env("AWS_DEFAULT_REGION"));
    let region = model_region.or_else(|| configured_region.clone());
    let endpoint_region = provider
        .endpoint
        .as_deref()
        .and_then(standard_endpoint_region);

    match provider.endpoint.as_deref() {
        Some(endpoint) if endpoint_region.is_none() => {
            // A custom/VPC endpoint should remain pinned even when a region or
            // profile is selected for signing and credential resolution.
            let region = region.or_else(|| {
                if has_ambient_profile {
                    None
                } else {
                    Some("us-east-1".to_owned())
                }
            });
            (Some(endpoint.to_owned()), region)
        }
        Some(endpoint) if configured_region.is_none() && !has_ambient_profile => {
            (Some(endpoint.to_owned()), region.or(endpoint_region))
        }
        Some(_) => (None, region),
        None => {
            let region = region.or_else(|| {
                if has_ambient_profile {
                    None
                } else {
                    Some("us-east-1".to_owned())
                }
            });
            (None, region)
        }
    }
}

fn configured_bedrock_credentials(
    options: &ProviderRequestOptions,
) -> Option<(String, String, Option<String>)> {
    let access_key_id = provider_env_value(options, "AWS_ACCESS_KEY_ID")?;
    let secret_access_key = provider_env_value(options, "AWS_SECRET_ACCESS_KEY")?;
    let session_token = provider_env_value(options, "AWS_SESSION_TOKEN");
    Some((access_key_id, secret_access_key, session_token))
}

fn region_from_model_arn(model: &str) -> Option<String> {
    let mut fields = model.split(':');
    if fields.next()? != "arn" {
        return None;
    }
    let partition = fields.next()?;
    if partition != "aws"
        && !partition.strip_prefix("aws-").is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
    {
        return None;
    }
    if fields.next()? != "bedrock" {
        return None;
    }
    let region = fields.next()?;
    if region.is_empty()
        || !region
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        || fields.next().is_none()
    {
        return None;
    }
    Some(region.to_owned())
}

fn standard_endpoint_region(endpoint: &str) -> Option<String> {
    let url = reqwest::Url::parse(endpoint).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let remainder = host
        .strip_prefix("bedrock-runtime.")
        .or_else(|| host.strip_prefix("bedrock-runtime-fips."))?;
    let region = remainder
        .strip_suffix(".amazonaws.com.cn")
        .or_else(|| remainder.strip_suffix(".amazonaws.com"))?;
    if region.is_empty() || region.contains('.') {
        return None;
    }
    Some(region.to_owned())
}

fn bedrock_messages(
    messages: &[Message],
    cache_prompt: bool,
    long_cache_ttl: bool,
    supports_images: bool,
    model: &str,
    is_claude_model: bool,
    supports_reasoning_replay: bool,
) -> Result<Vec<BedrockMessage>> {
    let replay_messages = transform_bedrock_transcript(messages);
    let messages = replay_messages.as_slice();
    let mut result = Vec::with_capacity(messages.len());
    let mut tool_call_ids = HashMap::<String, String>::new();
    let mut index = 0;
    while index < messages.len() {
        match &messages[index] {
            Message::Archived(_) => {
                index += 1;
            }
            Message::Developer { text, .. } => {
                result.push(
                    BedrockMessage::builder()
                        .role(ConversationRole::User)
                        .content(ContentBlock::Text(required_text(
                            &crate::runtime::model::developer_turn_text(text),
                        )))
                        .build()
                        .context("build Bedrock developer message")?,
                );
                index += 1;
            }
            Message::User(content)
            | Message::UserAt { text: content, .. }
            | Message::Notification { text: content, .. } => {
                result.push(
                    BedrockMessage::builder()
                        .role(ConversationRole::User)
                        .content(ContentBlock::Text(required_text(
                            &messages[index].text_for_provider(content),
                        )))
                        .build()
                        .context("build Bedrock user message")?,
                );
                index += 1;
            }
            Message::UserWithImages { text, images, .. } => {
                let text_block_count = if is_ecmascript_blank(text) { 0 } else { 1 };
                let mut content = Vec::with_capacity(images.len() + text_block_count);
                if !is_ecmascript_blank(text) {
                    content.push(ContentBlock::Text(text.clone()));
                }
                if supports_images {
                    for image in images {
                        let bytes = STANDARD
                            .decode(&image.data)
                            .context("decode base64 image for Bedrock")?;
                        let format = match image.mime_type.as_str() {
                            "image/gif" => ImageFormat::Gif,
                            "image/jpeg" | "image/jpg" => ImageFormat::Jpeg,
                            "image/png" => ImageFormat::Png,
                            "image/webp" => ImageFormat::Webp,
                            mime_type => bail!("Unknown image type: {mime_type}"),
                        };
                        let block = ImageBlock::builder()
                            .format(format)
                            .source(ImageSource::Bytes(Blob::new(bytes)))
                            .build()
                            .context("build Bedrock image block")?;
                        content.push(ContentBlock::Image(block));
                    }
                } else if !images.is_empty() {
                    content.push(ContentBlock::Text(NON_VISION_IMAGE_PLACEHOLDER.to_owned()));
                }
                if content.is_empty() {
                    // Pi turns an empty multimodal user message into a required
                    // text block instead of dropping the whole turn.
                    content.push(ContentBlock::Text(EMPTY_TEXT_PLACEHOLDER.to_owned()));
                }
                result.push(
                    BedrockMessage::builder()
                        .role(ConversationRole::User)
                        .set_content(Some(content))
                        .build()
                        .context("build Bedrock user image message")?,
                );
                index += 1;
            }
            Message::Assistant {
                text,
                tool_calls,
                replay,
                ..
            } => {
                let mut content = Vec::new();
                if let Some(replay) = replay {
                    let is_same_source = replay.provider == "amazon-bedrock"
                        && replay.api == "bedrock-converse-stream"
                        && replay.model == model;
                    for block in &replay.content {
                        match block {
                            PiAssistantContent::Text(block) => {
                                if !is_ecmascript_blank(&block.text) {
                                    content.push(ContentBlock::Text(block.text.clone()));
                                }
                            }
                            PiAssistantContent::Thinking(block)
                                if is_same_source && supports_reasoning_replay =>
                            {
                                if block.redacted == Some(true) {
                                    if let Some(payload) = block.thinking_signature.as_deref()
                                        && let Ok(bytes) = STANDARD.decode(payload)
                                        && !bytes.is_empty()
                                    {
                                        content.push(ContentBlock::ReasoningContent(
                                            ReasoningContentBlock::RedactedContent(Blob::new(
                                                bytes,
                                            )),
                                        ));
                                    }
                                    continue;
                                }
                                if is_ecmascript_blank(&block.thinking) {
                                    continue;
                                }
                                let signature = block
                                    .thinking_signature
                                    .as_deref()
                                    .filter(|signature| !is_ecmascript_blank(signature));
                                if is_claude_model && signature.is_some() {
                                    let reasoning = ReasoningTextBlock::builder()
                                        .text(block.thinking.clone())
                                        .set_signature(signature.map(str::to_owned))
                                        .build()
                                        .context("build Bedrock reasoning text")?;
                                    content.push(ContentBlock::ReasoningContent(
                                        ReasoningContentBlock::ReasoningText(reasoning),
                                    ));
                                } else if is_claude_model {
                                    // Pi falls back to plain text when Claude reasoning lacks
                                    // the signature required to replay it.
                                    content.push(ContentBlock::Text(block.thinking.clone()));
                                } else {
                                    let reasoning = ReasoningTextBlock::builder()
                                        .text(block.thinking.clone())
                                        .build()
                                        .context("build Bedrock reasoning text")?;
                                    content.push(ContentBlock::ReasoningContent(
                                        ReasoningContentBlock::ReasoningText(reasoning),
                                    ));
                                }
                            }
                            PiAssistantContent::Thinking(_) => {
                                // Pi drops foreign internal reasoning before provider serialization.
                                // Some models also reject their own when it is sent back.
                            }
                            PiAssistantContent::ToolCall(call) => {
                                let tool_call_id = if is_same_source {
                                    call.id.clone()
                                } else {
                                    normalize_tool_call_id(&call.id)
                                };
                                tool_call_ids.insert(call.id.clone(), tool_call_id.clone());
                                let input = value_to_document(sanitize_bedrock_tool_input(
                                    Value::Object(call.arguments.clone()),
                                ));
                                let tool_use = ToolUseBlock::builder()
                                    .tool_use_id(tool_call_id)
                                    .name(&call.name)
                                    .input(input)
                                    .build()
                                    .context("build Bedrock tool call")?;
                                content.push(ContentBlock::ToolUse(tool_use));
                            }
                        }
                    }
                } else {
                    if !is_ecmascript_blank(text) {
                        content.push(ContentBlock::Text(text.clone()));
                    }
                    for call in tool_calls {
                        let tool_call_id = normalize_tool_call_id(&call.id);
                        tool_call_ids.insert(call.id.clone(), tool_call_id.clone());
                        let input =
                            value_to_document(sanitize_bedrock_tool_input(call.input.clone()));
                        let tool_use = ToolUseBlock::builder()
                            .tool_use_id(tool_call_id)
                            .name(&call.name)
                            .input(input)
                            .build()
                            .context("build Bedrock tool call")?;
                        content.push(ContentBlock::ToolUse(tool_use));
                    }
                }
                if !content.is_empty() {
                    result.push(
                        BedrockMessage::builder()
                            .role(ConversationRole::Assistant)
                            .set_content(Some(content))
                            .build()
                            .context("build Bedrock assistant message")?,
                    );
                }
                index += 1;
            }
            Message::ToolResult { .. } => {
                let mut content = Vec::new();
                let mut error_images = Vec::new();
                while let Some(Message::ToolResult {
                    id,
                    content: output,
                    is_error,
                    replay,
                    ..
                }) = messages.get(index)
                {
                    let tool_call_id = tool_call_ids.get(id).cloned().unwrap_or_else(|| id.clone());
                    let replay_content = replay
                        .as_ref()
                        .map(|message| message.content.as_slice())
                        .unwrap_or(&[]);
                    let fallback_content;
                    let source_content = if replay.is_some() {
                        replay_content
                    } else {
                        fallback_content = vec![PiInputContent::Text(PiTextContent {
                            text: output.clone(),
                            text_signature: None,
                        })];
                        fallback_content.as_slice()
                    };
                    let adapted_content = if supports_images {
                        source_content.to_vec()
                    } else {
                        replace_tool_result_images(
                            source_content,
                            "(tool image omitted: model does not support images)",
                        )
                    };
                    let has_error_images = is_claude_model
                        && *is_error
                        && adapted_content
                            .iter()
                            .any(|block| matches!(block, PiInputContent::Image(_)));
                    let result_content = if has_error_images {
                        let text_content = replace_tool_result_images(
                            &adapted_content,
                            "(image attached after the tool results)",
                        );
                        if let Some(replay) = replay.as_ref() {
                            error_images.push(ContentBlock::Text(format!(
                                "Images from the error result of tool call {} ({}):",
                                tool_call_id, replay.tool_name
                            )));
                        }
                        for block in &adapted_content {
                            if let PiInputContent::Image(image) = block {
                                error_images.push(ContentBlock::Image(bedrock_image_block(image)?));
                            }
                        }
                        text_content
                    } else {
                        adapted_content
                    };
                    let block = ToolResultBlock::builder()
                        .tool_use_id(tool_call_id)
                        .set_content(Some(bedrock_tool_result_content(&result_content)?))
                        .status(if *is_error {
                            ToolResultStatus::Error
                        } else {
                            ToolResultStatus::Success
                        })
                        .build()
                        .context("build Bedrock tool result")?;
                    content.push(ContentBlock::ToolResult(block));
                    index += 1;
                }
                content.extend(error_images);
                result.push(
                    BedrockMessage::builder()
                        .role(ConversationRole::User)
                        .set_content(Some(content))
                        .build()
                        .context("build Bedrock tool result message")?,
                );
            }
        }
    }
    if cache_prompt
        && let Some(last_message) = result.last_mut()
        && matches!(last_message.role(), ConversationRole::User)
    {
        last_message
            .content
            .push(ContentBlock::CachePoint(cache_point(long_cache_ttl)?));
    }
    Ok(result)
}

fn replace_tool_result_images(
    content: &[PiInputContent],
    placeholder: &str,
) -> Vec<PiInputContent> {
    let mut result = Vec::new();
    let mut previous_was_placeholder = false;
    for block in content {
        match block {
            PiInputContent::Image(_) => {
                if !previous_was_placeholder {
                    result.push(PiInputContent::Text(PiTextContent {
                        text: placeholder.to_owned(),
                        text_signature: None,
                    }));
                }
                previous_was_placeholder = true;
            }
            PiInputContent::Text(text) => {
                previous_was_placeholder = text.text == placeholder;
                result.push(block.clone());
            }
        }
    }
    result
}

fn bedrock_tool_result_content(content: &[PiInputContent]) -> Result<Vec<ToolResultContentBlock>> {
    let mut result = Vec::new();
    for block in content {
        match block {
            PiInputContent::Text(text) if !is_ecmascript_blank(&text.text) => {
                result.push(ToolResultContentBlock::Text(text.text.clone()));
            }
            PiInputContent::Text(_) => {}
            PiInputContent::Image(image) => {
                result.push(ToolResultContentBlock::Image(bedrock_image_block(image)?));
            }
        }
    }
    if result.is_empty() {
        result.push(ToolResultContentBlock::Text(
            EMPTY_TEXT_PLACEHOLDER.to_owned(),
        ));
    }
    Ok(result)
}

fn bedrock_image_block(image: &PiImageContent) -> Result<ImageBlock> {
    let bytes = STANDARD
        .decode(&image.data)
        .context("decode base64 image for Bedrock")?;
    let format = match image.mime_type.as_str() {
        "image/gif" => ImageFormat::Gif,
        "image/jpeg" | "image/jpg" => ImageFormat::Jpeg,
        "image/png" => ImageFormat::Png,
        "image/webp" => ImageFormat::Webp,
        mime_type => bail!("Unknown image type: {mime_type}"),
    };
    ImageBlock::builder()
        .format(format)
        .source(ImageSource::Bytes(Blob::new(bytes)))
        .build()
        .context("build Bedrock tool result image block")
}

/// Match Pi's transcript replay rules before lowering the conversation to Bedrock's
/// stricter assistant/tool-result message sequence.
fn transform_bedrock_transcript(messages: &[Message]) -> Vec<Message> {
    let mut transformed = Vec::with_capacity(messages.len());
    let mut pending_tool_calls = Vec::<ToolCall>::new();
    let mut existing_tool_result_ids = BTreeSet::<String>::new();
    let mut dropped_tool_call_ids = BTreeSet::<String>::new();
    let mut after_dropped_assistant = false;

    for message in messages {
        match message {
            Message::Assistant {
                tool_calls,
                stop_reason,
                replay,
                ..
            } => {
                close_pending_tool_calls(
                    &mut transformed,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                if stop_reason
                    .as_deref()
                    .is_some_and(|reason| matches!(reason, "error" | "aborted"))
                {
                    for call in tool_calls {
                        dropped_tool_call_ids.insert(call.id.clone());
                        dropped_tool_call_ids.insert(normalize_tool_call_id(&call.id));
                    }
                    if let Some(replay) = replay {
                        for block in &replay.content {
                            if let PiAssistantContent::ToolCall(call) = block {
                                dropped_tool_call_ids.insert(call.id.clone());
                                dropped_tool_call_ids.insert(normalize_tool_call_id(&call.id));
                            }
                        }
                    }
                    after_dropped_assistant = true;
                    continue;
                }
                after_dropped_assistant = false;
                for call in tool_calls {
                    dropped_tool_call_ids.remove(call.id.as_str());
                    dropped_tool_call_ids.remove(normalize_tool_call_id(&call.id).as_str());
                }
                if let Some(replay) = replay {
                    for block in &replay.content {
                        if let PiAssistantContent::ToolCall(call) = block {
                            dropped_tool_call_ids.remove(call.id.as_str());
                            dropped_tool_call_ids.remove(normalize_tool_call_id(&call.id).as_str());
                        }
                    }
                }
                if !tool_calls.is_empty() {
                    pending_tool_calls.clone_from(tool_calls);
                    existing_tool_result_ids.clear();
                }
                transformed.push(message.clone());
            }
            Message::ToolResult { id, .. } => {
                let normalized = normalize_tool_call_id(id);
                if (after_dropped_assistant && pending_tool_calls.is_empty())
                    || dropped_tool_call_ids.contains(id.as_str())
                    || dropped_tool_call_ids.contains(normalized.as_str())
                {
                    continue;
                }
                // Tool calls are normalized before they're sent to Bedrock, so
                // match results against that same ID. A persisted result may
                // already carry the normalized ID while its assistant call
                // still carries the original provider ID.
                existing_tool_result_ids.insert(normalized);
                transformed.push(message.clone());
            }
            Message::User(_)
            | Message::UserAt { .. }
            | Message::UserWithImages { .. }
            | Message::Developer { .. }
            | Message::Notification { .. } => {
                close_pending_tool_calls(
                    &mut transformed,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                after_dropped_assistant = false;
                dropped_tool_call_ids.clear();
                transformed.push(message.clone());
            }
            Message::Archived(_) => {}
        }
    }

    close_pending_tool_calls(
        &mut transformed,
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
    );
    transformed
}

/// Add the error tool results Pi uses when a transcript ends or advances before
/// every call from its latest assistant turn has a corresponding result.
fn close_pending_tool_calls(
    output: &mut Vec<Message>,
    pending_tool_calls: &mut Vec<ToolCall>,
    existing_tool_result_ids: &mut BTreeSet<String>,
) {
    if pending_tool_calls.is_empty() {
        return;
    }

    for call in pending_tool_calls.iter() {
        if !existing_tool_result_ids.contains(&normalize_tool_call_id(&call.id)) {
            output.push(Message::ToolResult {
                id: call.id.clone(),
                content: "No result provided".to_owned(),
                is_error: true,
                replay: None,
            });
        }
    }
    pending_tool_calls.clear();
    existing_tool_result_ids.clear();
}

fn cache_point(long_ttl: bool) -> Result<CachePointBlock> {
    let mut builder = CachePointBlock::builder().r#type(CachePointType::Default);
    if long_ttl {
        builder = builder.ttl(CacheTtl::OneHour);
    }
    builder.build().context("build Bedrock prompt cache point")
}

fn supports_prompt_caching(
    model_id: &str,
    model: Option<&ModelRecord>,
    options: &ProviderRequestOptions,
) -> bool {
    let candidates =
        model_match_candidates(&[model_id, model.map_or("", |record| record.name.as_str())]);
    let has_claude_reference = candidates
        .iter()
        .any(|candidate| candidate.contains("claude"));
    if !has_claude_reference {
        return provider_env_value(options, "AWS_BEDROCK_FORCE_CACHE").as_deref() == Some("1");
    }

    candidates.iter().any(|candidate| {
        candidate.contains("fable-5")
            || candidate.contains("opus-5")
            || candidate.contains("sonnet-5")
            || candidate.contains("haiku-5")
            || candidate.contains("-4-")
            || candidate.contains("claude-3-7-sonnet")
            || candidate.contains("claude-3-5-haiku")
    })
}

fn build_tool_config(
    tools: &[ToolSpec],
    tool_choice: Option<&ToolChoice>,
    supports_strict_mode: bool,
    disable_preferred_strict_tools: bool,
) -> Result<(Option<ToolConfiguration>, bool)> {
    if tools.is_empty() || tool_choice == Some(&ToolChoice::None) {
        return Ok((None, false));
    }
    let mut config = ToolConfiguration::builder();
    let mut has_preferred_strict_tools = false;
    for tool in tools {
        let (schema, strict, is_preferred) = match tool.constrained_sampling.as_ref() {
            Some(ConstrainedSampling::JsonSchema { strict }) => {
                let is_preferred = matches!(strict, StrictSampling::Prefer);
                if !supports_strict_mode {
                    if matches!(strict, StrictSampling::Require) {
                        bail!(
                            "Tool \"{}\" requires JSON-schema constrained sampling, but strict tools are unsupported.",
                            tool.name
                        );
                    }
                    (tool.input_schema.clone(), false, false)
                } else if disable_preferred_strict_tools && is_preferred {
                    (tool.input_schema.clone(), false, false)
                } else {
                    match make_strict_json_schema(&tool.input_schema) {
                        Ok(schema) => (schema, true, is_preferred),
                        Err(_) if is_preferred => (tool.input_schema.clone(), false, false),
                        Err(error) => bail!(
                            "Tool \"{}\" requires JSON-schema constrained sampling, but {}.",
                            tool.name,
                            error
                        ),
                    }
                }
            }
            Some(ConstrainedSampling::Grammar { .. }) => {
                // Bedrock does not expose OpenAI's custom grammar tool format.
                (tool.input_schema.clone(), false, false)
            }
            None => (tool.input_schema.clone(), false, false),
        };
        has_preferred_strict_tools |= strict && is_preferred;
        let mut specification_builder = ToolSpecification::builder()
            .name(tool.name.clone())
            .description(tool.description.clone())
            .input_schema(ToolInputSchema::Json(value_to_document(schema)));
        if strict {
            specification_builder = specification_builder.strict(true);
        }
        let specification = specification_builder
            .build()
            .with_context(|| format!("build Bedrock tool {}", tool.name))?;
        config = config.tools(Tool::ToolSpec(specification));
    }
    if let Some(choice) = tool_choice {
        let bedrock_choice = match choice {
            ToolChoice::Auto => BedrockToolChoice::Auto(AutoToolChoice::builder().build()),
            ToolChoice::None => unreachable!("none tool choice returned before building tools"),
            ToolChoice::Any | ToolChoice::Required => {
                BedrockToolChoice::Any(AnyToolChoice::builder().build())
            }
            ToolChoice::Function { name } => BedrockToolChoice::Tool(
                SpecificToolChoice::builder()
                    .name(name)
                    .build()
                    .context("build Bedrock named tool choice")?,
            ),
        };
        config = config.tool_choice(bedrock_choice);
    }
    let config = config
        .build()
        .map(Some)
        .context("build Bedrock tool configuration")?;
    Ok((config, has_preferred_strict_tools))
}

fn is_strict_tool_limit_error(
    error: &aws_smithy_runtime_api::client::result::SdkError<
        aws_sdk_bedrockruntime::operation::converse_stream::ConverseStreamError,
        aws_smithy_runtime_api::client::orchestrator::HttpResponse,
    >,
) -> bool {
    let Some(service_error) = error.as_service_error() else {
        return false;
    };
    if !service_error.is_validation_exception() {
        return false;
    }
    let message = service_error.to_string();
    STRICT_TOOL_LIMIT_ERROR_MESSAGES
        .iter()
        .any(|fragment| message.contains(fragment))
}

fn request_headers(
    headers: Option<&crate::runtime::ProviderHeaders>,
    identity: Option<&ClientIdentity>,
) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();
    merged.insert("user-agent".to_owned(), bedrock_user_agent(identity));
    for (name, value) in headers.into_iter().flatten() {
        if let Some(value) = value {
            merged.insert(name.to_ascii_lowercase(), value.clone());
        }
    }
    merged
}

fn bedrock_user_agent(identity: Option<&ClientIdentity>) -> String {
    let version = identity
        .and_then(|identity| identity.version.as_deref())
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    match identity.and_then(|identity| identity.user_agent.as_ref()) {
        Some(UserAgentMode::Standard(crate::runtime::StandardUserAgent::Short)) => {
            "vanora".to_owned()
        }
        Some(UserAgentMode::Standard(crate::runtime::StandardUserAgent::Detailed)) | None => {
            format!("vanora/{version}")
        }
        Some(UserAgentMode::Custom { custom }) => custom.clone(),
    }
}

fn is_reserved_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("x-amz-") || matches!(name.as_str(), "authorization" | "host")
}

/// Failure while rewriting the outgoing Converse request.
///
/// The AWS SDK requires a concrete `std::error::Error` here; `anyhow::Error`
/// deliberately does not implement that trait.
#[derive(Debug)]
struct BedrockRequestMapError(String);

impl std::fmt::Display for BedrockRequestMapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BedrockRequestMapError {}

#[derive(Debug)]
struct BedrockResponseCapture(Arc<Mutex<Option<ProviderResponse>>>);

fn bedrock_response_request_id(response: &ProviderResponse) -> Option<String> {
    response
        .headers
        .iter()
        .find(|(name, _)| {
            name.eq_ignore_ascii_case("x-amzn-requestid")
                || name.eq_ignore_ascii_case("x-amzn-request-id")
                || name.eq_ignore_ascii_case("x-amz-request-id")
        })
        .and_then(|(_, value)| normalize_bedrock_diagnostic_value(value))
}

fn bedrock_stream_error_metadata(
    error: &aws_smithy_runtime_api::client::result::SdkError<
        aws_sdk_bedrockruntime::types::error::ConverseStreamOutputError,
        aws_smithy_types::event_stream::RawMessage,
    >,
) -> (Option<String>, Option<String>) {
    let Some(service_error) = error.as_service_error() else {
        return (None, None);
    };
    let metadata = service_error.meta();
    let code = metadata
        .code()
        .filter(|code| code.ends_with("Exception"))
        .and_then(normalize_bedrock_diagnostic_value);
    // aws-types stores a stream event's request ID in ErrorMetadata under this
    // public SDK metadata key; the HTTP response ID is the fallback below.
    let request_id = metadata
        .extra("aws_request_id")
        .and_then(normalize_bedrock_diagnostic_value);
    (code, request_id)
}

fn bedrock_failure_diagnostic(
    error_code: Option<&str>,
    request_id: Option<&str>,
) -> Option<PiAssistantMessageDiagnostic> {
    let mut details = Map::new();
    if let Some(error_code) = error_code.and_then(normalize_bedrock_diagnostic_value) {
        details.insert("errorCode".to_owned(), Value::String(error_code));
    }
    if let Some(request_id) = request_id.and_then(normalize_bedrock_diagnostic_value) {
        details.insert("requestId".to_owned(), Value::String(request_id));
    }
    if details.is_empty() {
        return None;
    }
    Some(PiAssistantMessageDiagnostic {
        r#type: "bedrock_response_failure".to_owned(),
        timestamp: bedrock_timestamp_ms(),
        error: None,
        details: Some(details),
    })
}

fn normalize_bedrock_diagnostic_value(value: &str) -> Option<String> {
    let value = value.trim_matches(is_ecmascript_whitespace);
    if value.is_empty() || value.encode_utf16().count() > 200 {
        None
    } else {
        Some(value.to_owned())
    }
}

fn bedrock_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

impl Intercept for BedrockResponseCapture {
    fn name(&self) -> &'static str {
        "vanora-bedrock-response-capture"
    }

    fn read_after_transmit(
        &self,
        context: &aws_smithy_runtime_api::client::interceptors::context::BeforeDeserializationInterceptorContextRef<'_>,
        _runtime_components: &RuntimeComponents,
        _cfg: &mut ConfigBag,
    ) -> std::result::Result<(), BoxError> {
        let raw_response = context.response();
        let metadata = ProviderResponse {
            status: raw_response.status().as_u16(),
            status_text: reqwest::StatusCode::from_u16(raw_response.status().as_u16())
                .ok()
                .and_then(|status| status.canonical_reason().map(str::to_owned)),
            headers: raw_response
                .headers()
                .iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
        };
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(metadata);
        Ok(())
    }
}

async fn invoke_response_hook(
    hook: &OnResponseHook,
    response: &ProviderResponse,
    model: &str,
) -> Result<()> {
    let context = ProviderCallContext {
        provider: "amazon-bedrock".to_owned(),
        api: "bedrock-converse-stream".to_owned(),
        model: model.to_owned(),
    };
    hook(response, &context).await
}

fn bedrock_call_context(model: &str) -> ProviderCallContext {
    ProviderCallContext {
        provider: "amazon-bedrock".to_owned(),
        api: "bedrock-converse-stream".to_owned(),
        model: model.to_owned(),
    }
}

fn bedrock_request_payload(
    model_id: &str,
    messages: &[BedrockMessage],
    system: &[SystemContentBlock],
    inference: &InferenceConfiguration,
    tool_config: Option<&ToolConfiguration>,
    additional_model_request_fields: Option<&Document>,
    request_metadata: Option<&BTreeMap<String, String>>,
) -> Result<Value> {
    let mut payload = serde_json::Map::new();
    payload.insert("modelId".to_owned(), Value::String(model_id.to_owned()));
    payload.insert(
        "messages".to_owned(),
        Value::Array(
            messages
                .iter()
                .map(bedrock_message_value)
                .collect::<Result<Vec<_>>>()?,
        ),
    );

    let mut inference_value = serde_json::Map::new();
    if let Some(max_tokens) = inference.max_tokens() {
        inference_value.insert("maxTokens".to_owned(), json!(max_tokens));
    }
    if let Some(temperature) = inference.temperature() {
        inference_value.insert("temperature".to_owned(), json!(temperature));
    }
    if let Some(top_p) = inference.top_p() {
        inference_value.insert("topP".to_owned(), json!(top_p));
    }
    if !inference.stop_sequences().is_empty() {
        inference_value.insert(
            "stopSequences".to_owned(),
            json!(inference.stop_sequences()),
        );
    }
    payload.insert("inferenceConfig".to_owned(), Value::Object(inference_value));

    if !system.is_empty() {
        payload.insert(
            "system".to_owned(),
            Value::Array(
                system
                    .iter()
                    .map(bedrock_system_content_value)
                    .collect::<Result<Vec<_>>>()?,
            ),
        );
    }
    if let Some(tool_config) = tool_config {
        payload.insert(
            "toolConfig".to_owned(),
            bedrock_tool_config_value(tool_config)?,
        );
    }
    if let Some(fields) = additional_model_request_fields {
        payload.insert(
            "additionalModelRequestFields".to_owned(),
            document_to_value(fields),
        );
    }
    if let Some(metadata) = request_metadata {
        payload.insert("requestMetadata".to_owned(), json!(metadata));
    }

    Ok(Value::Object(payload))
}

fn bedrock_request_metadata(options: &ProviderRequestOptions) -> Option<BTreeMap<String, String>> {
    options
        .request_metadata
        .as_ref()
        .filter(|metadata| !metadata.is_empty())
        .cloned()
}

fn bedrock_message_value(message: &BedrockMessage) -> Result<Value> {
    Ok(json!({
        "role": message.role().as_str(),
        "content": message.content().iter().map(bedrock_content_block_value).collect::<Result<Vec<_>>>()?,
    }))
}

fn bedrock_content_block_value(block: &ContentBlock) -> Result<Value> {
    Ok(match block {
        ContentBlock::Text(text) => json!({"text": text}),
        ContentBlock::Image(image) => json!({"image": bedrock_image_block_value(image)?}),
        ContentBlock::ToolUse(tool_use) => json!({
            "toolUse": {
                "toolUseId": tool_use.tool_use_id(),
                "name": tool_use.name(),
                "input": document_to_value(tool_use.input()),
            }
        }),
        ContentBlock::ToolResult(tool_result) => {
            let content = tool_result
                .content()
                .iter()
                .map(|block| match block {
                    ToolResultContentBlock::Text(text) => Ok(json!({"text": text})),
                    ToolResultContentBlock::Json(value) => {
                        Ok(json!({"json": document_to_value(value)}))
                    }
                    ToolResultContentBlock::Image(image) => {
                        Ok(json!({"image": bedrock_image_block_value(image)?}))
                    }
                    _ => bail!("Bedrock on_payload cannot serialize this tool-result block"),
                })
                .collect::<Result<Vec<_>>>()?;
            let mut value = json!({
                "toolUseId": tool_result.tool_use_id(),
                "content": content,
            });
            if let Some(status) = tool_result.status() {
                value["status"] = json!(status.as_str());
            }
            if let Some(block_type) = tool_result.r#type() {
                value["type"] = json!(block_type);
            }
            json!({"toolResult": value})
        }
        ContentBlock::CachePoint(cache_point) => {
            json!({"cachePoint": bedrock_cache_point_value(cache_point)})
        }
        _ => bail!("Bedrock on_payload cannot serialize this content block"),
    })
}

fn bedrock_system_content_value(block: &SystemContentBlock) -> Result<Value> {
    Ok(match block {
        SystemContentBlock::Text(text) => json!({"text": text}),
        SystemContentBlock::CachePoint(cache_point) => {
            json!({"cachePoint": bedrock_cache_point_value(cache_point)})
        }
        _ => bail!("Bedrock on_payload cannot serialize this system content block"),
    })
}

fn bedrock_cache_point_value(cache_point: &CachePointBlock) -> Value {
    let mut value = json!({"type": cache_point.r#type().as_str()});
    if let Some(ttl) = cache_point.ttl() {
        value["ttl"] = json!(ttl.as_str());
    }
    value
}

fn bedrock_image_block_value(image: &ImageBlock) -> Result<Value> {
    let source = image
        .source()
        .context("Bedrock image block is missing its source")?;
    let source = match source {
        ImageSource::Bytes(bytes) => json!({"bytes": STANDARD.encode(bytes.as_ref())}),
        _ => bail!("Bedrock on_payload cannot serialize this image source"),
    };
    Ok(json!({
        "format": image.format().as_str(),
        "source": source,
    }))
}

fn bedrock_tool_config_value(config: &ToolConfiguration) -> Result<Value> {
    let tools = config
        .tools()
        .iter()
        .map(|tool| match tool {
            Tool::ToolSpec(specification) => {
                let input_schema = match specification.input_schema() {
                    Some(ToolInputSchema::Json(schema)) => document_to_value(schema),
                    Some(_) => bail!("Bedrock on_payload cannot serialize this tool input schema"),
                    None => Value::Null,
                };
                let mut spec =
                    json!({"name": specification.name(), "inputSchema": {"json": input_schema}});
                if let Some(description) = specification.description() {
                    spec["description"] = json!(description);
                }
                if let Some(strict) = specification.strict() {
                    spec["strict"] = json!(strict);
                }
                Ok(json!({"toolSpec": spec}))
            }
            Tool::CachePoint(cache_point) => {
                Ok(json!({"cachePoint": bedrock_cache_point_value(cache_point)}))
            }
            _ => bail!("Bedrock on_payload cannot serialize this tool kind"),
        })
        .collect::<Result<Vec<_>>>()?;

    let mut value = json!({"tools": tools});
    if let Some(choice) = config.tool_choice() {
        value["toolChoice"] = match choice {
            BedrockToolChoice::Auto(_) => json!({"auto": {}}),
            BedrockToolChoice::Any(_) => json!({"any": {}}),
            BedrockToolChoice::Tool(tool) => json!({"tool": {"name": tool.name()}}),
            _ => bail!("Bedrock on_payload cannot serialize this tool choice"),
        };
    }
    Ok(value)
}

fn document_to_value(document: &Document) -> Value {
    match document {
        Document::Null => Value::Null,
        Document::Bool(value) => Value::Bool(*value),
        Document::Number(Number::PosInt(value)) => json!(value),
        Document::Number(Number::NegInt(value)) => json!(value),
        Document::Number(Number::Float(value)) => json!(value),
        Document::String(value) => Value::String(value.clone()),
        Document::Array(values) => Value::Array(values.iter().map(document_to_value).collect()),
        Document::Object(values) => Value::Object(
            values
                .iter()
                .map(|(key, value)| (key.clone(), document_to_value(value)))
                .collect(),
        ),
    }
}

fn is_converse_stream_body_field(name: &str) -> bool {
    matches!(
        name,
        "additionalModelRequestFields"
            | "additionalModelResponseFieldPaths"
            | "guardrailConfig"
            | "inferenceConfig"
            | "messages"
            | "outputConfig"
            | "performanceConfig"
            | "promptVariables"
            | "requestMetadata"
            | "serviceTier"
            | "system"
            | "toolConfig"
    )
}

fn rewrite_bedrock_model_path(request: &mut HttpRequest, model_id: &str) -> Result<()> {
    let uri = request.uri();
    let model_marker = "/model/";
    let model_start = uri
        .find(model_marker)
        .context("Bedrock request URI did not contain its model path")?
        + model_marker.len();
    let suffix_start = uri[model_start..]
        .find("/converse-stream")
        .map(|offset| model_start + offset)
        .context("Bedrock request URI did not end in converse-stream")?;
    let escaped_model_id = encode_bedrock_path_label(model_id);
    let uri = format!(
        "{}{}{}",
        &uri[..model_start],
        escaped_model_id,
        &uri[suffix_start..]
    );
    request
        .set_uri(uri)
        .map_err(anyhow::Error::from)
        .context("update Bedrock request model path")
}

fn encode_bedrock_path_label(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn bedrock_stream_event_value(event: &ConverseStreamOutput) -> Value {
    match event {
        ConverseStreamOutput::MessageStart(event) => {
            json!({"messageStart": {"role": event.role().as_str()}})
        }
        ConverseStreamOutput::ContentBlockStart(event) => {
            let start = event.start().map(|start| match start {
                ContentBlockStart::ToolUse(tool_use) => {
                    let mut value = json!({
                        "toolUseId": tool_use.tool_use_id(),
                        "name": tool_use.name(),
                    });
                    if let Some(kind) = tool_use.r#type() {
                        value["type"] = json!(kind.as_str());
                    }
                    json!({"toolUse": value})
                }
                ContentBlockStart::Image(image) => {
                    json!({"image": {"format": image.format().as_str()}})
                }
                ContentBlockStart::ToolResult(tool_result) => {
                    let mut value = json!({"toolUseId": tool_result.tool_use_id()});
                    if let Some(kind) = tool_result.r#type() {
                        value["type"] = json!(kind);
                    }
                    if let Some(status) = tool_result.status() {
                        value["status"] = json!(status.as_str());
                    }
                    json!({"toolResult": value})
                }
                _ => json!({}),
            });
            json!({
                "contentBlockStart": {
                    "contentBlockIndex": event.content_block_index(),
                    "start": start,
                }
            })
        }
        ConverseStreamOutput::ContentBlockDelta(event) => {
            let delta = event.delta().map(|delta| match delta {
                ContentBlockDelta::Text(text) => json!({"text": text}),
                ContentBlockDelta::ToolUse(tool_use) => {
                    json!({"toolUse": {"input": tool_use.input()}})
                }
                ContentBlockDelta::ReasoningContent(reasoning) => {
                    if let Ok(text) = reasoning.as_text() {
                        json!({"reasoningContent": {"text": text}})
                    } else if let Ok(signature) = reasoning.as_signature() {
                        json!({"reasoningContent": {"signature": signature}})
                    } else if let Ok(redacted) = reasoning.as_redacted_content() {
                        json!({"reasoningContent": {"redactedContent": STANDARD.encode(redacted.as_ref())}})
                    } else {
                        json!({"reasoningContent": {}})
                    }
                }
                ContentBlockDelta::Image(image) => {
                    let source = image.source().and_then(|source| {
                        source
                            .as_bytes()
                            .ok()
                            .map(|bytes| json!({"bytes": STANDARD.encode(bytes.as_ref())}))
                    });
                    json!({"image": {"source": source}})
                }
                ContentBlockDelta::ToolResult(results) => json!({
                    "toolResult": results.iter().map(|delta| match delta {
                        aws_sdk_bedrockruntime::types::ToolResultBlockDelta::Text(text) => json!({"text": text}),
                        aws_sdk_bedrockruntime::types::ToolResultBlockDelta::Json(value) => json!({"json": document_to_value(value)}),
                        _ => json!({}),
                    }).collect::<Vec<_>>()
                }),
                _ => json!({}),
            });
            json!({
                "contentBlockDelta": {
                    "contentBlockIndex": event.content_block_index(),
                    "delta": delta,
                }
            })
        }
        ConverseStreamOutput::ContentBlockStop(event) => {
            json!({"contentBlockStop": {"contentBlockIndex": event.content_block_index()}})
        }
        ConverseStreamOutput::MessageStop(event) => {
            let mut value = json!({"stopReason": event.stop_reason().as_str()});
            if let Some(fields) = event.additional_model_response_fields() {
                value["additionalModelResponseFields"] = document_to_value(fields);
            }
            json!({"messageStop": value})
        }
        ConverseStreamOutput::Metadata(event) => {
            let mut value = serde_json::Map::new();
            if let Some(usage) = event.usage() {
                let mut usage_value = json!({
                    "inputTokens": usage.input_tokens(),
                    "outputTokens": usage.output_tokens(),
                    "totalTokens": usage.total_tokens(),
                });
                if let Some(count) = usage.cache_read_input_tokens() {
                    usage_value["cacheReadInputTokens"] = json!(count);
                }
                if let Some(count) = usage.cache_write_input_tokens() {
                    usage_value["cacheWriteInputTokens"] = json!(count);
                }
                if !usage.cache_details().is_empty() {
                    usage_value["cacheDetails"] = json!(
                        usage
                            .cache_details()
                            .iter()
                            .map(|detail| json!({
                                "ttl": detail.ttl().as_str(),
                                "inputTokens": detail.input_tokens(),
                            }))
                            .collect::<Vec<_>>()
                    );
                }
                value.insert("usage".to_owned(), usage_value);
            }
            if let Some(metrics) = event.metrics() {
                value.insert(
                    "metrics".to_owned(),
                    json!({"latencyMs": metrics.latency_ms()}),
                );
            }
            if let Some(performance_config) = event.performance_config() {
                value.insert(
                    "performanceConfig".to_owned(),
                    json!({"latency": performance_config.latency().as_str()}),
                );
            }
            if let Some(service_tier) = event.service_tier() {
                value.insert(
                    "serviceTier".to_owned(),
                    json!({"type": service_tier.r#type().as_str()}),
                );
            }
            json!({"metadata": Value::Object(value)})
        }
        _ => json!({"unknown": true}),
    }
}

fn inference_configuration(
    options: &ProviderRequestOptions,
    max_tokens: Option<u64>,
) -> Result<InferenceConfiguration> {
    let max_tokens = max_tokens
        .map(|value| i32::try_from(value).context("Bedrock max_tokens exceeds the SDK's i32 limit"))
        .transpose()?;
    let temperature = options
        .temperature
        .map(|value| {
            if !value.is_finite() {
                bail!("Bedrock temperature must be a finite number");
            }
            let value = value as f32;
            if !value.is_finite() {
                bail!("Bedrock temperature is outside the supported numeric range");
            }
            Ok(value)
        })
        .transpose()?;

    Ok(InferenceConfiguration::builder()
        .set_max_tokens(max_tokens)
        .set_temperature(temperature)
        .build())
}

fn clamp_bedrock_max_tokens(max_tokens: u64, context_tokens: u64, context_window: u64) -> u64 {
    if context_window == 0 {
        return max_tokens.max(1);
    }

    let ratio_margin = context_tokens
        .saturating_mul(BEDROCK_CONTEXT_SAFETY_RATIO_PERCENT)
        .saturating_add(99)
        / 100;
    let margin = BEDROCK_CONTEXT_SAFETY_TOKENS.max(ratio_margin);
    let mut available = context_window
        .saturating_sub(context_tokens)
        .saturating_sub(margin);
    if available < BEDROCK_MIN_OUTPUT_WITH_RATIO_MARGIN {
        available = BEDROCK_MIN_OUTPUT_WITH_RATIO_MARGIN.min(
            context_window
                .saturating_sub(context_tokens)
                .saturating_sub(BEDROCK_CONTEXT_SAFETY_TOKENS),
        );
    }
    max_tokens.min(available.max(1))
}

/// A boolean provider-behavior override from a model's catalog metadata.
fn compat_flag(model: Option<&ModelRecord>, key: &str) -> Option<bool> {
    model
        .and_then(|record| record.compat.as_ref())
        .and_then(|compat| compat.get(key))
        .and_then(Value::as_bool)
}

/// The model family declared by catalog metadata, for renamed Bedrock models.
fn compat_bedrock_family(model: Option<&ModelRecord>) -> Option<&str> {
    model
        .and_then(|record| record.compat.as_ref())
        .and_then(|compat| compat.get("bedrockFamily"))
        .and_then(Value::as_str)
}

fn additional_model_request_fields(
    model_id: &str,
    model: Option<&ModelRecord>,
    options: &ProviderRequestOptions,
    thinking_adjustment: Option<&ClaudeThinkingAdjustment>,
) -> Result<Option<Document>> {
    let model_name = model.map(|record| record.name.as_str()).unwrap_or(model_id);
    let model_id_lower = model_id.to_ascii_lowercase();
    // Catalog metadata decides for renamed and custom models; the id and name
    // heuristics only cover bundled records that carry no metadata.
    let family = compat_bedrock_family(model);
    let is_claude = family.map_or_else(
        || is_anthropic_claude_model(model_id, model),
        |family| family == "claude",
    );
    let is_gpt_oss = family.map_or_else(
        || model_matches(model_id, model_name, "gpt-oss"),
        |family| family == "gpt-oss",
    );
    let is_gpt = family.map_or_else(
        || model_matches(model_id, model_name, "gpt-"),
        |family| family == "gpt",
    );
    let is_kimi_thinking_fixed = model_matches(model_id, model_name, "kimi-k2-thinking");
    let is_kimi = family.map_or_else(
        || {
            !is_kimi_thinking_fixed
                && (model_matches(model_id, model_name, "kimi-")
                    || model_id_lower.contains("moonshotai.kimi"))
        },
        |family| family == "kimi",
    );
    let is_glm = family.map_or_else(
        || model_matches(model_id, model_name, "glm-") || model_id_lower.contains("zai.glm"),
        |family| family == "glm",
    );
    let is_effort = compat_flag(model, "bedrockEffort");
    let is_kimi_effort = is_effort.unwrap_or_else(|| {
        is_kimi
            && (model_matches(model_id, model_name, "kimi-k3")
                || model_id_lower.contains("kimi-k3"))
    });
    let is_glm_effort =
        is_effort.unwrap_or_else(|| is_glm && model_matches(model_id, model_name, "glm-5-3"));
    let supports_reasoning = model
        .map(|record| record.capabilities.reasoning)
        .unwrap_or(is_claude || is_gpt_oss || is_gpt || is_kimi || is_glm);
    if !supports_reasoning {
        return Ok(None);
    }

    if is_kimi || is_glm {
        let Some(reasoning) = options.reasoning else {
            let omit_when_off = model
                .and_then(|record| record.thinking_level_map.as_ref())
                .and_then(|mapping| mapping.get("off"))
                .is_some_and(Option::is_none);
            if omit_when_off {
                return Ok(None);
            }
            return Ok(Some(value_to_document(
                json!({"thinking": {"type": "disabled"}}),
            )));
        };

        let mut fields = json!({"thinking": {"type": "enabled"}});
        if is_kimi_effort {
            fields["reasoning_effort"] = json!(map_bedrock_kimi_effort(model, reasoning));
        } else if is_glm_effort {
            fields["reasoning_effort"] = json!(map_bedrock_glm_effort(model, reasoning));
        }
        return Ok(Some(value_to_document(fields)));
    }

    let Some(reasoning) = options.reasoning else {
        return Ok(None);
    };

    let fields = if is_claude {
        let is_govcloud = is_govcloud_target(model_id, options);
        let display = if is_govcloud {
            None
        } else {
            Some(
                options
                    .thinking_display
                    .unwrap_or(BedrockThinkingDisplay::Summarized),
            )
        };
        if supports_adaptive_thinking(model_id, model_name, model) {
            let mut thinking = json!({"type": "adaptive"});
            if let Some(display) = display {
                thinking["display"] = json!(bedrock_thinking_display(display));
            }
            let use_block_binding =
                !is_govcloud && supports_thinking_block_binding(model_id, model_name, model);
            if use_block_binding {
                thinking["block_binding"] = json!({"prefix_mismatch_behavior": "drop_block"});
            }
            let mut fields = json!({
                "thinking": thinking,
                "output_config": {"effort": map_thinking_effort(model, reasoning, model_id)},
            });
            if use_block_binding {
                fields["anthropic_beta"] = json!([THINKING_BINDING_CONTROLS_BETA]);
            }
            fields
        } else {
            let level = match reasoning {
                ThinkingLevel::Xhigh | ThinkingLevel::Max => ThinkingLevel::High,
                ThinkingLevel::Persistent => ThinkingLevel::Medium,
                level => level,
            };
            let budget = thinking_adjustment
                .map(|adjustment| adjustment.budget_tokens)
                .unwrap_or_else(|| thinking_budget(level, options));
            let mut result = json!({
                "thinking": {
                    "type": "enabled",
                    "budget_tokens": budget,
                },
            });
            if let Some(display) = display {
                result["thinking"]["display"] = json!(bedrock_thinking_display(display));
            }
            if options.interleaved_thinking.unwrap_or(true) {
                result["anthropic_beta"] = json!(["interleaved-thinking-2025-05-14"]);
            }
            result
        }
    } else if is_gpt_oss {
        json!({"reasoning_effort": map_gpt_oss_effort(reasoning)})
    } else if is_gpt {
        json!({"reasoning": {"effort": map_gpt_effort(model, reasoning)}})
    } else {
        return Ok(None);
    };

    Ok(Some(value_to_document(fields)))
}

fn thinking_budget(level: ThinkingLevel, options: &ProviderRequestOptions) -> u32 {
    let custom = options
        .thinking_budgets
        .as_ref()
        .and_then(|budgets| match level {
            ThinkingLevel::Minimal => budgets.minimal,
            ThinkingLevel::Low => budgets.low,
            ThinkingLevel::Medium | ThinkingLevel::Persistent => budgets.medium,
            ThinkingLevel::High => budgets.high,
            ThinkingLevel::Xhigh | ThinkingLevel::Max => budgets.high,
        });
    custom.unwrap_or(match level {
        ThinkingLevel::Minimal => 1_024,
        ThinkingLevel::Low => 2_048,
        ThinkingLevel::Medium | ThinkingLevel::Persistent => 8_192,
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => 16_384,
    })
}

struct ClaudeThinkingAdjustment {
    max_tokens: u64,
    budget_tokens: u32,
}

/// Pi's simple Bedrock path expands an explicit output ceiling to make room for
/// Claude's thinking budget, bounded by the model's maximum. If the model cap
/// itself is no larger than the budget, reserve at least 1,024 answer tokens.
fn adjust_claude_thinking_budget(
    model_id: &str,
    model: Option<&ModelRecord>,
    options: &ProviderRequestOptions,
    base_max_tokens: Option<u64>,
    context_tokens: u64,
) -> Option<ClaudeThinkingAdjustment> {
    let reasoning = options.reasoning?;
    let model = model.filter(|model| is_anthropic_claude_model(model_id, Some(model)))?;
    let model_name = model.name.as_str();
    if supports_adaptive_thinking(model_id, model_name, Some(model)) {
        return None;
    }

    let model_max_tokens = model.max_output_tokens.max(1);
    let thinking_budget = thinking_budget(reasoning, options);
    let base_max_tokens = base_max_tokens.unwrap_or(model_max_tokens);
    let max_tokens = clamp_bedrock_max_tokens(
        base_max_tokens
            .saturating_add(u64::from(thinking_budget))
            .min(model_max_tokens),
        context_tokens,
        model.context_window,
    );
    let answer_room = max_tokens.saturating_sub(1024).min(u64::from(u32::MAX)) as u32;
    let budget_tokens = thinking_budget.min(answer_room);

    Some(ClaudeThinkingAdjustment {
        max_tokens,
        budget_tokens,
    })
}

fn map_thinking_effort(
    model: Option<&ModelRecord>,
    level: ThinkingLevel,
    model_id: &str,
) -> String {
    if level == ThinkingLevel::Xhigh && supports_native_xhigh_effort(model_id, model) {
        return "xhigh".to_owned();
    }
    if let Some(mapped) = model
        .and_then(|record| record.thinking_level_map.as_ref())
        .and_then(|mapping| mapping.get(thinking_level_name(level)))
        .and_then(Option::as_deref)
    {
        return mapped.to_owned();
    }
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low".to_owned(),
        ThinkingLevel::Medium | ThinkingLevel::Persistent => "medium".to_owned(),
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => "high".to_owned(),
    }
}

fn map_gpt_effort(model: Option<&ModelRecord>, level: ThinkingLevel) -> String {
    if let Some(mapped) = model
        .and_then(|record| record.thinking_level_map.as_ref())
        .and_then(|mapping| mapping.get(thinking_level_name(level)))
        .and_then(Option::as_deref)
    {
        return mapped.to_owned();
    }
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low".to_owned(),
        ThinkingLevel::Medium | ThinkingLevel::Persistent => "medium".to_owned(),
        ThinkingLevel::High => "high".to_owned(),
        ThinkingLevel::Xhigh => "xhigh".to_owned(),
        ThinkingLevel::Max => "max".to_owned(),
    }
}

fn map_gpt_oss_effort(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
        ThinkingLevel::Medium | ThinkingLevel::Persistent => "medium",
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => "high",
    }
}

fn map_bedrock_kimi_effort(model: Option<&ModelRecord>, level: ThinkingLevel) -> String {
    if let Some(mapped) = model
        .and_then(|record| record.thinking_level_map.as_ref())
        .and_then(|mapping| mapping.get(thinking_level_name(level)))
        .and_then(Option::as_deref)
    {
        return mapped.to_owned();
    }
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low".to_owned(),
        ThinkingLevel::Medium | ThinkingLevel::Persistent => "medium".to_owned(),
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => "high".to_owned(),
    }
}

fn map_bedrock_glm_effort(model: Option<&ModelRecord>, level: ThinkingLevel) -> String {
    if let Some(mapped) = model
        .and_then(|record| record.thinking_level_map.as_ref())
        .and_then(|mapping| mapping.get(thinking_level_name(level)))
        .and_then(Option::as_deref)
    {
        return mapped.to_owned();
    }
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low".to_owned(),
        ThinkingLevel::Medium
        | ThinkingLevel::Persistent
        | ThinkingLevel::High
        | ThinkingLevel::Xhigh => "high".to_owned(),
        ThinkingLevel::Max => "max".to_owned(),
    }
}

fn thinking_level_name(level: ThinkingLevel) -> &'static str {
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

fn model_matches(model_id: &str, model_name: &str, needle: &str) -> bool {
    model_match_candidates(&[model_id, model_name])
        .iter()
        .any(|candidate| candidate.contains(needle))
}

/// Match Pi's model candidate normalization: retain the original lower-case
/// value and collapse runs of whitespace and separators to one hyphen.
fn model_match_candidates(values: &[&str]) -> Vec<String> {
    values
        .iter()
        .filter(|value| !value.is_empty())
        .flat_map(|value| {
            let lower = value.to_lowercase();
            let mut normalized = String::with_capacity(lower.len());
            let mut previous_was_separator = false;
            for character in lower.chars() {
                if is_ecmascript_whitespace(character) || matches!(character, '_' | '.' | ':') {
                    if !previous_was_separator {
                        normalized.push('-');
                    }
                    previous_was_separator = true;
                } else {
                    normalized.push(character);
                    previous_was_separator = false;
                }
            }
            [lower, normalized]
        })
        .collect()
}

fn is_anthropic_claude_model(model_id: &str, model: Option<&ModelRecord>) -> bool {
    if let Some(family) = compat_bedrock_family(model) {
        return family == "claude";
    }
    let model_id = model_id.to_ascii_lowercase();
    model_id.contains("anthropic.claude")
        || model_id.contains("anthropic/claude")
        || model.is_some_and(|record| record.name.to_ascii_lowercase().contains("claude"))
}

fn supports_adaptive_thinking(
    model_id: &str,
    model_name: &str,
    model: Option<&ModelRecord>,
) -> bool {
    if let Some(supported) = compat_flag(model, "bedrockAdaptiveThinking") {
        return supported;
    }
    [
        "opus-4-6",
        "opus-4-7",
        "opus-4-8",
        "opus-5",
        "sonnet-4-6",
        "sonnet-5",
        "haiku-5",
        "fable-5",
    ]
    .iter()
    .any(|pattern| model_matches(model_id, model_name, pattern))
}

fn supports_thinking_block_binding(
    model_id: &str,
    model_name: &str,
    model: Option<&ModelRecord>,
) -> bool {
    if let Some(supported) = compat_flag(model, "bedrockThinkingBlockBinding") {
        return supported;
    }
    [
        "opus-4-7", "opus-4-8", "opus-5", "sonnet-5", "haiku-5", "fable-5",
    ]
    .iter()
    .any(|pattern| model_matches(model_id, model_name, pattern))
}

fn supports_native_xhigh_effort(model_id: &str, model: Option<&ModelRecord>) -> bool {
    if let Some(supported) = compat_flag(model, "bedrockNativeXhighEffort") {
        return supported;
    }
    let model_name = model.map_or("", |record| record.name.as_str());
    [
        "opus-4-7", "opus-4-8", "opus-5", "sonnet-5", "haiku-5", "fable-5",
    ]
    .iter()
    .any(|pattern| model_matches(model_id, model_name, pattern))
}

fn is_govcloud_target(model_id: &str, options: &ProviderRequestOptions) -> bool {
    let configured_region = nonempty(options.region.as_deref())
        .or_else(|| provider_env_value(options, "AWS_REGION"))
        .or_else(|| provider_env_value(options, "AWS_DEFAULT_REGION"));
    configured_region
        .as_deref()
        .is_some_and(|region| region.to_ascii_lowercase().starts_with("us-gov-"))
        || model_id.to_ascii_lowercase().starts_with("us-gov.")
        || model_id.to_ascii_lowercase().starts_with("arn:aws-us-gov:")
}

fn bedrock_thinking_display(display: BedrockThinkingDisplay) -> &'static str {
    match display {
        BedrockThinkingDisplay::Summarized => "summarized",
        BedrockThinkingDisplay::Omitted => "omitted",
    }
}

fn resolve_cache_retention(options: &ProviderRequestOptions) -> CacheRetention {
    options.cache_retention.unwrap_or_else(|| {
        if let Some(retention) = provider_env_value(options, "VANORA_CACHE_RETENTION") {
            return match retention.as_str() {
                "none" => CacheRetention::None,
                "long" => CacheRetention::Long,
                _ => CacheRetention::Short,
            };
        }

        if provider_env_value(options, "PI_CACHE_RETENTION").as_deref() == Some("long") {
            CacheRetention::Long
        } else {
            CacheRetention::Short
        }
    })
}

fn provider_env_value(options: &ProviderRequestOptions, name: &str) -> Option<String> {
    options
        .env
        .as_ref()
        .and_then(|values| values.get(name))
        .cloned()
        .and_then(|value| nonempty(Some(&value)))
        .or_else(|| read_env(name))
}

fn explicit_provider_env_value(options: &ProviderRequestOptions, name: &str) -> Option<String> {
    options
        .env
        .as_ref()
        .and_then(|values| values.get(name))
        .and_then(|value| nonempty(Some(value)))
}

fn value_to_document(value: Value) -> Document {
    match value {
        Value::Null => Document::Null,
        Value::Bool(value) => Document::Bool(value),
        Value::Number(value) => {
            let number = if let Some(value) = value.as_u64() {
                Number::PosInt(value)
            } else if let Some(value) = value.as_i64() {
                Number::NegInt(value)
            } else {
                Number::Float(value.as_f64().unwrap_or_default())
            };
            Document::Number(number)
        }
        Value::String(value) => Document::String(value),
        Value::Array(values) => {
            Document::Array(values.into_iter().map(value_to_document).collect())
        }
        Value::Object(values) => Document::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, value_to_document(value)))
                .collect(),
        ),
    }
}

/// Pi removes empty keys only from replayed tool-call input, not from schemas
/// or provider request fields that use the same Bedrock Document conversion.
fn sanitize_bedrock_tool_input(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(sanitize_bedrock_tool_input)
                .collect(),
        ),
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .filter(|(key, _)| !key.is_empty())
                .map(|(key, value)| (key, sanitize_bedrock_tool_input(value)))
                .collect(),
        ),
        value => value,
    }
}

fn required_text(content: &str) -> String {
    if is_ecmascript_blank(content) {
        EMPTY_TEXT_PLACEHOLDER.to_owned()
    } else {
        content.to_owned()
    }
}

fn is_ecmascript_blank(text: &str) -> bool {
    text.chars().all(is_ecmascript_whitespace)
}

fn normalize_tool_call_id(id: &str) -> String {
    id.encode_utf16()
        .take(64)
        .map(|unit| {
            let character = char::from_u32(u32::from(unit)).unwrap_or('_');
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn bedrock_usage(raw_usage: &TokenUsage) -> Result<ProviderUsage> {
    let reported_input_tokens = token_count(raw_usage.input_tokens(), "input token count")?;
    let output_tokens = token_count(raw_usage.output_tokens(), "output token count")?;
    let cache_read_tokens = optional_token_count(
        raw_usage.cache_read_input_tokens(),
        "cache-read token count",
    )?;
    let cache_write_tokens = optional_token_count(
        raw_usage.cache_write_input_tokens(),
        "cache-write token count",
    )?;
    let reported_total_tokens = token_count(raw_usage.total_tokens(), "total token count")?;
    let total_tokens = if reported_total_tokens == 0 {
        reported_input_tokens.saturating_add(output_tokens)
    } else {
        reported_total_tokens
    };
    // `cache_details()` collapses an absent breakdown into an empty slice, so
    // keep `None` for the unreported case.
    let cache_details = raw_usage.cache_details();
    let cache_write_1h_tokens = (!cache_details.is_empty()).then(|| {
        cache_details
            .iter()
            .filter(|detail| detail.ttl() == &CacheTtl::OneHour)
            .map(|detail| u64::try_from(detail.input_tokens()).unwrap_or_default())
            .sum::<u64>()
    });
    // Bedrock's inputTokens excludes cached tokens. Preserve it directly, as Pi
    // does, and keep cache counts in their own shared fields.
    Ok(ProviderUsage {
        input_tokens: reported_input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cache_read_unreported: raw_usage.cache_read_input_tokens().is_none(),
        cache_write_unreported: raw_usage.cache_write_input_tokens().is_none(),
        cost: None,
        cache_write_1h_tokens,
        reasoning_tokens: None,
        total_tokens,
    })
}

fn map_stop_reason(reason: Option<&StopReason>) -> Result<(&'static str, Option<String>)> {
    match reason.map(StopReason::as_str) {
        Some("end_turn" | "stop_sequence") => Ok(("stop", None)),
        Some("max_tokens" | "model_context_window_exceeded") => Ok(("length", None)),
        Some("tool_use") => Ok(("toolUse", None)),
        Some(other) => Ok(("error", Some(format!("Provider stopped with: {other}")))),
        None => Ok((
            "error",
            Some("Bedrock stream ended without a stop reason".to_owned()),
        )),
    }
}

struct BedrockOpenBlock {
    content_index: usize,
    kind: BedrockOpenBlockKind,
}

enum BedrockOpenBlockKind {
    Text,
    Thinking { redacted_content: Vec<u8> },
    Tool,
}

fn flush_bedrock_redacted_content(open: &mut BedrockOpenBlock, content: &mut [PiAssistantContent]) {
    let BedrockOpenBlockKind::Thinking { redacted_content } = &mut open.kind else {
        return;
    };
    if redacted_content.is_empty() {
        return;
    }
    if let Some(PiAssistantContent::Thinking(block)) = content.get_mut(open.content_index) {
        block.thinking_signature = Some(STANDARD.encode(redacted_content.as_slice()));
        redacted_content.clear();
    }
}

fn token_count(value: i32, label: &str) -> Result<u64> {
    u64::try_from(value).with_context(|| format!("Bedrock returned a negative {label}"))
}

fn optional_token_count(value: Option<i32>, label: &str) -> Result<u64> {
    value.map_or(Ok(0), |value| token_count(value, label))
}

fn format_bedrock_error(error: &(dyn std::error::Error + 'static)) -> anyhow::Error {
    let mut messages = vec![error.to_string()];
    let mut source = error.source();
    while let Some(cause_error) = source {
        let cause = cause_error.to_string();
        if !cause.is_empty() && !messages.iter().any(|message| message == &cause) {
            messages.push(cause);
        }
        source = cause_error.source();
    }
    let message = messages.join(": ");
    let (code, prefix) = [
        ("InternalServerException", "Internal server error"),
        ("ModelStreamErrorException", "Model stream error"),
        ("ValidationException", "Validation error"),
        ("ThrottlingException", "Throttling error"),
        ("ServiceUnavailableException", "Service unavailable"),
    ]
    .into_iter()
    .find(|(code, _)| message.contains(code))
    .unwrap_or(("", ""));
    let formatted = match prefix {
        "" => anyhow!(message),
        prefix if message.starts_with(prefix) => anyhow!(message),
        prefix if message.starts_with(code) => {
            anyhow!(
                "{prefix}: {}",
                message
                    .trim_start_matches(code)
                    .trim_start_matches(':')
                    .trim_matches(is_ecmascript_whitespace)
            )
        }
        prefix => anyhow!("{prefix}: {message}"),
    };
    let formatted = formatted.to_string();
    if formatted
        .to_ascii_lowercase()
        .contains("data retention mode")
    {
        anyhow!(
            "{formatted} See {BEDROCK_DATA_RETENTION_DOCS_URL} for supported data retention modes."
        )
    } else {
        anyhow!(formatted)
    }
}

fn format_bedrock_sdk_error(
    error: &aws_smithy_runtime_api::client::result::SdkError<
        aws_sdk_bedrockruntime::operation::converse_stream::ConverseStreamError,
        HttpResponse,
    >,
) -> anyhow::Error {
    let formatted = format_bedrock_error(error).to_string();
    let Some(response) = error.raw_response() else {
        return anyhow!(formatted);
    };
    let Some(body) = bedrock_error_body(response) else {
        return anyhow!(formatted);
    };
    if formatted.contains(&body) {
        return anyhow!(formatted);
    }

    let prefix = [
        "Internal server error",
        "Model stream error",
        "Validation error",
        "Throttling error",
        "Service unavailable",
    ]
    .into_iter()
    .find(|prefix| formatted.starts_with(&format!("{prefix}: ")))
    .or_else(|| {
        formatted
            .split(": ")
            .find(|part| part.ends_with("Exception"))
    });
    let core = format!("{}: {body}", response.status().as_u16());
    let mut message = prefix.map_or(core.clone(), |prefix| format!("{prefix}: {core}"));
    if body.to_ascii_lowercase().contains("data retention mode")
        && !message.contains(BEDROCK_DATA_RETENTION_DOCS_URL)
    {
        message.push_str(" See ");
        message.push_str(BEDROCK_DATA_RETENTION_DOCS_URL);
        message.push_str(" for supported data retention modes.");
    }
    anyhow!(message)
}

fn bedrock_error_body(response: &HttpResponse) -> Option<String> {
    let body = std::str::from_utf8(response.body().bytes()?)
        .ok()?
        .trim_matches(is_ecmascript_whitespace);
    if body.is_empty()
        || matches!(serde_json::from_str::<Value>(body), Ok(Value::Object(object)) if object.is_empty())
    {
        return None;
    }
    Some(truncate_bedrock_error_body(body))
}

/// Pi trims provider error bodies with JavaScript `String.trim` semantics.
/// Rust's `str::trim` includes U+0085 and excludes U+FEFF.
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

fn truncate_bedrock_error_body(body: &str) -> String {
    let total_chars = body.encode_utf16().count();
    if total_chars <= MAX_BEDROCK_ERROR_BODY_CHARS {
        return body.to_owned();
    }

    let mut end = 0;
    let mut included_chars = 0;
    for (index, character) in body.char_indices() {
        let width = character.len_utf16();
        if included_chars + width > MAX_BEDROCK_ERROR_BODY_CHARS {
            break;
        }
        included_chars += width;
        end = index + character.len_utf8();
    }
    format!(
        "{}... [truncated {} chars]",
        &body[..end],
        total_chars - MAX_BEDROCK_ERROR_BODY_CHARS
    )
}

fn nonempty(value: Option<&str>) -> Option<String> {
    value.filter(|value| !value.is_empty()).map(str::to_owned)
}

fn read_env(name: &str) -> Option<String> {
    env::var(name).ok().and_then(|value| nonempty(Some(&value)))
}

struct PartialToolCall {
    id: String,
    name: String,
    arguments: ToolCallArgumentsStream,
    complete: bool,
}

impl PartialToolCall {
    fn finish(self) -> Result<ToolCall> {
        let (input, arguments_error) = if self.complete {
            self.arguments.finish(&self.name)
        } else {
            (self.arguments.partial(), None)
        };
        Ok(ToolCall {
            id: self.id,
            name: self.name,
            input,
            arguments_error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_bedrockruntime::types::{ContentBlockDeltaEvent, MessageStartEvent, TokenUsage};

    #[test]
    fn stop_reasons_match_pi_mapping() {
        for (raw, expected, expected_error) in [
            ("end_turn", "stop", None),
            ("stop_sequence", "stop", None),
            ("max_tokens", "length", None),
            ("model_context_window_exceeded", "length", None),
            ("tool_use", "toolUse", None),
            (
                "content_filtered",
                "error",
                Some("Provider stopped with: content_filtered"),
            ),
            (
                "guardrail_intervened",
                "error",
                Some("Provider stopped with: guardrail_intervened"),
            ),
        ] {
            let reason = StopReason::from(raw);
            let (mapped, error) = map_stop_reason(Some(&reason)).expect("mapped stop reason");
            assert_eq!(mapped, expected, "stop reason {raw}");
            assert_eq!(error.as_deref(), expected_error, "stop reason {raw}");
        }
    }

    #[test]
    fn usage_preserves_input_output_cache_and_total_tokens() {
        let raw = TokenUsage::builder()
            .input_tokens(10)
            .output_tokens(5)
            .total_tokens(20)
            .cache_read_input_tokens(3)
            .cache_write_input_tokens(2)
            .build()
            .expect("token usage");
        let usage = bedrock_usage(&raw).expect("parsed usage");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.cache_read_tokens, 3);
        assert_eq!(usage.cache_write_tokens, 2);
        assert_eq!(usage.total_tokens, 20);
        assert_eq!(usage.cache_write_1h_tokens, None);
    }

    #[test]
    fn cache_retention_adds_a_cache_point_to_the_last_user_message() {
        let messages = vec![Message::User("go".to_owned())];
        let built = bedrock_messages(
            &messages,
            true,
            true,
            false,
            "anthropic.claude-3-5-sonnet-20241022-v2:0",
            true,
            true,
        )
        .expect("bedrock messages");
        let value = bedrock_message_value(&built[0]).expect("message value");
        assert_eq!(
            value["content"].as_array().and_then(|blocks| blocks.last()),
            Some(&json!({"cachePoint": {"type": "default", "ttl": "1h"}}))
        );

        let system = bedrock_system_content_value(&SystemContentBlock::CachePoint(
            cache_point(true).expect("cache point"),
        ))
        .expect("system cache point value");
        assert_eq!(
            system,
            json!({"cachePoint": {"type": "default", "ttl": "1h"}})
        );
    }

    #[test]
    fn inference_configuration_carries_temperature_and_max_tokens() {
        let options = ProviderRequestOptions {
            temperature: Some(0.5),
            max_tokens: Some(256),
            timeout_ms: Some(1_234),
            max_retries: Some(3),
            ..Default::default()
        };
        let inference = inference_configuration(&options, Some(256)).expect("inference config");
        assert_eq!(inference.max_tokens(), Some(256));
        assert!((inference.temperature().expect("temperature") - 0.5).abs() < f32::EPSILON);
        // Timeout and retry options belong to the caller's AWS SDK transport,
        // not to the ConverseStream payload.
        let payload = bedrock_request_payload("model", &[], &[], &inference, None, None, None)
            .expect("payload");
        assert!(payload["inferenceConfig"].get("timeoutMs").is_none());
        assert!(payload["inferenceConfig"].get("maxRetries").is_none());
    }

    #[test]
    fn stream_event_values_preserve_message_start_and_text_delta() {
        let start = ConverseStreamOutput::MessageStart(
            MessageStartEvent::builder()
                .role(ConversationRole::Assistant)
                .build()
                .expect("message start"),
        );
        assert_eq!(
            bedrock_stream_event_value(&start),
            json!({"messageStart": {"role": "assistant"}})
        );

        let delta = ConverseStreamOutput::ContentBlockDelta(
            ContentBlockDeltaEvent::builder()
                .content_block_index(0)
                .delta(ContentBlockDelta::Text("hi".to_owned()))
                .build()
                .expect("content delta"),
        );
        assert_eq!(
            bedrock_stream_event_value(&delta),
            json!({"contentBlockDelta": {"contentBlockIndex": 0, "delta": {"text": "hi"}}})
        );
    }

    #[test]
    fn kimi_k3_and_glm_5_3_additional_request_fields_configure_thinking_and_effort() {
        let kimi = additional_model_request_fields(
            "us.moonshotai.kimi-k3.1",
            None,
            &ProviderRequestOptions {
                reasoning: Some(ThinkingLevel::Medium),
                ..Default::default()
            },
            None,
        )
        .expect("kimi-k3.1 medium");
        assert_eq!(
            document_to_value(&kimi.expect("kimi fields")),
            json!({"thinking": {"type": "enabled"}, "reasoning_effort": "medium"})
        );

        let kimi_off = additional_model_request_fields(
            "us.moonshotai.kimi-k3",
            None,
            &ProviderRequestOptions::default(),
            None,
        )
        .expect("kimi-k3 off");
        assert_eq!(
            document_to_value(&kimi_off.expect("kimi off fields")),
            json!({"thinking": {"type": "disabled"}})
        );

        let glm = additional_model_request_fields(
            "us.zai.glm-5.3",
            None,
            &ProviderRequestOptions {
                reasoning: Some(ThinkingLevel::Max),
                ..Default::default()
            },
            None,
        )
        .expect("glm-5.3 max");
        assert_eq!(
            document_to_value(&glm.expect("glm fields")),
            json!({"thinking": {"type": "enabled"}, "reasoning_effort": "max"})
        );

        let glm_off = additional_model_request_fields(
            "us.zai.glm-5.3",
            None,
            &ProviderRequestOptions::default(),
            None,
        )
        .expect("glm-5.3 off");
        assert_eq!(
            document_to_value(&glm_off.expect("glm off fields")),
            json!({"thinking": {"type": "disabled"}})
        );
    }

    fn compat_model(id: &str, compat: Value) -> ModelRecord {
        ModelRecord {
            provider: "amazon-bedrock".to_owned(),
            id: id.to_owned(),
            name: id.to_owned(),
            api: "bedrock-converse-stream".to_owned(),
            base_url: None,
            context_window: 128_000,
            max_output_tokens: 16_384,
            capabilities: crate::runtime::model_catalog::ModelCapabilities {
                input_modalities: vec!["text".to_owned()],
                output_modalities: vec!["text".to_owned()],
                reasoning: true,
                tools: Some(true),
                structured_output: Some(true),
            },
            cost: crate::runtime::model_catalog::ModelCost::default(),
            thinking_level_map: None,
            prompt_cache: None,
            input_limits: None,
            headers: Default::default(),
            compat: Some(compat),
            extra: Default::default(),
        }
    }

    #[test]
    fn catalog_metadata_controls_bedrock_family_and_effort() {
        // A renamed model keeps its family and effort behavior through catalog
        // metadata instead of the id and name heuristics.
        let kimi = compat_model(
            "custom-renamed",
            json!({"bedrockFamily": "kimi", "bedrockEffort": true}),
        );
        let fields = additional_model_request_fields(
            "custom-renamed",
            Some(&kimi),
            &ProviderRequestOptions {
                reasoning: Some(ThinkingLevel::Medium),
                ..Default::default()
            },
            None,
        )
        .expect("kimi fields")
        .expect("thinking fields");
        assert_eq!(
            document_to_value(&fields),
            json!({"thinking": {"type": "enabled"}, "reasoning_effort": "medium"})
        );

        let claude = compat_model(
            "custom-renamed",
            json!({"bedrockFamily": "claude", "bedrockAdaptiveThinking": true}),
        );
        assert!(is_anthropic_claude_model("custom-renamed", Some(&claude)));
        assert!(supports_adaptive_thinking(
            "custom-renamed",
            "custom-renamed",
            Some(&claude)
        ));

        // Explicit false revokes a behavior the bundled heuristic would enable.
        let revoked = compat_model("opus-5", json!({"bedrockAdaptiveThinking": false}));
        assert!(!supports_adaptive_thinking(
            "opus-5",
            "Opus 5",
            Some(&revoked)
        ));

        let binding = compat_model(
            "custom-renamed",
            json!({"bedrockThinkingBlockBinding": true}),
        );
        assert!(supports_thinking_block_binding(
            "custom-renamed",
            "custom-renamed",
            Some(&binding)
        ));

        let xhigh = compat_model("custom-renamed", json!({"bedrockNativeXhighEffort": true}));
        assert_eq!(
            map_thinking_effort(Some(&xhigh), ThinkingLevel::Xhigh, "custom-renamed"),
            "xhigh"
        );
    }

    #[test]
    fn switching_between_bedrock_glm_and_kimi_drops_foreign_thinking() {
        let messages = vec![
            Message::User("first".to_owned()),
            Message::Assistant {
                text: "answer".to_owned(),
                tool_calls: Vec::new(),
                usage: None,
                stop_reason: Some("stop".to_owned()),
                response_id: None,
                replay: Some(Box::new(crate::runtime::model::PiAssistantMessage {
                    content: vec![
                        PiAssistantContent::Thinking(crate::runtime::model::PiThinkingContent {
                            thinking: "secret glm chain of thought".to_owned(),
                            thinking_signature: None,
                            redacted: None,
                        }),
                        PiAssistantContent::Text(PiTextContent {
                            text: "answer".to_owned(),
                            text_signature: None,
                        }),
                    ],
                    api: "bedrock-converse-stream".to_owned(),
                    provider: "amazon-bedrock".to_owned(),
                    model: "us.zai.glm-5.3".to_owned(),
                    response_model: None,
                    response_id: None,
                    provider_thinking_level: None,
                    thinking_level: None,
                    usage: crate::runtime::model::PiUsage::default(),
                    stop_reason: crate::runtime::model::PiStopReason::Stop,
                    error_message: None,
                    diagnostics: Vec::new(),
                    deferred: None,
                    raw_stop_reason: None,
                    end_turn: None,
                    timestamp: 0,
                    duration_ms: None,
                    first_token_ms: None,
                    writing_ms: None,
                    writing_tokens: None,
                    responses_timing: Vec::new(),
                    reasoning_deadline_ms: None,
                })),
            },
            Message::User("second".to_owned()),
        ];

        let assistant_content = |model: &str, supports_reasoning_replay: bool| {
            let built = bedrock_messages(
                &messages,
                false,
                false,
                false,
                model,
                false,
                supports_reasoning_replay,
            )
            .expect("bedrock messages");
            let content = built[1].content().iter().map(|block| match block {
                ContentBlock::Text(text) => text.clone(),
                ContentBlock::ReasoningContent(_) => "(thinking)".to_owned(),
                other => panic!("unexpected content: {other:?}"),
            });
            content.collect::<Vec<_>>()
        };
        assert_eq!(
            assistant_content("us.moonshotai.kimi-k3.1", true),
            ["answer"]
        );

        // A model gets its own thinking back, unless the catalog says that it rejects it.
        assert_eq!(
            assistant_content("us.zai.glm-5.3", true),
            ["(thinking)", "answer"]
        );
        assert_eq!(assistant_content("us.zai.glm-5.3", false), ["answer"]);
    }
}
