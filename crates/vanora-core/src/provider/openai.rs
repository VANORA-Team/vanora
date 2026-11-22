//! OpenAI Responses API streaming adapter.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use reqwest::{
    Client, Response,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT},
};
use serde_json::{Map, Value, json};

use crate::tool_sampling::{
    GrammarToolInputBuffer, append_grammar_tool_input_json_delta, close_grammar_tool_input_json,
    get_grammar_tool_input, resolve_grammar_constrained_sampling,
    resolve_grammar_tool_input_properties,
};
use crate::{
    AssistantStreamEvent, CacheRetention, ClientIdentity, ConstrainedSampling, ProviderHttpMethod,
    ProviderHttpRequest, ProviderHttpResponse, ProviderRequestOptions, ProviderResponse,
    ProviderUsage, StandardUserAgent, StrictSampling, ThinkingLevel, ToolChoice, UserAgentMode,
    make_strict_json_schema,
    model::{
        Completion, Message, PiAssistantContent, PiAssistantMessageDiagnostic, PiInputContent,
        PiTextContent, PiThinkingContent, PiToolCall, PiToolResultMessage, ToolCall, ToolSpec,
        normalize_tool_call_arguments, parse_tool_call_arguments,
    },
};

const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/settings/usage";
const CHATGPT_WORKSPACE_LIMIT_HINT: &str = "You've reached your ChatGPT workspace's usage limit. Ask your workspace admin to increase it at admin.openai.com → Workspace → Usage limits.";
const CONFIGURATION_UPDATE_REQUEST_EFFORT: &str = "medium";
const NON_VISION_USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const NON_VISION_TOOL_IMAGE_PLACEHOLDER: &str =
    "(tool image omitted: model does not support images)";

fn is_chatgpt_sign_in(
    provider: &str,
    base_url: &str,
    api_key: &str,
    api_key_was_supplied: bool,
) -> bool {
    provider == "openai"
        && base_url == "https://api.openai.com/v1"
        && api_key_was_supplied
        && !api_key.starts_with("sk-")
}

pub(crate) struct OpenAiProvider {
    pub client: Client,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub model_headers: HeaderMap,
    pub compat: Option<Value>,
    pub thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    pub model_record: Option<crate::model_catalog::ModelRecord>,
    pub supports_reasoning: bool,
    pub supports_max_output_tokens: bool,
}

impl OpenAiProvider {
    /// Effort carried by configuration_update items, or `None` when the model
    /// does not accept them. Used for the request body and the start snapshot.
    pub(crate) fn configuration_update_effort(
        &self,
        options: &ProviderRequestOptions,
    ) -> Option<String> {
        let api_key = options
            .api_key
            .as_ref()
            .map(crate::provider::SecretString::expose_secret)
            .unwrap_or(&self.api_key);
        let is_chatgpt_sign_in = is_chatgpt_sign_in(
            &self.provider,
            &self.base_url,
            api_key,
            options.api_key.is_some() || !self.api_key.is_empty(),
        );
        responses_configuration_update_effort(
            self.compat.as_ref(),
            self.thinking_level_map.as_ref(),
            options,
            is_chatgpt_sign_in,
        )
    }

    pub(crate) async fn complete_with_stream_events<F, E>(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut F,
        on_stream_event: &mut E,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
        E: FnMut(AssistantStreamEvent) -> Result<()>,
    {
        self.complete_request(messages, system, tools, options, on_text, on_stream_event)
            .await
            .map_err(|error| add_chatgpt_usage_hint(&self.provider, error))
    }

    async fn complete_request<F, E>(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut F,
        on_stream_event: &mut E,
    ) -> Result<Completion>
    where
        F: FnMut(&str) -> Result<()>,
        E: FnMut(AssistantStreamEvent) -> Result<()>,
    {
        let api_key = options
            .api_key
            .as_ref()
            .map(crate::provider::SecretString::expose_secret)
            .unwrap_or(&self.api_key);
        // Pi resolves the client key before it builds the payload or invokes
        // onPayload. Keep the same ordering so a missing credential cannot
        // run a request hook before the call fails.
        if api_key.is_empty() && !has_nonempty_responses_auth_header(options) {
            bail!("No API key for provider: {}", self.provider);
        }
        let is_chatgpt_sign_in = is_chatgpt_sign_in(
            &self.provider,
            &self.base_url,
            api_key,
            options.api_key.is_some() || !self.api_key.is_empty(),
        );
        let supports_openai_grammar_tools = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("supportsOpenAIGrammarTools"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let grammar_tool_input_properties =
            resolve_grammar_tool_input_properties(tools, supports_openai_grammar_tools)?;
        let configuration_update_effort = self.configuration_update_effort(options);
        let replay_messages = prepare_responses_messages(messages);
        let supports_images = self.model_record.as_ref().is_some_and(|record| {
            record
                .capabilities
                .input_modalities
                .iter()
                .any(|modality| modality == "image")
        });
        let grammar_call_ids = grammar_call_ids(
            &self.provider,
            &replay_messages,
            &grammar_tool_input_properties,
        );
        let instruction_role = if self.supports_reasoning
            && self
                .compat
                .as_ref()
                .and_then(|compat| compat.get("supportsDeveloperRole"))
                .and_then(Value::as_bool)
                != Some(false)
        {
            "developer"
        } else {
            "system"
        };
        let mut input = Vec::with_capacity(replay_messages.len() + 1);
        if !system.is_empty() {
            input.push(json!({"role": instruction_role, "content": system}));
        }
        let mut message_index = 0;
        for message in &replay_messages {
            match message {
                Message::Developer { text, .. } => {
                    input.push(json!({
                        "role": instruction_role,
                        "content": [{"type": "input_text", "text": text}]
                    }));
                }
                Message::User(content) | Message::UserAt { text: content, .. } => {
                    input.push(json!({
                        "role": "user",
                        "content": [{"type": "input_text", "text": content}]
                    }));
                }
                Message::UserWithImages { text, images, .. } => {
                    let mut content = Vec::new();
                    if !text.is_empty() {
                        content.push(json!({"type": "input_text", "text": text}));
                    }
                    if supports_images {
                        content.extend(images.iter().map(|image| {
                            json!({
                                "type": "input_image",
                                "detail": "auto",
                                "image_url": image.data_url(),
                            })
                        }));
                    } else if !images.is_empty() && text != NON_VISION_USER_IMAGE_PLACEHOLDER {
                        // Pi's transform-messages.ts replaces each contiguous image run with one
                        // text block for models that do not accept image input.
                        content.push(json!({
                            "type": "input_text",
                            "text": NON_VISION_USER_IMAGE_PLACEHOLDER
                        }));
                    }
                    if content.is_empty() {
                        continue;
                    }
                    input.push(json!({"role": "user", "content": content}));
                }
                Message::Assistant {
                    text,
                    tool_calls,
                    replay,
                    ..
                } => {
                    let assistant_items =
                        response_assistant_input_items(ResponseAssistantInputItemsParams {
                            message_index,
                            text,
                            tool_calls,
                            replay: replay.as_ref(),
                            provider: &self.provider,
                            api: "openai-responses",
                            model: &self.model,
                            grammar_tool_input_properties: &grammar_tool_input_properties,
                        })?;
                    // convertResponsesMessages skips empty assistant projections before
                    // incrementing its fallback message ID index.
                    if assistant_items.is_empty() {
                        continue;
                    }
                    if configuration_update_effort.is_some()
                        && let Some(previous_effort) = replay.as_ref().and_then(|replay| {
                            (replay.provider == self.provider
                                && replay.api == "openai-responses"
                                && replay.model == self.model)
                                .then_some(replay.provider_thinking_level.as_deref())
                                .flatten()
                        })
                    {
                        input.push(json!({
                            "type": "configuration_update",
                            "reasoning": {"effort": previous_effort}
                        }));
                    }
                    input.extend(assistant_items);
                }
                Message::ToolResult {
                    id,
                    content,
                    replay,
                    ..
                } => {
                    // Responses tool outputs use call_id; the optional output-item ID is
                    // carried only on the preceding function_call item.
                    let (call_id, _) = split_responses_tool_call_id(&self.provider, id);
                    let item_type = if grammar_call_ids.contains(call_id) {
                        "custom_tool_call_output"
                    } else {
                        "function_call_output"
                    };
                    input.push(json!({
                        "type": item_type,
                        "call_id": normalize_responses_id(call_id),
                        "output": response_tool_result_output(content, replay.as_ref(), supports_images)
                    }));
                }
            }
            message_index += 1;
        }
        if let Some(effort) = configuration_update_effort.as_deref() {
            input.push(json!({
                "type": "configuration_update",
                "reasoning": {"effort": effort}
            }));
        }

        let supports_strict_mode = self
            .compat
            .as_ref()
            .and_then(|compat| compat.get("supportsStrictMode"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let tool_support = responses_tool_support(self.compat.as_ref());
        let initial_tools = super::initial_tool_loadout(tools, options.mid_convo.as_deref());
        // Pi declares every tool in `additional_tools` items when the model accepts
        // in-place tool changes, so the top-level list stays empty. Without native
        // changes the initial loadout keeps its usual top-level position.
        let request_tools = match tool_support {
            ResponsesToolSupport::Changes => &[][..],
            ResponsesToolSupport::Additions => initial_tools.as_slice(),
            ResponsesToolSupport::None => tools,
        };
        let tool_definitions = responses_tool_definitions(
            request_tools,
            supports_strict_mode,
            supports_openai_grammar_tools,
            json!(false),
        )?;
        if tool_support == ResponsesToolSupport::Changes && !initial_tools.is_empty() {
            input.insert(
                0,
                json!({
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": responses_tool_definitions(
                        &initial_tools,
                        supports_strict_mode,
                        supports_openai_grammar_tools,
                        json!(false),
                    )?
                }),
            );
        }
        if let Some(updates) = options.mid_convo.as_ref() {
            append_mid_convo_items(
                &mut input,
                instruction_role,
                &self.model,
                self.compat.as_ref(),
                updates,
                ResponsesToolOptions {
                    supports_strict_mode,
                    supports_openai_grammar_tools,
                    default_strict_marker: json!(false),
                },
            )?;
        }
        let mut request_body = json!({
            "model": self.model,
            "input": input,
            "stream": true,
            // Match pi-ai's stateless transcript replay behavior.
            "store": false
        });
        if !tool_definitions.is_empty() {
            request_body["tools"] = Value::Array(tool_definitions);
        }
        if let Some(temperature) = options.temperature.filter(|_| !is_chatgpt_sign_in) {
            request_body["temperature"] = json!(temperature);
        }
        if let Some(max_tokens) = options
            .max_tokens
            .filter(|max_tokens| *max_tokens > 0 && self.supports_max_output_tokens)
            .filter(|_| !is_chatgpt_sign_in)
        {
            // Pi clamps this field because Responses rejects values below 16.
            request_body["max_output_tokens"] = json!(max_tokens.max(16));
        }
        if let Some(tool_choice) = &options.tool_choice {
            request_body["tool_choice"] = responses_tool_choice(tool_choice);
        }
        apply_responses_options(ApplyResponsesOptionsParams {
            request_body: &mut request_body,
            provider: self.provider.as_str(),
            supports_reasoning: self.supports_reasoning,
            thinking_level_map: self.thinking_level_map.as_ref(),
            compat: self.compat.as_ref(),
            options,
            is_chatgpt_sign_in,
            configuration_update_effort: configuration_update_effort.as_deref(),
        })?;

        let endpoint = format!(
            "{}/responses",
            super::resolve_cloudflare_placeholders(&self.base_url, options.env.as_ref())
        );
        let call_context = crate::provider::ProviderCallContext {
            provider: self.provider.clone(),
            api: "openai-responses".to_owned(),
            model: self.model.clone(),
        };
        crate::provider::request::apply_on_payload_hook(
            options.on_payload.as_ref(),
            &mut request_body,
            &call_context,
        )
        .await?;
        let headers = responses_headers(ResponsesHeadersParams {
            provider: &self.provider,
            base_url: &self.base_url,
            model_headers: &self.model_headers,
            compat: self.compat.as_ref(),
            identity: options.identity.as_ref(),
            options,
            api_key,
            messages,
        })?;
        let body = serde_json::to_vec(&request_body).context("encode OpenAI Responses request")?;
        if options
            .signal
            .as_ref()
            .is_some_and(crate::CancellationToken::is_cancelled)
        {
            bail!("OpenAI Responses request was aborted");
        }
        let mut response =
            send_responses_request(&self.client, &endpoint, &headers, &body, options).await?;
        if !response.is_success() {
            let status = response.status();
            let body = response.read_all_body(options.signal.as_ref()).await?;
            bail!(
                "{}",
                format_responses_http_error(&self.provider, status, &body)
            );
        }
        if let Some(on_response) = &options.on_response {
            let response_metadata = response.metadata();
            on_response(&response_metadata, &call_context).await?;
        }
        // The response headers are in hand, so the assistant stream has started
        // even if the first SSE payload never arrives or fails to parse.
        on_stream_event(AssistantStreamEvent::Start)?;

        let mut text_by_index = BTreeMap::<usize, String>::new();
        let mut text_delta_indexes = BTreeSet::<usize>::new();
        let mut active_text_indexes = BTreeSet::<usize>::new();
        let mut finalized_text_indexes = BTreeSet::<usize>::new();
        let mut started_tool_indexes = BTreeSet::<usize>::new();
        let mut content_by_index = BTreeMap::<usize, PiAssistantContent>::new();
        let mut calls = BTreeMap::<usize, ToolCall>::new();
        let mut partial_calls = BTreeMap::<usize, PartialToolCall>::new();
        let mut terminal = false;
        let mut usage = None;
        let mut stop_reason = None;
        let mut response_id = None;
        let mut response_model = None;
        let mut raw_stop_reason = None;
        let mut cost_multiplier = None;
        let mut error_message = None;
        let mut provider_hook_error = None;
        let mut diagnostics = Vec::new();

        let mut event_stream = OpenAiResponsesSseReader::new(response);
        let stream_result = async {
            while let Some(event) = event_stream.next_event(options.signal.as_ref()).await? {
                if event == "[DONE]" {
                    continue;
                }
                let payload: Value =
                    serde_json::from_str(&event).context("parse OpenAI Responses stream event")?;
                if let Some(hook) = options.on_provider_stream_event.as_ref()
                    && let Err(error) = hook(&payload, &call_context).await
                {
                    provider_hook_error = Some(error);
                    return Err(anyhow::anyhow!(
                        "OpenAI Responses provider stream hook failed"
                    ));
                }
                match payload.get("type").and_then(Value::as_str) {
                    Some("response.created") => {
                        if let Some(response) = payload.get("response") {
                            response_id = response
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            response_model = response
                                .get("model")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                        }
                    }
                    Some("response.output_item.added") => {
                        let Some(item) = payload.get("item") else {
                            continue;
                        };
                        if matches!(
                            item.get("type").and_then(Value::as_str),
                            Some("function_call" | "custom_tool_call")
                        ) {
                            let index = event_index(&payload)?;
                            let partial = partial_calls.entry(index).or_default();
                            merge_partial_tool_call(partial, item, &grammar_tool_input_properties)?;
                            if let Some((id, name)) = partial_tool_identity(partial)
                                && started_tool_indexes.insert(index)
                            {
                                on_stream_event(AssistantStreamEvent::ToolCallStart {
                                    content_index: index,
                                    id,
                                    name,
                                    arguments: partial.arguments.clone(),
                                })?;
                            }
                        } else if item.get("type").and_then(Value::as_str) == Some("message") {
                            let index = event_index(&payload)?;
                            active_text_indexes.insert(index);
                            on_stream_event(AssistantStreamEvent::TextStart {
                                content_index: index,
                            })?;
                            content_by_index.entry(index).or_insert_with(|| {
                                PiAssistantContent::Text(PiTextContent {
                                    text: String::new(),
                                    text_signature: None,
                                })
                            });
                        } else if item.get("type").and_then(Value::as_str) == Some("reasoning") {
                            let index = event_index(&payload)?;
                            on_stream_event(AssistantStreamEvent::ThinkingStart {
                                content_index: index,
                            })?;
                            content_by_index.entry(index).or_insert_with(|| {
                                PiAssistantContent::Thinking(PiThinkingContent {
                                    thinking: String::new(),
                                    thinking_signature: None,
                                    redacted: None,
                                })
                            });
                        }
                    }
                    Some("response.reasoning_summary_text.delta")
                    | Some("response.reasoning_text.delta") => {
                        let index = event_index(&payload)?;
                        if let (Some(delta), Some(PiAssistantContent::Thinking(block))) = (
                            payload.get("delta").and_then(Value::as_str),
                            content_by_index.get_mut(&index),
                        ) {
                            block.thinking.push_str(delta);
                            if let Some(delta) = payload.get("delta").and_then(Value::as_str)
                                && !delta.is_empty()
                            {
                                on_stream_event(AssistantStreamEvent::ThinkingDelta {
                                    content_index: index,
                                    delta: delta.to_owned(),
                                })?;
                            }
                        }
                    }
                    Some("response.reasoning_summary_part.done") => {
                        let index = event_index(&payload)?;
                        if let Some(PiAssistantContent::Thinking(block)) =
                            content_by_index.get_mut(&index)
                        {
                            block.thinking.push_str("\n\n");
                            on_stream_event(AssistantStreamEvent::ThinkingDelta {
                                content_index: index,
                                delta: "\n\n".to_owned(),
                            })?;
                        }
                    }
                    Some("response.output_text.delta") | Some("response.refusal.delta") => {
                        let index = event_index(&payload)?;
                        if active_text_indexes.contains(&index)
                            && let Some(delta) = payload.get("delta").and_then(Value::as_str)
                            && !delta.is_empty()
                        {
                            text_by_index.entry(index).or_default().push_str(delta);
                            text_delta_indexes.insert(index);
                            if let Some(PiAssistantContent::Text(block)) =
                                content_by_index.get_mut(&index)
                            {
                                block.text.push_str(delta);
                            }
                            on_text(delta)?;
                            on_stream_event(AssistantStreamEvent::TextDelta {
                                content_index: index,
                                delta: delta.to_owned(),
                            })?;
                        }
                    }
                    Some("response.function_call_arguments.delta") => {
                        let index = event_index(&payload)?;
                        let delta = payload
                            .get("delta")
                            .and_then(Value::as_str)
                            .context("OpenAI Responses tool argument delta is missing delta")?;
                        if let Some(partial) = partial_calls.get_mut(&index)
                            && !partial.is_custom
                        {
                            emit_tool_call_start(
                                index,
                                partial,
                                &mut started_tool_indexes,
                                on_stream_event,
                            )?;
                            partial.arguments.push_str(delta);
                            on_stream_event(AssistantStreamEvent::ToolCallDelta {
                                content_index: index,
                                delta: delta.to_owned(),
                            })?;
                        }
                    }
                    Some("response.function_call_arguments.done") => {
                        let index = event_index(&payload)?;
                        let arguments = payload
                            .get("arguments")
                            .and_then(Value::as_str)
                            .context("OpenAI Responses completed tool arguments are missing")?;
                        if let Some(partial) = partial_calls.get_mut(&index)
                            && !partial.is_custom
                        {
                            // Pi forwards the not-yet-streamed tail as a delta so the
                            // accumulated tool arguments stay contiguous.
                            if let Some(tail) = arguments.strip_prefix(partial.arguments.as_str())
                                && !tail.is_empty()
                            {
                                on_stream_event(AssistantStreamEvent::ToolCallDelta {
                                    content_index: index,
                                    delta: tail.to_owned(),
                                })?;
                            }
                            partial.arguments = arguments.to_owned();
                        }
                    }
                    Some("response.custom_tool_call_input.delta") => {
                        let index = event_index(&payload)?;
                        if let Some(partial) = partial_calls
                            .get_mut(&index)
                            .filter(|partial| partial.is_custom && !partial.name.is_empty())
                        {
                            let delta = payload.get("delta").and_then(Value::as_str).context(
                                "OpenAI Responses custom tool input delta is missing delta",
                            )?;
                            let input_property = grammar_tool_input_properties
                                .get(&partial.name)
                                .map(String::as_str)
                                .unwrap_or("input");
                            let buffer = partial.grammar_input.get_or_insert_default();
                            if let Some(json_delta) =
                                append_grammar_tool_input_json_delta(buffer, input_property, delta)?
                            {
                                emit_tool_call_start(
                                    index,
                                    partial,
                                    &mut started_tool_indexes,
                                    on_stream_event,
                                )?;
                                partial.arguments.push_str(&json_delta);
                                on_stream_event(AssistantStreamEvent::ToolCallDelta {
                                    content_index: index,
                                    delta: json_delta,
                                })?;
                            }
                        }
                    }
                    Some("response.custom_tool_call_input.done") => {
                        let index = event_index(&payload)?;
                        if let Some(partial) = partial_calls
                            .get_mut(&index)
                            .filter(|partial| partial.is_custom && !partial.name.is_empty())
                        {
                            let final_input = payload.get("input").and_then(Value::as_str);
                            let input_property = grammar_tool_input_properties
                                .get(&partial.name)
                                .map(String::as_str)
                                .unwrap_or("input");
                            let buffer = partial.grammar_input.get_or_insert_default();
                            if let Some(json_delta) =
                                close_grammar_tool_input_json(buffer, input_property, final_input)?
                            {
                                emit_tool_call_start(
                                    index,
                                    partial,
                                    &mut started_tool_indexes,
                                    on_stream_event,
                                )?;
                                partial.arguments.push_str(&json_delta);
                                on_stream_event(AssistantStreamEvent::ToolCallDelta {
                                    content_index: index,
                                    delta: json_delta,
                                })?;
                            }
                        }
                    }
                    Some("response.output_item.done") => {
                        let index = event_index(&payload)?;
                        if let Some(item) = payload.get("item") {
                            match item.get("type").and_then(Value::as_str) {
                                Some("function_call" | "custom_tool_call") => {
                                    let partial = partial_calls.remove(&index);
                                    let call = match response_tool_call(
                                        item,
                                        partial.as_ref(),
                                        &grammar_tool_input_properties,
                                    ) {
                                        Ok(call) => call,
                                        Err(error) => {
                                            if let Some(partial) = partial {
                                                partial_calls.insert(index, partial);
                                            }
                                            return Err(error);
                                        }
                                    };
                                    emit_tool_call_start(
                                        index,
                                        &PartialToolCall {
                                            call_id: call.id.clone(),
                                            name: call.name.clone(),
                                            arguments: String::new(),
                                            ..PartialToolCall::default()
                                        },
                                        &mut started_tool_indexes,
                                        on_stream_event,
                                    )?;
                                    on_stream_event(AssistantStreamEvent::ToolCallEnd {
                                        content_index: index,
                                        id: call.id.clone(),
                                        name: call.name.clone(),
                                        arguments: call.input.clone(),
                                        arguments_error: call.arguments_error.clone(),
                                    })?;
                                    content_by_index
                                        .insert(index, response_tool_content(&call, item));
                                    calls.insert(index, call);
                                }
                                Some("message") => {
                                    active_text_indexes.remove(&index);
                                    let final_text = response_message_text(item);
                                    set_final_text(
                                        index,
                                        final_text.clone(),
                                        &mut text_by_index,
                                        &text_delta_indexes,
                                        &mut finalized_text_indexes,
                                        on_text,
                                    )?;
                                    on_stream_event(AssistantStreamEvent::TextEnd {
                                        content_index: index,
                                        content: final_text.clone(),
                                    })?;
                                    content_by_index
                                        .insert(index, response_text_content(item, final_text));
                                }
                                Some("reasoning") => {
                                    let fallback = match content_by_index.get(&index) {
                                        Some(PiAssistantContent::Thinking(block)) => {
                                            block.thinking.as_str()
                                        }
                                        _ => "",
                                    };
                                    content_by_index
                                        .insert(index, response_thinking_content(item, fallback)?);
                                    if let Some(PiAssistantContent::Thinking(block)) =
                                        content_by_index.get(&index)
                                    {
                                        on_stream_event(AssistantStreamEvent::ThinkingEnd {
                                            content_index: index,
                                            content: block.thinking.clone(),
                                        })?;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Some("response.completed") | Some("response.incomplete") => {
                        let response = payload
                            .get("response")
                            .context("OpenAI terminal event is missing its response")?;
                        if let Some(id) = response.get("id").and_then(Value::as_str) {
                            response_id = Some(id.to_owned());
                        }
                        if let Some(model) = response.get("model").and_then(Value::as_str) {
                            response_model = Some(model.to_owned());
                        }
                        cost_multiplier = openai_service_tier_cost_multiplier(
                            &self.model,
                            response
                                .get("service_tier")
                                .and_then(Value::as_str)
                                .or(options.service_tier.as_deref()),
                        );
                        if let Some(raw_usage) = response
                            .get("usage")
                            .filter(|usage| openai_js_truthy(usage))
                        {
                            usage = openai_responses_usage(raw_usage);
                        }
                        let status = response.get("status").and_then(Value::as_str);
                        let incomplete_reason = response
                            .get("incomplete_details")
                            .and_then(|details| details.get("reason"))
                            .and_then(Value::as_str);
                        raw_stop_reason = raw_responses_stop_reason(status, incomplete_reason);
                        let incomplete_reason =
                            incomplete_reason.filter(|reason| !reason.is_empty());
                        stop_reason = Some(match status.filter(|status| !status.is_empty()) {
                            None | Some("completed") => "stop".to_owned(),
                            Some("incomplete")
                                if incomplete_reason == Some("max_output_tokens") =>
                            {
                                "length".to_owned()
                            }
                            // Keep Pi's error stop reason in Completion so partial usage and
                            // streamed assistant content survive wrapper handling.
                            Some("incomplete") => {
                                error_message = Some(match incomplete_reason {
                                    Some(reason) => format!("Response incomplete: {reason}"),
                                    None => {
                                        "Response incomplete without a provider reason".to_owned()
                                    }
                                });
                                "error".to_owned()
                            }
                            Some("failed" | "cancelled") => {
                                error_message = Some("An unknown error occurred".to_owned());
                                "error".to_owned()
                            }
                            // pi-ai currently maps these unexpected terminal statuses to stop.
                            Some("in_progress" | "queued") => "stop".to_owned(),
                            Some(other) => {
                                error_message = Some(format!("Unhandled stop reason: {other}"));
                                "error".to_owned()
                            }
                        });
                        if stop_reason.as_deref() == Some("stop")
                            && (!calls.is_empty() || !partial_calls.is_empty())
                        {
                            stop_reason = Some("toolUse".to_owned());
                        }
                        backfill_response_reasoning_signatures(&mut content_by_index, response);
                        diagnostics.extend(responses_input_transformation_diagnostics(
                            response.get("input_transformations"),
                        ));
                        terminal = true;
                    }
                    Some("error") => {
                        error_message = Some(format!(
                            "Error Code {}: {}",
                            payload
                                .get("code")
                                .and_then(Value::as_str)
                                .unwrap_or("undefined"),
                            payload
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("undefined")
                        ));
                        stop_reason = Some("error".to_owned());
                        terminal = true;
                        break;
                    }
                    Some("response.failed") => {
                        let response = payload.get("response").unwrap_or(&payload);
                        raw_stop_reason = response
                            .get("status")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        error_message = Some(response_error(response));
                        stop_reason = Some("error".to_owned());
                        terminal = true;
                        break;
                    }
                    // Pi does not treat response.cancelled as a terminal event; a stream containing
                    // only this event fails the terminal-event check after iteration.
                    Some("response.cancelled") => {}
                    // The Responses stream includes events for content types the current
                    // shared types cannot represent, plus metadata-only lifecycle events.
                    _ => {}
                }
            }
            Ok::<(), anyhow::Error>(())
        };

        let stream_result = {
            tokio::pin!(stream_result);
            if let Some(signal) = options.signal.as_ref() {
                tokio::select! {
                    biased;
                    _ = signal.cancelled() => Err(anyhow::anyhow!("OpenAI Responses request was aborted")),
                    result = &mut stream_result => result,
                }
            } else {
                stream_result.await
            }
        };
        if let Some(error) = provider_hook_error {
            return Err(error.context("OpenAI Responses provider stream hook"));
        }
        if let Err(error) = stream_result {
            let aborted = options
                .signal
                .as_ref()
                .is_some_and(crate::CancellationToken::is_cancelled);
            stop_reason = Some(if aborted { "aborted" } else { "error" }.to_owned());
            error_message = Some(format!("{error:#}"));
        }
        if options
            .signal
            .as_ref()
            .is_some_and(crate::CancellationToken::is_cancelled)
        {
            stop_reason = Some("aborted".to_owned());
            error_message.get_or_insert_with(|| "OpenAI Responses request was aborted".to_owned());
        }
        if !terminal && stop_reason.is_none() {
            stop_reason = Some("error".to_owned());
            error_message.get_or_insert_with(|| {
                "OpenAI Responses stream ended before a terminal response event".to_owned()
            });
        }
        if stop_reason.as_deref() == Some("toolUse")
            && let Some((index, partial)) = partial_calls.first_key_value()
        {
            error_message = Some(format!(
                "OpenAI Responses stream completed with an unfinished function call: {} at output index {index}",
                if partial.name.is_empty() {
                    "<unknown>"
                } else {
                    &partial.name
                }
            ));
            stop_reason = Some("error".to_owned());
        }
        if error_message.is_some() {
            finish_partial_response_tool_calls(
                &mut partial_calls,
                &mut calls,
                &mut content_by_index,
                &grammar_tool_input_properties,
            );
        }

        Ok(Completion {
            text: text_by_index.into_values().collect(),
            tool_calls: calls.into_values().collect(),
            usage,
            cost_multiplier,
            stop_reason,
            response_id,
            content: content_by_index.into_values().collect(),
            response_model,
            raw_stop_reason,
            error_message,
            // The public Responses adapter does not consume an explicit end_turn field.
            end_turn: None,
            provider_thinking_level: configuration_update_effort,
            diagnostics,
        })
    }
}

/// Record the replayed reasoning items the API withheld from the model, with the reason for each.
///
/// `turn_boundary` removals are left out: models that use only current-turn
/// reasoning report every earlier turn's reasoning item on every request.
pub(super) fn responses_input_transformation_diagnostics(
    transformations: Option<&Value>,
) -> Vec<PiAssistantMessageDiagnostic> {
    let Some(transformations) = transformations.and_then(Value::as_array) else {
        return Vec::new();
    };
    let removals = transformations
        .iter()
        .filter(|transformation| {
            transformation.get("type").and_then(Value::as_str) == Some("reasoning")
                && transformation.get("action").and_then(Value::as_str) == Some("removed")
                && transformation.get("reason").and_then(Value::as_str) != Some("turn_boundary")
        })
        .map(|transformation| {
            let mut removal = Map::new();
            for key in ["type", "id", "action", "reason"] {
                if let Some(value) = transformation.get(key) {
                    removal.insert(key.to_owned(), value.clone());
                }
            }
            Value::Object(removal)
        })
        .collect::<Vec<_>>();
    if removals.is_empty() {
        return Vec::new();
    }
    let mut details = Map::new();
    details.insert("transformations".to_owned(), Value::Array(removals));
    vec![PiAssistantMessageDiagnostic {
        r#type: "openai_input_transformations".to_owned(),
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64),
        error: None,
        details: Some(details),
    }]
}

fn openai_service_tier_cost_multiplier(model: &str, service_tier: Option<&str>) -> Option<f64> {
    let multiplier = match service_tier {
        Some("flex") => 0.5,
        Some("priority" | "fast") if model == "gpt-5.5" => 2.5,
        Some("priority" | "fast") => 2.0,
        _ => 1.0,
    };
    (multiplier != 1.0).then_some(multiplier)
}

const OPENAI_SDK_DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DEFAULT_MAX_RETRY_DELAY_MS: u64 = 60_000;

enum OpenAiResponsesResponse {
    Reqwest(Response),
    Injected {
        response: ProviderHttpResponse,
        deadline: Option<tokio::time::Instant>,
    },
}

enum ResponsesRetryDelay {
    Wait(Duration),
    ExceedsLimit {
        requested_ms: f64,
        max_delay_ms: u64,
    },
}

impl OpenAiResponsesResponse {
    fn status(&self) -> u16 {
        match self {
            Self::Reqwest(response) => response.status().as_u16(),
            Self::Injected { response, .. } => response.metadata.status,
        }
    }

    fn is_success(&self) -> bool {
        (200..300).contains(&self.status())
    }

    fn metadata(&self) -> ProviderResponse {
        match self {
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
                            .map(|value| (name.as_str().to_ascii_lowercase(), value.to_owned()))
                    })
                    .collect(),
            },
            Self::Injected { response, .. } => ProviderResponse {
                status: response.metadata.status,
                status_text: response.metadata.status_text.clone(),
                headers: response
                    .metadata
                    .headers
                    .iter()
                    .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                    .collect(),
            },
        }
    }

    fn header(&self, name: &str) -> Option<String> {
        match self {
            Self::Reqwest(response) => response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            Self::Injected { response, .. } => response
                .metadata
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone()),
        }
    }

    async fn next_chunk(
        &mut self,
        signal: Option<&crate::CancellationToken>,
    ) -> Result<Option<Vec<u8>>> {
        let next = async {
            match self {
                Self::Reqwest(response) => response
                    .chunk()
                    .await
                    .context("read OpenAI Responses stream")
                    .map(|chunk| chunk.map(|chunk| chunk.to_vec())),
                Self::Injected { response, deadline } => {
                    let next_chunk = response.body.next_chunk();
                    let chunk = match deadline {
                        Some(deadline) => tokio::time::timeout_at(*deadline, next_chunk)
                            .await
                            .context(
                                "OpenAI Responses request timed out while reading the stream",
                            )?,
                        None => next_chunk.await,
                    };
                    chunk
                        .transpose()
                        .context("read injected OpenAI Responses stream")
                }
            }
        };
        match signal {
            Some(signal) => tokio::select! {
                biased;
                _ = signal.cancelled() => bail!("OpenAI Responses request was aborted"),
                chunk = next => chunk,
            },
            None => next.await,
        }
    }

    async fn read_all_body(&mut self, signal: Option<&crate::CancellationToken>) -> Result<String> {
        let mut body = Vec::new();
        while let Some(chunk) = self.next_chunk(signal).await? {
            body.extend_from_slice(&chunk);
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
}

async fn send_responses_request(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    body: &[u8],
    options: &ProviderRequestOptions,
) -> Result<OpenAiResponsesResponse> {
    let max_retries = options.max_retries.unwrap_or_default();
    // Pi constructs the OpenAI SDK without overriding its ten-minute timeout.
    let timeout = options
        .timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(OPENAI_SDK_DEFAULT_TIMEOUT);
    let timeout_ms = options
        .timeout_ms
        .unwrap_or(OPENAI_SDK_DEFAULT_TIMEOUT.as_millis() as u64);
    // reqwest's `.json()` used to add this even when a nullable header override
    // removed it; preserve that behavior with the serialized body path.
    let mut request_headers = headers.clone();
    if !request_headers.contains_key(CONTENT_TYPE) {
        request_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    let mut wire_headers = BTreeMap::new();
    for (name, value) in &request_headers {
        wire_headers.insert(
            name.as_str().to_owned(),
            value
                .to_str()
                .with_context(|| format!("invalid OpenAI Responses header {name}"))?
                .to_owned(),
        );
    }
    let mut retry_index = 0;

    loop {
        if options
            .signal
            .as_ref()
            .is_some_and(crate::CancellationToken::is_cancelled)
        {
            bail!("OpenAI Responses request was aborted");
        }

        let (attempt, retryable_send_error) =
            if let Some(transport) = options.http_transport.as_ref() {
                let started_at = tokio::time::Instant::now();
                let send = transport.send(ProviderHttpRequest {
                    method: ProviderHttpMethod::Post,
                    url: url.to_owned(),
                    headers: wire_headers.clone(),
                    body: Some(body.to_vec()),
                    timeout_ms: Some(timeout_ms),
                });
                let send_result = match options.signal.as_ref() {
                    Some(signal) => tokio::select! {
                        biased;
                        _ = signal.cancelled() => bail!("OpenAI Responses request was aborted"),
                        result = tokio::time::timeout(timeout, send) => match result {
                            Ok(result) => result,
                            Err(_) => Err(anyhow::anyhow!("OpenAI Responses request timed out")),
                        },
                    },
                    None => match tokio::time::timeout(timeout, send).await {
                        Ok(result) => result,
                        Err(_) => Err(anyhow::anyhow!("OpenAI Responses request timed out")),
                    },
                };
                (
                    send_result.map(|response| OpenAiResponsesResponse::Injected {
                        response,
                        deadline: started_at.checked_add(timeout),
                    }),
                    true,
                )
            } else {
                let send = client
                    .post(url)
                    .headers(request_headers.clone())
                    .body(body.to_vec())
                    .timeout(timeout)
                    .send();
                let send_result = match options.signal.as_ref() {
                    Some(signal) => tokio::select! {
                        biased;
                        _ = signal.cancelled() => bail!("OpenAI Responses request was aborted"),
                        result = send => result,
                    },
                    None => send.await,
                };
                let retryable = match send_result.as_ref() {
                    Err(error) => !error.is_builder(),
                    Ok(_) => false,
                };
                (
                    send_result
                        .context("send OpenAI Responses request")
                        .map(OpenAiResponsesResponse::Reqwest),
                    retryable,
                )
            };

        match attempt {
            Ok(mut response) => {
                if is_retryable_responses_response(&response) && retry_index < max_retries {
                    let delay = responses_retry_delay(&response, retry_index, options);
                    let delay = match delay {
                        ResponsesRetryDelay::Wait(delay) => delay,
                        ResponsesRetryDelay::ExceedsLimit {
                            requested_ms,
                            max_delay_ms,
                        } => {
                            let status = response.status();
                            let body = response.read_all_body(options.signal.as_ref()).await?;
                            let (provider_error, _) = responses_sdk_error_details(status, &body);
                            bail!(
                                "Server requested {}s retry delay (max: {}s). {provider_error}",
                                (requested_ms / 1000.0).ceil() as u64,
                                max_delay_ms.div_ceil(1000)
                            );
                        }
                    };
                    retry_index += 1;
                    sleep_responses_retry(delay, options.signal.as_ref()).await?;
                    continue;
                }
                return Ok(response);
            }
            Err(error) if retryable_send_error && retry_index < max_retries => {
                let delay = responses_backoff_delay(retry_index);
                retry_index += 1;
                sleep_responses_retry(delay, options.signal.as_ref()).await?;
                let _ = error;
            }
            Err(error) => return Err(error),
        }
    }
}

fn is_retryable_responses_response(response: &OpenAiResponsesResponse) -> bool {
    // Pi retries only when the OpenAI SDK throws an HTTP API error. A 2xx
    // response is returned by `.withResponse()` and never reaches the retry
    // wrapper's catch path, even if an intermediary adds this header.
    if (200..300).contains(&response.status()) {
        return false;
    }
    match response.header("x-should-retry").as_deref() {
        Some("true") => true,
        Some("false") => false,
        _ => matches!(response.status(), 408 | 409 | 429) || response.status() >= 500,
    }
}

fn responses_retry_delay(
    response: &OpenAiResponsesResponse,
    retry_index: u32,
    options: &ProviderRequestOptions,
) -> ResponsesRetryDelay {
    let requested_ms = response
        .header("retry-after-ms")
        .and_then(|value| parse_responses_float_prefix(&value))
        .filter(|value| value.is_finite())
        .or_else(|| {
            response.header("retry-after").and_then(|value| {
                parse_responses_float_prefix(&value)
                    .filter(|seconds| seconds.is_finite())
                    .map(|seconds| seconds * 1000.0)
                    .or_else(|| parse_responses_retry_date_ms(&value))
            })
        });
    if let Some(requested_ms) = requested_ms {
        let max_delay_ms = options
            .max_retry_delay_ms
            .unwrap_or(DEFAULT_MAX_RETRY_DELAY_MS);
        if max_delay_ms > 0 && requested_ms > max_delay_ms as f64 {
            return ResponsesRetryDelay::ExceedsLimit {
                requested_ms,
                max_delay_ms,
            };
        }
        return ResponsesRetryDelay::Wait(Duration::from_millis(
            requested_ms.max(0.0).ceil() as u64
        ));
    }
    ResponsesRetryDelay::Wait(responses_backoff_delay(retry_index))
}

fn parse_responses_float_prefix(value: &str) -> Option<f64> {
    let value = value.trim_start();
    value
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(value.len()))
        .rev()
        .find_map(|end| value[..end].parse::<f64>().ok())
}

fn responses_backoff_delay(retry_index: u32) -> Duration {
    let base_ms = (500.0 * 2_f64.powi(retry_index.min(4) as i32)).min(8_000.0);
    let clock_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let jitter_fraction = f64::from(clock_nanos % 250_000_000) / 1_000_000_000.0;
    Duration::from_millis((base_ms * (1.0 - jitter_fraction)).ceil() as u64)
}

fn parse_responses_retry_date_ms(value: &str) -> Option<f64> {
    let value = value.trim();
    let (day, month, time, year) = if let Some((_, date_and_time)) = value.split_once(", ") {
        let fields = date_and_time.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.first().is_some_and(|date| date.contains('-')) {
            // Obsolete RFC 850: Sunday, 06-Nov-94 08:49:37 GMT.
            if fields.len() != 3 || !fields[2].eq_ignore_ascii_case("GMT") {
                return None;
            }
            let mut date = fields[0].split('-');
            let day = date.next()?.parse::<i64>().ok()?;
            let month = parse_responses_retry_month(date.next()?)?;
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
            // IMF-fixdate: Sun, 06 Nov 1994 08:49:37 GMT.
            if fields.len() != 5 || !fields[4].eq_ignore_ascii_case("GMT") {
                return None;
            }
            (
                fields[0].parse::<i64>().ok()?,
                parse_responses_retry_month(fields[1])?,
                fields[3],
                fields[2].parse::<i64>().ok()?,
            )
        }
    } else {
        // ANSI C asctime: Sun Nov  6 08:49:37 1994.
        let fields = value.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.len() != 5 {
            return None;
        }
        (
            fields[2].parse::<i64>().ok()?,
            parse_responses_retry_month(fields[1])?,
            fields[3],
            fields[4].parse::<i64>().ok()?,
        )
    };
    let mut time_parts = time.split(':');
    let hour = time_parts.next()?.parse::<i64>().ok()?;
    let minute = time_parts.next()?.parse::<i64>().ok()?;
    let second = time_parts.next()?.parse::<i64>().ok()?;
    let leap_year = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        2 if leap_year => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if time_parts.next().is_some()
        || !(1601..=9999).contains(&year)
        || !(1..=days_in_month).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let year_adjusted = year - i64::from(month <= 2);
    let era = (if year_adjusted >= 0 {
        year_adjusted
    } else {
        year_adjusted - 399
    }) / 400;
    let year_of_era = year_adjusted - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days_since_epoch = era * 146_097 + day_of_era - 719_468;
    let target_seconds = days_since_epoch * 86_400 + hour * 3_600 + minute * 60 + second;
    let now_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some(((target_seconds as f64 - now_seconds).max(0.0)) * 1000.0)
}

fn parse_responses_retry_month(value: &str) -> Option<i64> {
    Some(match value {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    })
}

async fn sleep_responses_retry(
    duration: Duration,
    signal: Option<&crate::CancellationToken>,
) -> Result<()> {
    match signal {
        Some(signal) => tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("OpenAI Responses request was aborted"),
            _ = tokio::time::sleep(duration) => Ok(()),
        },
        None => {
            tokio::time::sleep(duration).await;
            Ok(())
        }
    }
}

struct OpenAiResponsesSseReader {
    response: OpenAiResponsesResponse,
    buffer: Vec<u8>,
    finished: bool,
}

impl OpenAiResponsesSseReader {
    fn new(response: OpenAiResponsesResponse) -> Self {
        Self {
            response,
            buffer: Vec::new(),
            finished: false,
        }
    }

    async fn next_event(
        &mut self,
        signal: Option<&crate::CancellationToken>,
    ) -> Result<Option<String>> {
        loop {
            if let Some((frame_end, delimiter_len)) = find_responses_sse_frame_end(&self.buffer) {
                let frame = self.buffer.drain(..frame_end).collect::<Vec<_>>();
                self.buffer.drain(..delimiter_len);
                if let Some(data) = responses_sse_frame_data(&String::from_utf8_lossy(&frame)) {
                    return Ok(Some(data));
                }
                continue;
            }
            if self.finished {
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                let frame = String::from_utf8_lossy(&self.buffer).into_owned();
                self.buffer.clear();
                return Ok(responses_sse_frame_data(&frame));
            }
            match self.response.next_chunk(signal).await? {
                Some(chunk) => self.buffer.extend_from_slice(&chunk),
                None => self.finished = true,
            }
        }
    }
}

fn find_responses_sse_frame_end(buffer: &[u8]) -> Option<(usize, usize)> {
    for index in 0..buffer.len() {
        let Some(first_end) = responses_sse_line_ending_len(buffer, index) else {
            continue;
        };
        let second_start = index + first_end;
        if let Some(second_end) = responses_sse_line_ending_len(buffer, second_start) {
            return Some((index, first_end + second_end));
        }
    }
    None
}

fn responses_sse_line_ending_len(buffer: &[u8], index: usize) -> Option<usize> {
    match buffer.get(index) {
        Some(b'\n') => Some(1),
        Some(b'\r') if buffer.get(index + 1) == Some(&b'\n') => Some(2),
        Some(b'\r') => Some(1),
        _ => None,
    }
}

fn responses_sse_frame_data(frame: &str) -> Option<String> {
    let data = frame
        .trim_start_matches('\u{feff}')
        .split(['\r', '\n'])
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|line| line.strip_prefix(' ').unwrap_or(line))
        .collect::<Vec<_>>();
    (!data.is_empty()).then(|| data.join("\n"))
}

/// Apply Pi's transcript repair rules that fit the current message contract.
/// The richer Pi transform also carries provider identity, multimodal tool output,
/// and per-message system updates; those need fields that `Message` does not have.
fn prepare_responses_messages(messages: &[Message]) -> Vec<Message> {
    fn close_pending_tool_calls(
        result: &mut Vec<Message>,
        pending_tool_calls: &mut Vec<ToolCall>,
        existing_tool_result_ids: &mut BTreeSet<String>,
    ) {
        if !pending_tool_calls.is_empty() {
            for call in pending_tool_calls.iter() {
                if !existing_tool_result_ids.contains(&call.id) {
                    result.push(Message::ToolResult {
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
    }

    let mut result = Vec::with_capacity(messages.len());
    let mut pending_tool_calls = Vec::<ToolCall>::new();
    let mut existing_tool_result_ids = BTreeSet::<String>::new();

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
                    pending_tool_calls.clone_from(tool_calls);
                    existing_tool_result_ids.clear();
                }
                result.push(message.clone());
            }
            Message::UserWithImages { text, images, .. }
                if text.is_empty() && images.is_empty() =>
            {
                // Pi's Responses converter drops a user block list with no content.
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                continue;
            }
            Message::User(_)
            | Message::UserAt { .. }
            | Message::UserWithImages { .. }
            | Message::Developer { .. } => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                result.push(message.clone());
            }
            Message::ToolResult { id, .. } => {
                existing_tool_result_ids.insert(id.clone());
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

#[derive(Default)]
struct PartialToolCall {
    call_id: String,
    item_id: String,
    name: String,
    arguments: String,
    is_custom: bool,
    grammar_input: Option<GrammarToolInputBuffer>,
}

fn partial_tool_identity(partial: &PartialToolCall) -> Option<(String, String)> {
    if partial.call_id.is_empty() || partial.name.is_empty() {
        return None;
    }
    let id = if partial.item_id.is_empty() {
        partial.call_id.clone()
    } else {
        format!("{}|{}", partial.call_id, partial.item_id)
    };
    Some((id, partial.name.clone()))
}

fn emit_tool_call_start<E>(
    content_index: usize,
    partial: &PartialToolCall,
    started_indexes: &mut BTreeSet<usize>,
    on_stream_event: &mut E,
) -> Result<()>
where
    E: FnMut(AssistantStreamEvent) -> Result<()>,
{
    if let Some((id, name)) = partial_tool_identity(partial)
        && started_indexes.insert(content_index)
    {
        on_stream_event(AssistantStreamEvent::ToolCallStart {
            content_index,
            id,
            name,
            arguments: partial.arguments.clone(),
        })?;
    }
    Ok(())
}

fn event_index(payload: &Value) -> Result<usize> {
    payload
        .get("output_index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .context("OpenAI Responses event is missing a valid output_index")
}

fn merge_partial_tool_call(
    partial: &mut PartialToolCall,
    item: &Value,
    grammar_tool_input_properties: &BTreeMap<String, String>,
) -> Result<()> {
    if let Some(value) = item.get("call_id").and_then(Value::as_str) {
        partial.call_id = value.to_owned();
    }
    if let Some(value) = item.get("id").and_then(Value::as_str) {
        partial.item_id = value.to_owned();
    }
    if let Some(value) = item.get("name").and_then(Value::as_str) {
        partial.name = value.to_owned();
    }
    match item.get("type").and_then(Value::as_str) {
        Some("custom_tool_call") => {
            partial.is_custom = true;
            if partial.grammar_input.is_none() {
                let input_property = grammar_tool_input_properties
                    .get(&partial.name)
                    .map(String::as_str)
                    .unwrap_or("input");
                let initial_input = match item.get("input") {
                    Some(Value::String(input)) => input.as_str(),
                    Some(Value::Null) | None => "",
                    Some(other) => {
                        bail!("OpenAI Responses custom tool input must be a string, got {other}")
                    }
                };
                let mut buffer = GrammarToolInputBuffer::default();
                if let Some(json_delta) = append_grammar_tool_input_json_delta(
                    &mut buffer,
                    input_property,
                    initial_input,
                )? {
                    partial.arguments.push_str(&json_delta);
                }
                partial.grammar_input = Some(buffer);
            }
        }
        Some("function_call") => {
            if let Some(value) = item.get("arguments").and_then(Value::as_str)
                && !value.is_empty()
            {
                partial.arguments = value.to_owned();
            }
        }
        _ => {}
    }
    Ok(())
}

fn response_tool_call(
    item: &Value,
    partial: Option<&PartialToolCall>,
    grammar_tool_input_properties: &BTreeMap<String, String>,
) -> Result<ToolCall> {
    let is_custom = item.get("type").and_then(Value::as_str) == Some("custom_tool_call")
        || partial.is_some_and(|partial| partial.is_custom);
    let call_id = item
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            partial
                .map(|call| call.call_id.as_str())
                .filter(|id| !id.is_empty())
        })
        .with_context(|| {
            if is_custom {
                "OpenAI Responses custom tool call is missing call_id"
            } else {
                "OpenAI Responses function call is missing call_id"
            }
        })?;
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            partial
                .map(|call| call.name.as_str())
                .filter(|name| !name.is_empty())
        })
        .with_context(|| {
            if is_custom {
                "OpenAI Responses custom tool call is missing name"
            } else {
                "OpenAI Responses function call is missing name"
            }
        })?;
    if is_custom {
        let input_property = grammar_tool_input_properties
            .get(name)
            .map(String::as_str)
            .unwrap_or("input");
        let final_input = match item.get("input") {
            Some(Value::String(input)) => Some(input.as_str()),
            Some(Value::Null) | None => None,
            Some(other) => {
                bail!("OpenAI Responses custom tool input must be a string, got {other}")
            }
        };
        let mut buffer = partial
            .and_then(|partial| partial.grammar_input.clone())
            .unwrap_or_default();
        let mut serialized_arguments = partial
            .map(|partial| partial.arguments.clone())
            .unwrap_or_default();
        if let Some(json_delta) =
            close_grammar_tool_input_json(&mut buffer, input_property, final_input)?
        {
            serialized_arguments.push_str(&json_delta);
        }
        let (input, arguments_error) = if serialized_arguments.is_empty() {
            (json!({(input_property): buffer.input()}), None)
        } else {
            parse_tool_call_arguments(&serialized_arguments)
        };
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .or_else(|| {
                partial
                    .map(|partial| partial.item_id.as_str())
                    .filter(|id| !id.is_empty())
            });
        let id = item_id.map_or_else(
            || call_id.to_owned(),
            |item_id| format!("{call_id}|{item_id}"),
        );
        return Ok(ToolCall {
            id,
            name: name.to_owned(),
            input,
            arguments_error,
        });
    }
    let arguments = item
        .get("arguments")
        .filter(|arguments| !arguments.is_null());
    let (input, arguments_error) = match arguments {
        Some(Value::String(arguments)) if !arguments.trim().is_empty() => {
            parse_tool_call_arguments(arguments)
        }
        Some(Value::Object(_) | Value::Array(_))
        | Some(Value::Bool(_))
        | Some(Value::Number(_)) => {
            normalize_tool_call_arguments(arguments.expect("matched Some").clone())
        }
        Some(Value::String(_)) | Some(Value::Null) | None => {
            if let Some(arguments) = partial.map(|call| call.arguments.as_str())
                && !arguments.trim().is_empty()
            {
                parse_tool_call_arguments(arguments)
            } else {
                (json!({}), None)
            }
        }
    };
    let item_id = item
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            partial
                .map(|call| call.item_id.as_str())
                .filter(|id| !id.is_empty())
        });
    let id = item_id.map_or_else(
        || call_id.to_owned(),
        |item_id| format!("{call_id}|{item_id}"),
    );
    Ok(ToolCall {
        id,
        name: name.to_owned(),
        input,
        arguments_error,
    })
}

fn finish_partial_response_tool_calls(
    partial_calls: &mut BTreeMap<usize, PartialToolCall>,
    calls: &mut BTreeMap<usize, ToolCall>,
    content: &mut BTreeMap<usize, PiAssistantContent>,
    grammar_tool_input_properties: &BTreeMap<String, String>,
) {
    for (index, partial) in std::mem::take(partial_calls) {
        if partial.call_id.is_empty() || partial.name.is_empty() {
            continue;
        }
        let item_type = if partial.is_custom {
            "custom_tool_call"
        } else {
            "function_call"
        };
        let item = json!({
            "type": item_type,
            "id": partial.item_id.as_str(),
            "call_id": partial.call_id.as_str(),
            "name": partial.name.as_str(),
            "arguments": ""
        });
        let Ok(call) = response_tool_call(&item, Some(&partial), grammar_tool_input_properties)
        else {
            continue;
        };
        content.insert(index, response_tool_content(&call, &item));
        calls.insert(index, call);
    }
}

pub(super) fn response_message_text(item: &Value) -> String {
    // Message exposes one text string, so output/refusal blocks are flattened;
    // annotations are outside Pi's current assistant content contract.
    item.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| match block.get("type").and_then(Value::as_str) {
            Some("output_text") => block.get("text").and_then(Value::as_str),
            Some("refusal") => block.get("refusal").and_then(Value::as_str),
            _ => None,
        })
        .collect()
}

pub(super) fn response_text_content(item: &Value, text: String) -> PiAssistantContent {
    PiAssistantContent::Text(PiTextContent {
        text,
        text_signature: response_text_signature(item),
    })
}

/// Convert Pi's rich tool result content to the Responses output shape.
/// Older Vanora session records only have the flattened text projection.
pub(super) fn response_tool_result_output(
    legacy_content: &str,
    replay: Option<&PiToolResultMessage>,
    supports_images: bool,
) -> Value {
    if !supports_images && let Some(message) = replay {
        let mut text_blocks = Vec::new();
        let mut previous_was_placeholder = false;
        for block in &message.content {
            match block {
                PiInputContent::Image(_) => {
                    if !previous_was_placeholder {
                        text_blocks.push(NON_VISION_TOOL_IMAGE_PLACEHOLDER);
                    }
                    previous_was_placeholder = true;
                }
                PiInputContent::Text(text) => {
                    text_blocks.push(text.text.as_str());
                    previous_was_placeholder = text.text == NON_VISION_TOOL_IMAGE_PLACEHOLDER;
                }
            }
        }
        let text = text_blocks.join("\n");
        return Value::String(if !text.trim().is_empty() {
            text
        } else {
            "(no tool output)".to_owned()
        });
    }

    let text = replay.map_or_else(
        || legacy_content.to_owned(),
        |message| {
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    PiInputContent::Text(text) => Some(text.text.as_str()),
                    PiInputContent::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        },
    );
    let images = replay
        .into_iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            PiInputContent::Image(image) => Some(image),
            PiInputContent::Text(_) => None,
        })
        .collect::<Vec<_>>();
    let has_text = !text.trim().is_empty();

    if supports_images && !images.is_empty() {
        let mut output = Vec::with_capacity(images.len() + usize::from(has_text));
        if has_text {
            output.push(json!({"type": "input_text", "text": text}));
        }
        output.extend(images.into_iter().map(|image| {
            json!({
                "type": "input_image",
                "detail": "auto",
                "image_url": format!("data:{};base64,{}", image.mime_type, image.data)
            })
        }));
        return Value::Array(output);
    }

    Value::String(if has_text {
        text
    } else if !images.is_empty() {
        "(see attached image)".to_owned()
    } else {
        "(no tool output)".to_owned()
    })
}

/// Serialize an assistant transcript for a Responses request while retaining
/// ordered Pi content and replay data only when it belongs to this exact model.
/// The legacy projections remain the fallback for sessions written before the
/// structured replay record was added.
pub(super) struct ResponseAssistantInputItemsParams<'a> {
    pub(super) message_index: usize,
    pub(super) text: &'a str,
    pub(super) tool_calls: &'a [ToolCall],
    pub(super) replay: Option<&'a crate::model::PiAssistantMessage>,
    pub(super) provider: &'a str,
    pub(super) api: &'a str,
    pub(super) model: &'a str,
    pub(super) grammar_tool_input_properties: &'a BTreeMap<String, String>,
}

pub(super) fn response_assistant_input_items(
    params: ResponseAssistantInputItemsParams<'_>,
) -> Result<Vec<Value>> {
    let ResponseAssistantInputItemsParams {
        message_index,
        text,
        tool_calls,
        replay,
        provider,
        api,
        model,
        grammar_tool_input_properties,
    } = params;
    let mut output = Vec::new();
    let Some(replay) = replay else {
        if !text.is_empty() {
            output.push(response_text_input_item(message_index, 0, text, None));
        }
        for call in tool_calls {
            output.push(response_tool_input_item(ResponseToolInputItemParams {
                id: &call.id,
                name: &call.name,
                input: &call.input,
                namespace: None,
                same_model: true,
                foreign_source: false,
                provider,
                grammar_tool_input_properties,
            })?);
        }
        return Ok(output);
    };

    let same_provider_and_api = replay.provider == provider && replay.api == api;
    let same_model = same_provider_and_api && replay.model == model;
    let mut text_index = 0;
    for block in &replay.content {
        match block {
            PiAssistantContent::Thinking(block) if same_model => {
                if let Some(signature) = block
                    .thinking_signature
                    .as_deref()
                    .filter(|signature| !signature.is_empty())
                {
                    output.push(
                        serde_json::from_str::<Value>(signature)
                            .context("parse OpenAI Responses reasoning replay item")?,
                    );
                }
            }
            PiAssistantContent::Thinking(_) => {}
            PiAssistantContent::Text(block) => {
                let signature = same_model
                    .then_some(block.text_signature.as_deref())
                    .flatten();
                output.push(response_text_input_item(
                    message_index,
                    text_index,
                    &block.text,
                    signature,
                ));
                text_index += 1;
            }
            PiAssistantContent::ToolCall(call) => {
                let input = Value::Object(call.arguments.clone());
                output.push(response_tool_input_item(ResponseToolInputItemParams {
                    id: &call.id,
                    name: &call.name,
                    input: &input,
                    namespace: call.namespace.as_deref().filter(|_| same_model),
                    same_model,
                    foreign_source: !same_provider_and_api,
                    provider,
                    grammar_tool_input_properties,
                })?);
            }
        }
    }
    Ok(output)
}

fn response_text_input_item(
    message_index: usize,
    text_index: usize,
    text: &str,
    signature: Option<&str>,
) -> Value {
    let parsed_signature = parse_response_text_signature(signature);
    let fallback_id = if text_index == 0 {
        format!("msg_pi_{message_index}")
    } else {
        format!("msg_pi_{message_index}_{text_index}")
    };
    let mut id = parsed_signature
        .as_ref()
        .map(|(id, _)| id)
        .filter(|id| !id.is_empty())
        .cloned()
        .unwrap_or(fallback_id);
    if id.encode_utf16().count() > 64 {
        id = format!("msg_{}", responses_short_hash(&id));
    }
    let mut item = json!({
        "type": "message",
        "id": id,
        "role": "assistant",
        "status": "completed",
        "content": [{
            "type": "output_text",
            "text": text,
            "annotations": []
        }]
    });
    if let Some(phase) = parsed_signature.and_then(|(_, phase)| phase) {
        item["phase"] = json!(phase);
    }
    item
}

fn parse_response_text_signature(signature: Option<&str>) -> Option<(String, Option<String>)> {
    let signature = signature.filter(|signature| !signature.is_empty())?;
    if signature.starts_with('{')
        && let Ok(value) = serde_json::from_str::<Value>(signature)
        && value.get("v").and_then(Value::as_f64) == Some(1.0)
        && let Some(id) = value.get("id").and_then(Value::as_str)
    {
        let phase = value
            .get("phase")
            .and_then(Value::as_str)
            .filter(|phase| matches!(*phase, "commentary" | "final_answer"))
            .map(str::to_owned);
        return Some((id.to_owned(), phase));
    }
    Some((signature.to_owned(), None))
}

struct ResponseToolInputItemParams<'a> {
    id: &'a str,
    name: &'a str,
    input: &'a Value,
    namespace: Option<&'a str>,
    same_model: bool,
    foreign_source: bool,
    provider: &'a str,
    grammar_tool_input_properties: &'a BTreeMap<String, String>,
}

fn response_tool_input_item(params: ResponseToolInputItemParams<'_>) -> Result<Value> {
    let ResponseToolInputItemParams {
        id,
        name,
        input,
        namespace,
        same_model,
        foreign_source,
        provider,
        grammar_tool_input_properties,
    } = params;
    let (call_id, source_item_id) = split_response_replay_tool_call_id(provider, id);
    let input_property = grammar_tool_input_properties.get(name);
    let mut item_id = match source_item_id {
        Some(item_id) if same_model => Some(item_id.to_owned()),
        Some(item_id) if foreign_source => Some(format!("fc_{}", responses_short_hash(item_id))),
        _ => None,
    };

    if let Some(item_id_value) = item_id.as_mut() {
        let valid_prefix = if input_property.is_some() {
            item_id_value.starts_with("ctc_")
        } else {
            item_id_value.starts_with("fc_")
        };
        if !valid_prefix {
            item_id = None;
        }
    }

    if let Some(input_property) = input_property {
        let raw_input = get_grammar_tool_input(name, input, input_property)?;
        let mut item = json!({
            "type": "custom_tool_call",
            "call_id": normalize_responses_id(call_id),
            "name": name,
            "input": raw_input
        });
        if let Some(item_id) = item_id {
            item["id"] = json!(normalize_responses_custom_item_id(&item_id));
        }
        if let Some(namespace) = namespace {
            item["namespace"] = json!(namespace);
        }
        Ok(item)
    } else {
        let mut item = json!({
            "type": "function_call",
            "call_id": normalize_responses_id(call_id),
            "name": name,
            "arguments": input.to_string()
        });
        if let Some(item_id) = item_id {
            item["id"] = json!(normalize_responses_item_id(&item_id));
        }
        if let Some(namespace) = namespace {
            item["namespace"] = json!(namespace);
        }
        Ok(item)
    }
}

fn split_response_replay_tool_call_id<'a>(
    provider: &str,
    id: &'a str,
) -> (&'a str, Option<&'a str>) {
    if provider == "azure" {
        id.split_once('|')
            .map_or((id, None), |(call_id, item_id)| (call_id, Some(item_id)))
    } else {
        split_responses_tool_call_id(provider, id)
    }
}

/// Append later system messages and tool changes at their transcript position.
///
/// Tool additions ride `additional_tools` or a tool-search pair depending on model
/// support (openai-responses-shared.ts:167-174, 236-296).
#[derive(Clone)]
pub(super) struct ResponsesToolOptions {
    pub(super) supports_strict_mode: bool,
    pub(super) supports_openai_grammar_tools: bool,
    pub(super) default_strict_marker: Value,
}

pub(crate) fn append_mid_convo_items(
    input: &mut Vec<Value>,
    instruction_role: &str,
    model: &str,
    compat: Option<&Value>,
    updates: &[super::request::MidConvoUpdate],
    tool_options: ResponsesToolOptions,
) -> Result<()> {
    let tool_support = responses_tool_support(compat);
    // The caller inserts the initial loadout as an `additional_tools` item in
    // `input`, so a later batch must announce that it is incremental.
    let mut declared_additional_tools = input
        .iter()
        .any(|item| item.get("type").and_then(Value::as_str) == Some("additional_tools"));
    let mut unavailable: Vec<String> = Vec::new();
    for update in updates {
        let added_names = update
            .tools_added
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect::<Vec<_>>();
        for name in &added_names {
            unavailable.retain(|existing| existing != name);
        }
        if !update.tools_added.is_empty() {
            match tool_support {
                ResponsesToolSupport::Changes => {
                    if declared_additional_tools {
                        input.push(json!({
                            "role": instruction_role,
                            "content": render_incremental_tools_notice(&unavailable)
                        }));
                    }
                    declared_additional_tools = true;
                    input.push(json!({
                        "type": "additional_tools",
                        "role": "developer",
                        "tools": responses_tool_declarations(
                            &update.tools_added,
                            false,
                            tool_options.supports_strict_mode,
                            tool_options.supports_openai_grammar_tools,
                            tool_options.default_strict_marker.clone(),
                        )?
                    }));
                }
                ResponsesToolSupport::Additions => {
                    let query = added_names.join(" ");
                    let call_id = format!(
                        "pi_tool_load_{}",
                        responses_short_hash(&format!("{model}:{query}"))
                    );
                    input.push(json!({
                        "type": "tool_search_call",
                        "call_id": call_id,
                        "execution": "client",
                        "status": "completed",
                        "arguments": {"query": query, "limit": added_names.len()}
                    }));
                    input.push(json!({
                        "type": "tool_search_output",
                        "call_id": call_id,
                        "execution": "client",
                        "status": "completed",
                        "tools": responses_tool_declarations(
                            &update.tools_added,
                            true,
                            tool_options.supports_strict_mode,
                            tool_options.supports_openai_grammar_tools,
                            tool_options.default_strict_marker.clone(),
                        )?
                    }));
                }
                ResponsesToolSupport::None => {}
            }
        }
        let mut text = super::render_mid_convo_update(update);
        let removed = update
            .tools_removed
            .iter()
            .filter(|name| !added_names.iter().any(|added| added == &name.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        if !removed.is_empty() {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&render_tool_removal_notice(&removed));
            unavailable.extend(removed);
        }
        if !text.is_empty() {
            input.push(json!({"role": instruction_role, "content": text}));
        }
    }
    Ok(())
}

/// Convert neutral Pi tool declarations into the Responses tool shape.
fn responses_tool_declarations(
    declarations: &[Value],
    defer_loading: bool,
    supports_strict_mode: bool,
    supports_openai_grammar_tools: bool,
    default_strict_marker: Value,
) -> Result<Vec<Value>> {
    let tools = declarations
        .iter()
        .map(super::tool_spec_from_declaration)
        .collect::<Result<Vec<_>>>()?;
    let mut definitions = responses_tool_definitions(
        &tools,
        supports_strict_mode,
        supports_openai_grammar_tools,
        default_strict_marker,
    )?;
    if defer_loading {
        // Pi marks only the search results as deferred, so the model must load
        // them through tool search before calling them (openai-responses-shared.ts:456-469).
        for tool in &mut definitions {
            tool["defer_loading"] = json!(true);
        }
    }
    Ok(definitions)
}

/// Convert neutral tool specifications into the Responses tool shape. The
/// default strict marker is provider-specific (`false` for OpenAI/Azure and
/// `null` for Codex).
pub(super) fn responses_tool_definitions(
    tools: &[ToolSpec],
    supports_strict_mode: bool,
    supports_openai_grammar_tools: bool,
    default_strict_marker: Value,
) -> Result<Vec<Value>> {
    tools
        .iter()
        .map(|tool| {
            if let Some(grammar) =
                resolve_grammar_constrained_sampling(tool, supports_openai_grammar_tools)?
            {
                return Ok(json!({
                    "type": "custom",
                    "name": tool.name,
                    "description": tool.description,
                    "format": {
                        "type": "grammar",
                        "syntax": grammar.syntax,
                        "definition": grammar.definition
                    }
                }));
            }
            let (parameters, strict) = resolve_json_schema_tool_sampling(
                tool,
                supports_strict_mode,
                default_strict_marker.clone(),
            )?;
            let mut definition = json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": parameters
            });
            if let Some(strict) = strict {
                definition["strict"] = strict;
            }
            Ok(definition)
        })
        .collect()
}

/// How the target model accepts mid-conversation tool additions,
/// mirroring `getResponsesToolSupport` (openai-responses-shared.ts:167-174).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ResponsesToolSupport {
    None,
    Additions,
    Changes,
}

pub(super) fn responses_tool_support(compat: Option<&Value>) -> ResponsesToolSupport {
    let flag = |name: &str| {
        compat
            .and_then(|compat| compat.get(name))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    if flag("supportsMidConvoSystemMessages") && flag("supportsAdditionalTools") {
        return ResponsesToolSupport::Changes;
    }
    if flag("supportsToolSearch") {
        return ResponsesToolSupport::Additions;
    }
    ResponsesToolSupport::None
}

/// Guidance that precedes every `additional_tools` item after the first.
fn render_incremental_tools_notice(unavailable: &[String]) -> String {
    const NOTICE: &str = "This is an incremental tools update. Previously declared tools remain available unless explicitly marked unavailable. A tool declared again here is available again, and its latest definition replaces the earlier one.";
    if unavailable.is_empty() {
        NOTICE.to_owned()
    } else {
        format!("{NOTICE}\nStill unavailable: {}.", unavailable.join(", "))
    }
}

fn render_tool_removal_notice(names: &[String]) -> String {
    let mut notice = String::from("The following tools are no longer available. Do not call them:");
    for name in names {
        notice.push_str("\n- ");
        notice.push_str(name);
    }
    notice
}

fn responses_short_hash(input: &str) -> String {
    let mut h1 = 0xdead_beefu32;
    let mut h2 = 0x41c6_ce57u32;
    for character in input.encode_utf16() {
        let character = u32::from(character);
        h1 = (h1 ^ character).wrapping_mul(2_654_435_761);
        h2 = (h2 ^ character).wrapping_mul(1_597_334_677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h2 ^ (h2 >> 13)).wrapping_mul(3_266_489_909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h1 ^ (h1 >> 13)).wrapping_mul(3_266_489_909);
    format!("{}{}", base36(h2), base36(h1))
}

fn base36(mut value: u32) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_owned();
    }
    let mut output = Vec::new();
    while value > 0 {
        output.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    output.reverse();
    String::from_utf8(output).expect("base36 digits are valid UTF-8")
}

pub(super) fn response_text_signature(item: &Value) -> Option<String> {
    let id = item.get("id").and_then(Value::as_str)?;
    let mut signature = format!("{{\"v\":1,\"id\":{}", serde_json::to_string(id).ok()?);
    if let Some(phase @ ("commentary" | "final_answer")) = item.get("phase").and_then(Value::as_str)
    {
        signature.push_str(&format!(
            ",\"phase\":{}",
            serde_json::to_string(phase).ok()?
        ));
    }
    signature.push('}');
    Some(signature)
}

pub(super) fn response_thinking_content(
    item: &Value,
    fallback: &str,
) -> Result<PiAssistantContent> {
    let summary = response_item_text_list(item, "summary");
    let content = response_item_text_list(item, "content");
    let thinking = if !summary.is_empty() {
        summary
    } else if !content.is_empty() {
        content
    } else {
        fallback.to_owned()
    };
    Ok(PiAssistantContent::Thinking(PiThinkingContent {
        thinking,
        thinking_signature: Some(
            serde_json::to_string(item).context("serialize OpenAI Responses reasoning item")?,
        ),
        redacted: item.get("redacted").and_then(Value::as_bool),
    }))
}

pub(super) fn response_tool_content(call: &ToolCall, item: &Value) -> PiAssistantContent {
    PiAssistantContent::ToolCall(PiToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: call.input.as_object().cloned().unwrap_or_default(),
        thought_signature: None,
        namespace: item
            .get("namespace")
            .and_then(Value::as_str)
            .map(str::to_owned),
        arguments_error: call.arguments_error.clone(),
    })
}

pub(super) fn backfill_response_reasoning_signatures(
    content: &mut BTreeMap<usize, PiAssistantContent>,
    response: &Value,
) {
    let Some(output) = response.get("output").and_then(Value::as_array) else {
        return;
    };
    for item in output {
        if item.get("type").and_then(Value::as_str) != Some("reasoning") {
            continue;
        }
        let Some(item_id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(encrypted_content) = item
            .get("encrypted_content")
            .filter(|value| openai_js_truthy(value))
        else {
            continue;
        };
        // Pi indexes streamed reasoning blocks by item.id, rather than assuming
        // output_index is the terminal response.output array position.
        let matching_index = content.iter().find_map(|(index, entry)| {
            let PiAssistantContent::Thinking(block) = entry else {
                return None;
            };
            let signature = block.thinking_signature.as_deref()?;
            let stored_item = serde_json::from_str::<Value>(signature).ok()?;
            (stored_item.get("id").and_then(Value::as_str) == Some(item_id)).then_some(*index)
        });
        let Some(PiAssistantContent::Thinking(block)) =
            matching_index.and_then(|index| content.get_mut(&index))
        else {
            continue;
        };
        let Some(signature) = block.thinking_signature.as_deref() else {
            continue;
        };
        let Ok(mut stored_item) = serde_json::from_str::<Value>(signature) else {
            continue;
        };
        let Some(stored_object) = stored_item.as_object_mut() else {
            continue;
        };
        if stored_object
            .get("encrypted_content")
            .is_some_and(openai_js_truthy)
        {
            continue;
        }
        stored_object.insert("encrypted_content".to_owned(), encrypted_content.clone());
        if let Ok(signature) = serde_json::to_string(&stored_item) {
            block.thinking_signature = Some(signature);
        }
    }
}

fn response_item_text_list(item: &Value, key: &str) -> String {
    item.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn raw_responses_stop_reason(
    status: Option<&str>,
    incomplete_reason: Option<&str>,
) -> Option<String> {
    match (
        status,
        incomplete_reason.filter(|reason| !reason.is_empty()),
    ) {
        (status, Some(reason)) => Some(format!("{}.{reason}", status.unwrap_or("undefined"))),
        (Some(status), None) => Some(status.to_owned()),
        (None, _) => None,
    }
}

fn set_final_text<F>(
    index: usize,
    final_text: String,
    text_by_index: &mut BTreeMap<usize, String>,
    text_delta_indexes: &BTreeSet<usize>,
    finalized_text_indexes: &mut BTreeSet<usize>,
    on_text: &mut F,
) -> Result<()>
where
    F: FnMut(&str) -> Result<()>,
{
    if !text_delta_indexes.contains(&index)
        && !finalized_text_indexes.contains(&index)
        && !final_text.is_empty()
    {
        on_text(&final_text)?;
    }
    text_by_index.insert(index, final_text);
    finalized_text_indexes.insert(index);
    Ok(())
}

fn responses_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Any | ToolChoice::Required => json!("required"),
        ToolChoice::Function { name } => json!({"type": "function", "name": name}),
    }
}

/// Resolve Pi's constrained JSON-schema sampling request for OpenAI-compatible
/// tool definitions. `None` for `strict` means the provider must not receive
/// the field, because the model does not support strict mode. Providers supply
/// the marker a non-strict tool carries, `false` for every Responses and Chat
/// Completions provider here.
///
/// A tool that prefers strict sampling but whose schema has no strict form
/// (the `not` the edit tool uses to keep its two text forms apart) is sent as a
/// non-strict tool with that marker. Leaving the field out instead would leave
/// it to the Responses API, which defaults to strict, compiles the schema under
/// the strict limits and rejects the request ("Unimplemented keys: [\"not\"]").
pub(super) fn resolve_json_schema_tool_sampling(
    tool: &ToolSpec,
    supports_strict_mode: bool,
    default_strict_marker: Value,
) -> Result<(Value, Option<Value>)> {
    match tool.constrained_sampling.as_ref() {
        None | Some(ConstrainedSampling::Grammar { .. }) => Ok((
            tool.input_schema.clone(),
            supports_strict_mode.then_some(default_strict_marker),
        )),
        Some(ConstrainedSampling::JsonSchema { strict }) => {
            if !supports_strict_mode {
                if *strict == StrictSampling::Require {
                    bail!(
                        "Tool {:?} requires JSON-schema constrained sampling, but strict tools are unsupported",
                        tool.name
                    );
                }
                return Ok((tool.input_schema.clone(), None));
            }

            match make_strict_json_schema(&tool.input_schema) {
                Ok(parameters) => Ok((parameters, Some(Value::Bool(true)))),
                Err(_error) if *strict == StrictSampling::Prefer => {
                    Ok((tool.input_schema.clone(), Some(default_strict_marker)))
                }
                Err(error) => bail!(
                    "Tool {:?} requires JSON-schema constrained sampling, but {error}",
                    tool.name
                ),
            }
        }
    }
}

struct ApplyResponsesOptionsParams<'a> {
    request_body: &'a mut Value,
    provider: &'a str,
    supports_reasoning: bool,
    thinking_level_map: Option<&'a BTreeMap<String, Option<String>>>,
    compat: Option<&'a Value>,
    options: &'a ProviderRequestOptions,
    is_chatgpt_sign_in: bool,
    configuration_update_effort: Option<&'a str>,
}

fn apply_responses_options(params: ApplyResponsesOptionsParams<'_>) -> Result<()> {
    let ApplyResponsesOptionsParams {
        request_body,
        provider,
        supports_reasoning,
        thinking_level_map,
        compat,
        options,
        is_chatgpt_sign_in,
        configuration_update_effort,
    } = params;
    if let Some(service_tier) = options.service_tier.as_deref() {
        request_body["service_tier"] = json!(service_tier);
    }
    let retention = resolve_responses_cache_retention(options);
    let prompt_cache_key_mode = compat
        .and_then(|compat| compat.get("promptCacheKeyMode"))
        .and_then(Value::as_str)
        .unwrap_or("auto");
    if retention != CacheRetention::None
        && prompt_cache_key_mode != "disabled"
        && let Some(session_id) = options.session_id.as_deref()
    {
        request_body["prompt_cache_key"] = json!(clamp_responses_prompt_cache_key(session_id));
    }

    if !is_chatgpt_sign_in {
        let supports_long_retention = compat
            .and_then(|compat| compat.get("supportsLongCacheRetention"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let supports_explicit_cache_mode = compat
            .and_then(|compat| compat.get("supportsExplicitPromptCacheMode"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if supports_explicit_cache_mode {
            match retention {
                CacheRetention::None => {
                    request_body["prompt_cache_options"] = json!({"mode": "explicit"});
                }
                CacheRetention::Long if supports_long_retention => {
                    request_body["prompt_cache_options"] = json!({"ttl": "30m"});
                }
                CacheRetention::Short | CacheRetention::Long => {}
            }
        } else if retention == CacheRetention::Long && supports_long_retention {
            request_body["prompt_cache_retention"] = json!("24h");
        }
    }

    if supports_reasoning {
        let reasoning_summary = options
            .reasoning_summary
            .as_deref()
            .filter(|summary| !summary.is_empty());
        let requested_reasoning = options
            .reasoning
            .or_else(|| reasoning_summary.map(|_| ThinkingLevel::Medium));
        let effort = if configuration_update_effort.is_some() {
            Some(CONFIGURATION_UPDATE_REQUEST_EFFORT.to_owned())
        } else if options.reasoning.is_none() && reasoning_summary.is_some() {
            // Pi uses the literal medium effort when a summary alone enables
            // reasoning; it does not resolve this fallback through the model map.
            Some("medium".to_owned())
        } else {
            requested_reasoning
                .and_then(|requested| clamp_responses_reasoning(requested, thinking_level_map))
        };
        if let Some(effort) = effort {
            request_body["reasoning"] = json!({
                "effort": effort,
                "summary": reasoning_summary.unwrap_or("auto")
            });
            request_body["include"] = json!(["reasoning.encrypted_content"]);
        } else if provider != "github-copilot"
            && !matches!(
                thinking_level_map.and_then(|map| map.get("off")),
                Some(None)
            )
        {
            let off = thinking_level_map
                .and_then(|map| map.get("off"))
                .and_then(Option::as_deref)
                .unwrap_or("none");
            request_body["reasoning"] = json!({"effort": off});
        }
        if provider == "xai" {
            request_body["include"] = json!(["reasoning.encrypted_content"]);
        }
    }

    if let Some(sampling_params) = &options.sampling_params {
        let body = request_body
            .as_object_mut()
            .context("OpenAI Responses request payload must be a JSON object")?;
        for (name, value) in sampling_params {
            body.insert(name.clone(), value.clone());
        }
    }
    Ok(())
}

fn responses_configuration_update_effort(
    compat: Option<&Value>,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
    options: &ProviderRequestOptions,
    is_chatgpt_sign_in: bool,
) -> Option<String> {
    if is_chatgpt_sign_in
        || compat
            .and_then(|compat| compat.get("supportsMidConvoEffort"))
            .and_then(Value::as_bool)
            != Some(true)
    {
        return None;
    }
    options
        .reasoning
        .and_then(|requested| clamp_responses_reasoning(requested, thinking_level_map))
}

fn resolve_responses_cache_retention(options: &ProviderRequestOptions) -> CacheRetention {
    if let Some(retention) = options.cache_retention {
        return retention;
    }
    let configured = options
        .env
        .as_ref()
        .and_then(|env| env.get("VANORA_CACHE_RETENTION"))
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| {
            std::env::var("VANORA_CACHE_RETENTION")
                .ok()
                .filter(|value| !value.is_empty())
        });
    if let Some(configured) = configured.as_deref() {
        return match configured {
            "none" => CacheRetention::None,
            "long" => CacheRetention::Long,
            _ => CacheRetention::Short,
        };
    }
    let pi_configured = options
        .env
        .as_ref()
        .and_then(|env| env.get("PI_CACHE_RETENTION"))
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| {
            std::env::var("PI_CACHE_RETENTION")
                .ok()
                .filter(|value| !value.is_empty())
        });
    if pi_configured.as_deref() == Some("long") {
        CacheRetention::Long
    } else {
        CacheRetention::Short
    }
}

fn clamp_responses_prompt_cache_key(value: &str) -> String {
    value.chars().take(64).collect()
}

fn clamp_responses_reasoning(
    requested: ThinkingLevel,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
) -> Option<String> {
    let levels = [
        ThinkingLevel::Minimal,
        ThinkingLevel::Low,
        ThinkingLevel::Medium,
        ThinkingLevel::High,
        ThinkingLevel::Xhigh,
        ThinkingLevel::Max,
    ];
    let requested_index = levels.iter().position(|level| *level == requested)?;
    let is_supported = |level: ThinkingLevel| {
        let key = responses_thinking_level_key(level);
        match thinking_level_map.and_then(|map| map.get(key)) {
            Some(None) => false,
            Some(Some(_)) => true,
            None => !matches!(level, ThinkingLevel::Xhigh | ThinkingLevel::Max),
        }
    };
    let level = levels
        .iter()
        .skip(requested_index)
        .copied()
        .find(|level| is_supported(*level))
        .or_else(|| {
            levels[..requested_index]
                .iter()
                .rev()
                .copied()
                .find(|level| is_supported(*level))
        })?;
    let key = responses_thinking_level_key(level);
    Some(
        thinking_level_map
            .and_then(|map| map.get(key))
            .and_then(Option::as_deref)
            .unwrap_or(key)
            .to_owned(),
    )
}

fn responses_thinking_level_key(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

struct ResponsesHeadersParams<'a> {
    provider: &'a str,
    base_url: &'a str,
    model_headers: &'a HeaderMap,
    compat: Option<&'a Value>,
    identity: Option<&'a ClientIdentity>,
    options: &'a ProviderRequestOptions,
    api_key: &'a str,
    messages: &'a [Message],
}

fn responses_headers(params: ResponsesHeadersParams<'_>) -> Result<HeaderMap> {
    let ResponsesHeadersParams {
        provider,
        base_url,
        model_headers,
        compat,
        identity,
        options,
        api_key,
        messages,
    } = params;
    let mut headers = HeaderMap::new();
    let host = reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    let is_opencode = matches!(provider, "opencode" | "opencode-go") || host == "opencode.ai";
    insert_responses_header(
        &mut headers,
        USER_AGENT.as_str(),
        &responses_user_agent(identity),
    )?;
    insert_responses_header(&mut headers, ACCEPT.as_str(), "text/event-stream")?;
    insert_responses_header(&mut headers, CONTENT_TYPE.as_str(), "application/json")?;
    if !api_key.is_empty() {
        insert_responses_header(
            &mut headers,
            AUTHORIZATION.as_str(),
            &format!("Bearer {api_key}"),
        )?;
    }

    if let Some(attribution) = identity.and_then(|identity| identity.attribution.as_ref()) {
        if provider == "openrouter" || host.ends_with("openrouter.ai") {
            insert_responses_header(&mut headers, "HTTP-Referer", &attribution.url)?;
            insert_responses_header(&mut headers, "X-OpenRouter-Title", &attribution.name)?;
            if let Some(categories) = attribution
                .categories
                .as_ref()
                .filter(|values| !values.is_empty())
            {
                insert_responses_header(
                    &mut headers,
                    "X-OpenRouter-Categories",
                    &categories.join(","),
                )?;
            }
        } else if provider == "nvidia" || host == "integrate.api.nvidia.com" {
            let mut chars = attribution.name.chars();
            let origin = chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default();
            insert_responses_header(&mut headers, "X-BILLING-INVOKE-ORIGIN", &origin)?;
        } else if is_opencode {
            insert_responses_header(&mut headers, "x-opencode-client", &attribution.name)?;
        }
    }

    for (name, value) in model_headers {
        headers.insert(name.clone(), value.clone());
    }

    // pi-ai adds this routing header in the OpenCode provider wrapper before
    // dispatching to the OpenAI Responses adapter.
    let has_opencode_session_override = options.headers.as_ref().is_some_and(|overrides| {
        overrides
            .keys()
            .any(|name| name.eq_ignore_ascii_case("x-opencode-session"))
    });
    if is_opencode
        && !has_opencode_session_override
        && let Some(session_id) = options.session_id.as_deref()
    {
        insert_responses_header(&mut headers, "x-opencode-session", session_id)?;
    }

    if provider == "github-copilot" {
        let initiator = match messages.last() {
            Some(
                Message::User(_)
                | Message::UserAt { .. }
                | Message::UserWithImages { .. }
                | Message::Developer { .. },
            )
            | None => "user",
            Some(Message::Assistant { .. } | Message::ToolResult { .. }) => "agent",
        };
        insert_responses_header(&mut headers, "X-Initiator", initiator)?;
        insert_responses_header(&mut headers, "Openai-Intent", "conversation-edits")?;
        let has_images = messages.iter().any(|message| match message {
            Message::UserWithImages { images, .. } => !images.is_empty(),
            Message::ToolResult { replay, .. } => replay.as_ref().is_some_and(|result| {
                result
                    .content
                    .iter()
                    .any(|block| matches!(block, PiInputContent::Image(_)))
            }),
            Message::User(_)
            | Message::UserAt { .. }
            | Message::Developer { .. }
            | Message::Assistant { .. } => false,
        });
        if has_images {
            insert_responses_header(&mut headers, "Copilot-Vision-Request", "true")?;
        }
    }

    if let Some(session_id) = options.session_id.as_deref()
        && resolve_responses_cache_retention(options) != CacheRetention::None
    {
        let session_affinity_format = compat
            .and_then(|compat| compat.get("sessionAffinityFormat"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| {
                if provider == "openrouter" || base_url.contains("openrouter.ai") {
                    "openrouter"
                } else {
                    "openai"
                }
            });
        match session_affinity_format {
            "openrouter" => insert_responses_header(&mut headers, "x-session-id", session_id)?,
            "openai-nosession" => {
                insert_responses_header(&mut headers, "x-client-request-id", session_id)?;
            }
            _ => {
                insert_responses_header(&mut headers, "session-id", session_id)?;
                insert_responses_header(&mut headers, "x-client-request-id", session_id)?;
            }
        }
    }

    if let Some(overrides) = &options.headers {
        for (name, value) in overrides {
            let name = HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid OpenAI Responses header name {name:?}"))?;
            if let Some(value) = value {
                let value = HeaderValue::from_str(value)
                    .with_context(|| format!("invalid value for OpenAI Responses header {name}"))?;
                headers.insert(name, value);
            } else {
                headers.remove(name);
            }
        }
    }

    let has_authorization = header_has_nonempty_value(&headers, AUTHORIZATION.as_str());
    let has_cloudflare_auth = header_has_nonempty_value(&headers, "cf-aig-authorization");
    if api_key.is_empty() && !has_authorization && has_cloudflare_auth {
        insert_responses_header(&mut headers, AUTHORIZATION.as_str(), "Bearer unused")?;
    }
    if !header_has_nonempty_value(&headers, AUTHORIZATION.as_str()) {
        bail!("No API key or Authorization header for provider {provider:?}");
    }
    Ok(headers)
}

fn header_has_nonempty_value(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| !value.trim().is_empty())
}

fn has_nonempty_responses_auth_header(options: &ProviderRequestOptions) -> bool {
    options.headers.as_ref().is_some_and(|headers| {
        headers.iter().any(|(name, value)| {
            (name.eq_ignore_ascii_case("authorization")
                || name.eq_ignore_ascii_case("cf-aig-authorization"))
                && value
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty())
        })
    })
}

fn insert_responses_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<()> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("invalid OpenAI Responses header name {name:?}"))?;
    let value = HeaderValue::from_str(value)
        .with_context(|| format!("invalid value for OpenAI Responses header {name}"))?;
    headers.insert(name, value);
    Ok(())
}

fn responses_user_agent(identity: Option<&ClientIdentity>) -> String {
    match identity.and_then(|identity| identity.user_agent.as_ref()) {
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
    }
}

fn format_responses_http_error(provider: &str, status: u16, body: &str) -> String {
    let provider_name = if provider == "openai" {
        "OpenAI"
    } else {
        provider
    };
    let (sdk_message, sdk_error) = responses_sdk_error_details(status, body);

    // OpenAI's SDK extracts the nested `error` field, then chooses either its
    // message or its JSON representation. Pi's normalizeProviderError later
    // uses that same parsed object as the displayed body.
    let extracted_body = sdk_error
        .as_ref()
        .filter(|error| matches!(error, Value::Object(object) if !object.is_empty()))
        .map(Value::to_string)
        .map(|body| truncate_responses_error_body(&body));
    let detail = match extracted_body.as_deref() {
        Some(extracted_body) if !sdk_message.contains(extracted_body) => extracted_body,
        _ => &sdk_message,
    };
    format!("{provider_name} API error ({status}): {detail}")
}

fn responses_sdk_error_details(status: u16, body: &str) -> (String, Option<Value>) {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let fallback_message = parsed
        .as_ref()
        .filter(|value| !openai_js_truthy(value))
        .map(|_| body)
        .or_else(|| parsed.is_none().then_some(body))
        .filter(|message| !message.is_empty());
    let sdk_error = parsed.as_ref().and_then(|value| match value {
        Value::Object(object) if object.get("error").is_none_or(Value::is_null) => {
            Some(value.clone())
        }
        Value::Object(object) => object.get("error").cloned(),
        Value::Array(_) => Some(value.clone()),
        _ => None,
    });

    // OpenAI's SDK extracts the nested `error` field, then chooses either its
    // message or its JSON representation. Pi's normalizeProviderError later
    // uses that same parsed object as the displayed body.
    let sdk_message = sdk_error
        .as_ref()
        .and_then(|error| match error {
            Value::Object(object) => object
                .get("message")
                .filter(|message| openai_js_truthy(message))
                .map(|message| match message {
                    Value::String(message) => message.clone(),
                    message => message.to_string(),
                }),
            _ => None,
        })
        .or_else(|| {
            sdk_error
                .as_ref()
                .filter(|error| openai_js_truthy(error))
                .map(Value::to_string)
        })
        .or_else(|| fallback_message.map(str::to_owned));
    let sdk_message = match sdk_message {
        Some(message) if !message.is_empty() => format!("{status} {message}"),
        _ => format!("{status} status code (no body)"),
    };
    (sdk_message, sdk_error)
}

fn openai_js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_none_or(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn truncate_responses_error_body(body: &str) -> String {
    let body = body.trim();
    let utf16 = body.encode_utf16().collect::<Vec<_>>();
    if utf16.len() > 4_000 {
        // Pi truncates JavaScript UTF-16 code units; Rust strings cannot retain
        // a split surrogate pair, so decode that boundary lossily.
        format!(
            "{}... [truncated {} chars]",
            String::from_utf16_lossy(&utf16[..4_000]),
            utf16.len() - 4_000
        )
    } else {
        body.to_owned()
    }
}

fn add_chatgpt_usage_hint(provider: &str, error: anyhow::Error) -> anyhow::Error {
    if provider != "openai" {
        return error;
    }
    let message = format!("{error:#}");
    if message.contains("subscription_sharing_usage_limit_exceeded") {
        anyhow::anyhow!("{message}\nCheck your ChatGPT usage: {CHATGPT_USAGE_URL}")
    } else if message.contains("subscription_sharing_workplace_individual_usage_limit_exceeded") {
        anyhow::anyhow!("{message}\n{CHATGPT_WORKSPACE_LIMIT_HINT}")
    } else {
        error
    }
}

fn split_responses_tool_call_id<'a>(provider: &str, id: &'a str) -> (&'a str, Option<&'a str>) {
    if matches!(provider, "openai" | "openai-codex" | "opencode") {
        let mut parts = id.split('|');
        let call_id = parts.next().unwrap_or(id);
        (call_id, parts.next())
    } else {
        (id, None)
    }
}

fn grammar_call_ids(
    provider: &str,
    messages: &[Message],
    grammar_tool_input_properties: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Assistant { tool_calls, .. } => Some(tool_calls),
            _ => None,
        })
        .flatten()
        .filter(|call| grammar_tool_input_properties.contains_key(&call.name))
        .map(|call| {
            split_responses_tool_call_id(provider, &call.id)
                .0
                .to_owned()
        })
        .collect()
}

fn normalize_responses_id(id: &str) -> String {
    id.encode_utf16()
        .map(|unit| match char::from_u32(u32::from(unit)) {
            Some(character)
                if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') =>
            {
                character
            }
            _ => '_',
        })
        .take(64)
        .collect::<String>()
        .trim_end_matches('_')
        .to_owned()
}

fn normalize_responses_item_id(id: &str) -> String {
    let id = normalize_responses_id(id);
    if id.starts_with("fc_") {
        id
    } else {
        format!("fc_{id}").chars().take(64).collect()
    }
}

fn normalize_responses_custom_item_id(id: &str) -> String {
    let id = normalize_responses_id(id);
    if id.starts_with("ctc_") {
        id
    } else {
        format!("ctc_{id}").chars().take(64).collect()
    }
}

fn openai_responses_usage(value: &Value) -> Option<ProviderUsage> {
    let reported_input_tokens = value
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let output_tokens = value
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let cache_read_tokens = value
        .get("input_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let cache_write_tokens = value
        .get("input_tokens_details")
        .and_then(|details| details.get("cache_write_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_default();
    Some(ProviderUsage {
        input_tokens: reported_input_tokens
            .saturating_sub(cache_read_tokens)
            .saturating_sub(cache_write_tokens),
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cost: None,
        cache_write_1h_tokens: None,
        reasoning_tokens: Some(
            value
                .get("output_tokens_details")
                .and_then(|details| details.get("reasoning_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or_default(),
        ),
        total_tokens: value
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
    })
}

fn response_error(response: &Value) -> String {
    if let Some(error) = response
        .get("error")
        .filter(|error| openai_js_truthy(error))
    {
        let object = error.as_object();
        let code = object
            .and_then(|error| error.get("code"))
            .and_then(Value::as_str)
            .filter(|code| !code.is_empty())
            .unwrap_or("unknown");
        let message = object
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .unwrap_or("no message");
        return format!("{code}: {message}");
    }

    if let Some(reason) = response
        .get("incomplete_details")
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
    {
        return format!("incomplete: {reason}");
    }

    "Unknown error (no error details in response)".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn withheld_reasoning_is_recorded_without_turn_boundaries() {
        let transformations = json!([
            {
                "type": "reasoning",
                "id": "rs_1",
                "action": "removed",
                "reason": "prefix_mismatch"
            },
            {
                "type": "reasoning",
                "id": "rs_2",
                "action": "removed",
                "reason": "turn_boundary"
            },
            {
                "type": "message",
                "id": "msg_1",
                "action": "removed",
                "reason": "prefix_mismatch"
            }
        ]);
        let diagnostics = responses_input_transformation_diagnostics(Some(&transformations));
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].r#type, "openai_input_transformations");
        let removals = diagnostics[0]
            .details
            .as_ref()
            .and_then(|details| details.get("transformations"))
            .and_then(Value::as_array)
            .expect("transformations");
        assert_eq!(removals.len(), 1);
        assert_eq!(removals[0]["type"], "reasoning");
        assert_eq!(removals[0]["id"], "rs_1");
        assert_eq!(removals[0]["action"], "removed");
        assert_eq!(removals[0]["reason"], "prefix_mismatch");
    }

    #[test]
    fn configuration_update_effort_clamps_unavailable_levels() {
        let compat = json!({"supportsMidConvoEffort": true});
        let mut thinking_level_map = BTreeMap::new();
        thinking_level_map.insert("high".to_owned(), Some("custom-high".to_owned()));
        thinking_level_map.insert("xhigh".to_owned(), None);
        let options = ProviderRequestOptions {
            reasoning: Some(ThinkingLevel::High),
            ..Default::default()
        };
        assert_eq!(
            responses_configuration_update_effort(
                Some(&compat),
                Some(&thinking_level_map),
                &options,
                false
            )
            .as_deref(),
            Some("custom-high")
        );

        let options = ProviderRequestOptions {
            reasoning: Some(ThinkingLevel::Xhigh),
            ..Default::default()
        };
        assert_eq!(
            responses_configuration_update_effort(
                Some(&compat),
                Some(&thinking_level_map),
                &options,
                false
            )
            .as_deref(),
            Some("custom-high")
        );
    }

    #[test]
    fn only_turn_boundary_removals_produce_no_diagnostic() {
        let transformations = json!([{
            "type": "reasoning",
            "id": "rs_1",
            "action": "removed",
            "reason": "turn_boundary"
        }]);
        assert!(responses_input_transformation_diagnostics(Some(&transformations)).is_empty());
        assert!(responses_input_transformation_diagnostics(None).is_empty());
    }
}
