//! Azure OpenAI Responses API streaming adapter.
//!
//! Azure's Responses API has Azure-specific routing and authentication. It
//! uses `/openai/v1/responses`, sends the deployment name in the request's
//! `model` field, supplies `api-version` as a query parameter, and authenticates
//! with `api-key`; it is not the standard OpenAI `/v1/responses` endpoint.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use reqwest::{
    Client, Response, Url,
    header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT},
};
use serde_json::{Value, json};

use crate::tool_sampling::{
    GrammarToolInputBuffer, append_grammar_tool_input_json_delta, close_grammar_tool_input_json,
    resolve_grammar_constrained_sampling, resolve_grammar_tool_input_properties,
};
use crate::{
    AssistantStreamEvent, ClientAttribution, ClientIdentity, ProviderCallContext,
    ProviderHttpMethod, ProviderHttpRequest, ProviderHttpResponse, ProviderRequestOptions,
    ProviderResponse, ProviderUsage, StandardUserAgent, ThinkingLevel, ToolChoice, UserAgentMode,
    model::{
        Completion, Message, PiAssistantContent, PiTextContent, PiThinkingContent, ToolCall,
        ToolSpec, normalize_tool_call_arguments, parse_tool_call_arguments,
    },
};

const DEFAULT_MAX_RETRY_DELAY_MS: u64 = 60_000;
const OPENAI_SDK_DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Azure OpenAI Responses API client.
///
/// `base_url` can be an Azure resource root or an already configured Azure
/// `/openai/v1` base URL. `deployment_name` is the Azure deployment to put in
/// the Responses request body; it may differ from the catalog model ID.
pub(crate) struct AzureOpenAiResponsesProvider {
    pub client: Client,
    pub model: String,
    pub deployment_name: String,
    pub base_url: String,
    pub api_version: String,
    pub api_key: String,
    pub supports_reasoning: bool,
    pub supports_prompt_cache_key: bool,
    pub thinking_level_map: Option<BTreeMap<String, Option<String>>>,
}

impl AzureOpenAiResponsesProvider {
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
        self.complete_with_stream_events(messages, system, tools, options, on_text, &mut |_| Ok(()))
            .await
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
        let supports_openai_grammar_tools = crate::model_catalog::find_model("azure", &self.model)
            .and_then(|record| record.compat)
            .and_then(|compat| {
                compat
                    .get("supportsOpenAIGrammarTools")
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false);
        let grammar_tool_input_properties =
            resolve_grammar_tool_input_properties(tools, supports_openai_grammar_tools)?;
        let replay_messages = prepare_azure_responses_messages(messages);
        let grammar_call_ids = grammar_call_ids(&replay_messages, &grammar_tool_input_properties);
        let model_record = crate::model_catalog::find_model("azure", &self.model);
        let model_compat = model_record
            .as_ref()
            .and_then(|record| record.compat.clone());
        let supports_images = model_record.as_ref().is_none_or(|record| {
            record
                .capabilities
                .input_modalities
                .iter()
                .any(|modality| modality == "image")
        });
        let instruction_role = if self.supports_reasoning
            && model_compat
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
        for (message_index, message) in replay_messages.iter().enumerate() {
            match message {
                Message::User(content) => {
                    input.push(json!({
                        "role": "user",
                        "content": [{"type": "input_text", "text": content}]
                    }));
                }
                Message::UserWithImages { text, images } => {
                    let mut content =
                        Vec::with_capacity(images.len() + usize::from(!text.is_empty()));
                    if !text.is_empty() {
                        content.push(json!({"type": "input_text", "text": text}));
                    }
                    if supports_images {
                        content.extend(images.iter().map(|image| {
                            json!({
                                "type": "input_image",
                                "detail": "auto",
                                "image_url": image.data_url()
                            })
                        }));
                    } else if !images.is_empty() {
                        content.push(json!({
                            "type": "input_text",
                            "text": "(image omitted: model does not support images)"
                        }));
                    }
                    input.push(json!({"role": "user", "content": content}));
                }
                Message::Assistant {
                    text,
                    tool_calls,
                    replay,
                    ..
                } => input.extend(super::openai::response_assistant_input_items(
                    message_index,
                    text,
                    tool_calls,
                    replay.as_ref(),
                    "azure",
                    "azure-openai-responses",
                    &self.model,
                    &grammar_tool_input_properties,
                )?),
                Message::ToolResult {
                    id,
                    content,
                    replay,
                    ..
                } => {
                    let (call_id, _) = split_responses_tool_call_id(id);
                    let is_grammar_tool_result = replay.as_ref().map_or_else(
                        || grammar_call_ids.contains(call_id),
                        |result| grammar_tool_input_properties.contains_key(&result.tool_name),
                    );
                    let item_type = if is_grammar_tool_result {
                        "custom_tool_call_output"
                    } else {
                        "function_call_output"
                    };
                    input.push(json!({
                        "type": item_type,
                        "call_id": normalize_responses_id(call_id),
                        "output": super::openai::response_tool_result_output(
                            content,
                            replay.as_ref(),
                            supports_images,
                        )
                    }));
                }
            }
        }

        let supports_strict_mode = model_compat
            .as_ref()
            .and_then(|compat| compat.get("supportsStrictMode").and_then(Value::as_bool))
            .unwrap_or(true);
        let tool_definitions = tools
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
                let (parameters, strict) = super::openai::resolve_json_schema_tool_sampling(
                    tool,
                    supports_strict_mode,
                    json!(false),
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
            .collect::<Result<Vec<_>>>()?;

        let (base_url, api_version) = azure_request_config(self, options)?;
        let deployment = azure_request_deployment(self, options);
        if let Some(updates) = options.mid_convo.as_ref() {
            super::openai::append_mid_convo_items(
                &mut input,
                instruction_role,
                &self.model,
                model_compat.as_ref(),
                updates,
            );
        }
        let endpoint = responses_endpoint(&base_url, &api_version)?;
        let mut request_body = json!({
            "model": deployment,
            "input": input,
            "stream": true,
            "store": false
        });
        if !tool_definitions.is_empty() {
            request_body["tools"] = json!(tool_definitions);
        }
        apply_azure_generation_options(
            &mut request_body,
            self.supports_reasoning,
            self.supports_prompt_cache_key,
            self.thinking_level_map.as_ref(),
            options,
        )?;

        let api_key = options
            .api_key
            .as_ref()
            .map(crate::provider::SecretString::expose_secret)
            .unwrap_or(&self.api_key);
        if api_key.trim().is_empty() {
            bail!("Azure OpenAI Responses requires an API key");
        }
        let call_context = ProviderCallContext {
            provider: "azure".to_owned(),
            api: "azure-openai-responses".to_owned(),
            model: self.model.clone(),
        };
        crate::provider::request::apply_on_payload_hook(
            options.on_payload.as_ref(),
            &mut request_body,
            &call_context,
        )
        .await?;
        let defaults = azure_request_headers(&base_url, api_key, options.identity.as_ref())?;
        let body =
            serde_json::to_vec(&request_body).context("encode Azure OpenAI Responses request")?;
        let mut response =
            send_azure_responses_request(&self.client, &endpoint, &defaults, &body, options)
                .await?;
        let metadata = response.metadata();
        if !(200..300).contains(&response.status()) {
            let status = response.status();
            let response_body = response.read_all_body(options.signal.as_ref()).await?;
            bail!(
                "{}",
                format_azure_responses_http_error(status, &response_body)
            );
        }
        if let Some(hook) = options.on_response.as_ref() {
            hook(&metadata, &call_context).await?;
        }

        let mut text_by_index = BTreeMap::<usize, String>::new();
        let mut active_text_indexes = BTreeSet::<usize>::new();
        let mut text_delta_indexes = BTreeSet::<usize>::new();
        let mut finalized_text_indexes = BTreeSet::<usize>::new();
        let mut content_by_index = BTreeMap::<usize, PiAssistantContent>::new();
        let mut calls = BTreeMap::<usize, ToolCall>::new();
        let mut partial_calls = BTreeMap::<usize, PartialToolCall>::new();
        let mut started_tool_indexes = BTreeSet::<usize>::new();
        let mut terminal = false;
        let mut usage = None;
        let mut stop_reason = None;
        let mut response_id = None;
        let mut response_model = None;
        let mut raw_stop_reason = None;
        let mut error_message = None;
        let mut stream_started = false;
        let stream_result = async {
            let mut event_stream = AzureResponsesSseReader::new(response);
            while let Some(event) = event_stream.next_event(options.signal.as_ref()).await? {
                if event == "[DONE]" {
                    continue;
                }
                let payload: Value = serde_json::from_str(&event)
                    .context("parse Azure OpenAI Responses stream event")?;
                if let Some(hook) = options.on_provider_stream_event.as_ref() {
                    hook(&payload, &call_context).await?;
                }
                if payload.get("type").and_then(Value::as_str).is_some() && !stream_started {
                    on_stream_event(AssistantStreamEvent::Start)?;
                    stream_started = true;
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
                        if let Some(item) = payload.get("item") {
                            let output_type = item.get("type").and_then(Value::as_str);
                            if output_type == Some("message") {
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
                            } else if matches!(
                                output_type,
                                Some("function_call" | "custom_tool_call")
                            ) {
                                let index = event_index(&payload)?;
                                let partial = partial_calls.entry(index).or_default();
                                merge_partial_tool_call(
                                    partial,
                                    item,
                                    &grammar_tool_input_properties,
                                )?;
                                emit_tool_call_start(
                                    index,
                                    partial,
                                    &mut started_tool_indexes,
                                    on_stream_event,
                                )?;
                            } else if output_type == Some("reasoning") {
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
                    }
                    Some("response.reasoning_summary_text.delta")
                    | Some("response.reasoning_text.delta") => {
                        let index = event_index(&payload)?;
                        if let (Some(delta), Some(PiAssistantContent::Thinking(block))) = (
                            payload.get("delta").and_then(Value::as_str),
                            content_by_index.get_mut(&index),
                        ) {
                            block.thinking.push_str(delta);
                            if !delta.is_empty() {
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
                        if !active_text_indexes.contains(&index) {
                            continue;
                        }
                        if let Some(delta) = payload.get("delta").and_then(Value::as_str)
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
                            .context("Azure Responses tool argument delta is missing delta")?;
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
                            .context("Azure Responses completed tool arguments are missing")?;
                        if let Some(partial) = partial_calls.get_mut(&index)
                            && !partial.is_custom
                        {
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
                                "Azure Responses custom tool input delta is missing delta",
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
                            let final_input = match payload.get("input") {
                                Some(Value::String(input)) => Some(input.as_str()),
                                None => None,
                                Some(other) => bail!(
                                    "Azure Responses completed custom tool input must be a string, got {other}"
                                ),
                            };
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
                                    content_by_index.insert(
                                        index,
                                        super::openai::response_tool_content(&call, item),
                                    );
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
                                    content_by_index.insert(
                                        index,
                                        super::openai::response_text_content(item, final_text),
                                    );
                                }
                                Some("reasoning") => {
                                    let fallback = match content_by_index.get(&index) {
                                        Some(PiAssistantContent::Thinking(block)) => {
                                            block.thinking.as_str()
                                        }
                                        _ => "",
                                    };
                                    content_by_index.insert(
                                        index,
                                        super::openai::response_thinking_content(item, fallback)?,
                                    );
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
                            .context("Azure Responses terminal event is missing its response")?;
                        if let Some(id) = response.get("id").and_then(Value::as_str) {
                            response_id = Some(id.to_owned());
                        }
                        if let Some(model) = response.get("model").and_then(Value::as_str) {
                            response_model = Some(model.to_owned());
                        }
                        if let Some(raw_usage) = response.get("usage") {
                            usage = Some(azure_responses_usage(raw_usage));
                        }
                        let status = response.get("status").and_then(Value::as_str);
                        let incomplete_reason = response
                            .get("incomplete_details")
                            .and_then(|details| details.get("reason"))
                            .and_then(Value::as_str);
                        raw_stop_reason =
                            super::openai::raw_responses_stop_reason(status, incomplete_reason);
                        stop_reason = Some(match status {
                            None | Some("completed") => "stop".to_owned(),
                            Some("incomplete")
                                if incomplete_reason == Some("max_output_tokens") =>
                            {
                                "length".to_owned()
                            }
                            Some("incomplete") => {
                                error_message = Some(match incomplete_reason {
                                    Some(reason) => format!("Response incomplete: {reason}"),
                                    None => {
                                        "Response incomplete without a provider reason".to_owned()
                                    }
                                });
                                "error".to_owned()
                            }
                            // The Pi wrapper turns these terminal error states into an error
                            // assistant message while retaining content streamed before them.
                            Some("failed" | "cancelled") => {
                                error_message = Some("An unknown error occurred".to_owned());
                                "error".to_owned()
                            }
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
                        super::openai::backfill_response_reasoning_signatures(
                            &mut content_by_index,
                            response,
                        );
                        terminal = true;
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
                    // Pi does not treat response.cancelled as a terminal event.
                    Some("response.cancelled") => {}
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
                    _ => {}
                }
            }
            Ok(())
        };
        let stream_result = {
            tokio::pin!(stream_result);
            if let Some(signal) = options.signal.as_ref() {
                tokio::select! {
                    biased;
                    _ = signal.cancelled() => Err(anyhow::anyhow!("Request aborted")),
                    result = &mut stream_result => result,
                }
            } else {
                stream_result.await
            }
        };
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
            error_message.get_or_insert_with(|| "Request aborted".to_owned());
        }

        if !terminal && stop_reason.is_none() {
            stop_reason = Some("error".to_owned());
            error_message.get_or_insert_with(|| {
                "Azure OpenAI Responses stream ended before a terminal response event".to_owned()
            });
        }
        if stop_reason.as_deref() == Some("toolUse")
            && let Some((index, partial)) = partial_calls.first_key_value()
        {
            error_message = Some(format!(
                "Azure OpenAI Responses stream completed with an unfinished function call: {} at output index {index}",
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
            cost_multiplier: None,
            stop_reason,
            response_id,
            content: content_by_index.into_values().collect(),
            response_model,
            raw_stop_reason,
            error_message,
            // The Azure Responses wrapper shares the public Responses contract;
            // Pi does not read an explicit end_turn field from this API.
            end_turn: None,
            ..Completion::default()
        })
    }
}

/// Apply transcript repair rules Pi's Responses converter uses for the agent
/// loop's provider-neutral message representation. Rich assistant and tool
/// result content remains available through each message's replay record.
fn prepare_azure_responses_messages(messages: &[Message]) -> Vec<Message> {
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
            Message::UserWithImages { text, images } if text.is_empty() && images.is_empty() => {
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
            }
            Message::User(_) | Message::UserWithImages { .. } => {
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

enum AzureResponsesResponse {
    Reqwest(Response),
    Injected {
        response: ProviderHttpResponse,
        deadline: Option<Instant>,
    },
}

impl AzureResponsesResponse {
    fn status(&self) -> u16 {
        match self {
            Self::Reqwest(response) => response.status().as_u16(),
            Self::Injected { response, .. } => response.metadata.status,
        }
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
                            .map(|value| (name.as_str().to_owned(), value.to_owned()))
                    })
                    .collect(),
            },
            Self::Injected { response, .. } => response.metadata.clone(),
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

    fn is_retryable(&self) -> bool {
        if (200..300).contains(&self.status()) {
            return false;
        }
        match self.header("x-should-retry").as_deref() {
            Some("true") => true,
            Some("false") => false,
            _ => matches!(self.status(), 408 | 409 | 429) || self.status() >= 500,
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
                    .context("read Azure OpenAI Responses stream")
                    .map(|chunk| chunk.map(|chunk| chunk.to_vec())),
                Self::Injected { response, deadline } => {
                    let next = response.body.next_chunk();
                    let chunk = if let Some(deadline) = deadline {
                        tokio::time::timeout_at((*deadline).into(), next)
                            .await
                            .context("Azure OpenAI Responses stream timed out")?
                    } else {
                        next.await
                    };
                    chunk
                        .transpose()
                        .context("read injected Azure OpenAI Responses stream")
                }
            }
        };
        match signal {
            Some(signal) => tokio::select! {
                biased;
                _ = signal.cancelled() => bail!("Request aborted"),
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

async fn send_azure_responses_request(
    client: &Client,
    endpoint: &Url,
    defaults: &HeaderMap,
    body: &[u8],
    options: &ProviderRequestOptions,
) -> Result<AzureResponsesResponse> {
    // Pi constructs AzureOpenAI without a timeout override, so the OpenAI SDK's
    // ten-minute default applies unless the caller supplies timeoutMs.
    let timeout_ms = options
        .timeout_ms
        .unwrap_or(OPENAI_SDK_DEFAULT_TIMEOUT.as_millis() as u64);
    let timeout = Duration::from_millis(timeout_ms);
    let max_retries = options.max_retries.unwrap_or_default();
    let mut retry_index = 0;

    loop {
        if options
            .signal
            .as_ref()
            .is_some_and(crate::CancellationToken::is_cancelled)
        {
            bail!("Request aborted");
        }

        let mut request_builder = client.post(endpoint.clone()).body(body.to_vec());
        request_builder = request_builder.timeout(timeout);
        let mut request = request_builder
            .build()
            .context("build Azure OpenAI Responses request")?;
        apply_azure_request_headers(
            request.headers_mut(),
            defaults.clone(),
            options.headers.as_ref(),
        )?;
        let started_at = Instant::now();
        let (attempt, retryable_send_error) = if let Some(transport) =
            options.http_transport.as_ref()
        {
            let mut wire_headers = BTreeMap::new();
            for (name, value) in request.headers() {
                wire_headers.insert(
                    name.as_str().to_owned(),
                    value
                        .to_str()
                        .with_context(|| format!("invalid Azure OpenAI Responses header {name}"))?
                        .to_owned(),
                );
            }
            let http_request = ProviderHttpRequest {
                method: ProviderHttpMethod::Post,
                url: request.url().to_string(),
                headers: wire_headers,
                body: Some(body.to_vec()),
                timeout_ms: Some(timeout_ms),
            };
            let send = transport.send(http_request);
            let send = async {
                tokio::time::timeout(timeout, send)
                    .await
                    .map_err(|_| anyhow::anyhow!("Azure OpenAI Responses request timed out"))?
            };
            let send_result = match options.signal.as_ref() {
                Some(signal) => tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("Request aborted"),
                    result = send => result,
                },
                None => send.await,
            };
            (
                send_result.map(|response| AzureResponsesResponse::Injected {
                    response,
                    deadline: started_at.checked_add(timeout),
                }),
                true,
            )
        } else {
            let send = client.execute(request);
            let send_result = match options.signal.as_ref() {
                Some(signal) => tokio::select! {
                    biased;
                    _ = signal.cancelled() => bail!("Request aborted"),
                    result = send => result,
                },
                None => send.await,
            };
            let retryable = send_result.as_ref().is_err_and(|error| !error.is_builder());
            (
                send_result
                    .context("send Azure OpenAI Responses request")
                    .map(AzureResponsesResponse::Reqwest),
                retryable,
            )
        };

        match attempt {
            Ok(mut response) if response.is_retryable() && retry_index < max_retries => {
                // The OpenAI SDK reads the failed response body before it throws
                // its APIError to Pi's retryProviderRequest helper. Consume it
                // here as well, and retain the same SDK message for retry-delay
                // cap errors.
                let status = response.status();
                let provider_error_message =
                    match response.read_all_body(options.signal.as_ref()).await {
                        Ok(body) => azure_openai_sdk_error_message(status, &body),
                        Err(_)
                            if options
                                .signal
                                .as_ref()
                                .is_some_and(crate::CancellationToken::is_cancelled) =>
                        {
                            bail!("Request aborted")
                        }
                        Err(error) => {
                            azure_openai_sdk_error_message(status, &error.root_cause().to_string())
                        }
                    };
                let delay =
                    azure_retry_delay(&response, retry_index, options, &provider_error_message)?;
                retry_index += 1;
                drop(response);
                sleep_azure_retry(delay, options.signal.as_ref()).await?;
            }
            Ok(response) => return Ok(response),
            Err(error) if retryable_send_error && retry_index < max_retries => {
                let delay = azure_backoff_delay(retry_index);
                retry_index += 1;
                sleep_azure_retry(delay, options.signal.as_ref()).await?;
                let _ = error;
            }
            Err(error) => return Err(error),
        }
    }
}

fn azure_retry_delay(
    response: &AzureResponsesResponse,
    retry_index: u32,
    options: &ProviderRequestOptions,
    provider_error_message: &str,
) -> Result<Duration> {
    let requested_ms = response
        .header("retry-after-ms")
        .and_then(|value| parse_azure_float_prefix(&value))
        .filter(|value| value.is_finite())
        .or_else(|| {
            response.header("retry-after").and_then(|value| {
                let delay_ms = match parse_azure_float_prefix(&value) {
                    // Pi's retry helper accepts parseFloat prefixes and passes
                    // Infinity through to its server-delay cap check.
                    Some(seconds) => Some(seconds * 1000.0),
                    None => parse_azure_retry_date_ms(&value),
                };
                delay_ms.filter(|delay_ms| !delay_ms.is_nan())
            })
        });
    if let Some(requested_ms) = requested_ms {
        let max_delay_ms = options
            .max_retry_delay_ms
            .unwrap_or(DEFAULT_MAX_RETRY_DELAY_MS);
        if max_delay_ms > 0 && requested_ms > max_delay_ms as f64 {
            let requested_seconds = (requested_ms / 1000.0).ceil();
            let requested_seconds = if requested_seconds.is_infinite() {
                "Infinity".to_owned()
            } else {
                requested_seconds.to_string()
            };
            bail!(
                "Server requested {}s retry delay (max: {}s). {}",
                requested_seconds,
                max_delay_ms.div_ceil(1000),
                provider_error_message
            );
        }
        return Ok(Duration::from_millis(requested_ms.max(0.0).ceil() as u64));
    }
    Ok(azure_backoff_delay(retry_index))
}

fn azure_backoff_delay(retry_index: u32) -> Duration {
    let base_ms = (500.0 * 2_f64.powi(retry_index.min(4) as i32)).min(8_000.0);
    let clock_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let jitter_fraction = f64::from(clock_nanos % 250_000_000) / 1_000_000_000.0;
    Duration::from_millis((base_ms * (1.0 - jitter_fraction)).ceil() as u64)
}

fn parse_azure_retry_date_ms(value: &str) -> Option<f64> {
    let value = value.trim_matches(is_azure_js_trim_character);
    let (day, month, time, year) = if let Some((_, date_and_time)) = value.split_once(", ") {
        let fields = date_and_time.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.first().is_some_and(|date| date.contains('-')) {
            // Obsolete RFC 850: Sunday, 06-Nov-94 08:49:37 GMT.
            if fields.len() != 3 || !fields[2].eq_ignore_ascii_case("GMT") {
                return None;
            }
            let mut date = fields[0].split('-');
            let day = date.next()?.parse::<i64>().ok()?;
            let month = parse_azure_retry_month(date.next()?)?;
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
                parse_azure_retry_month(fields[1])?,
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
            parse_azure_retry_month(fields[1])?,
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
    let era = if year_adjusted >= 0 {
        year_adjusted
    } else {
        year_adjusted - 399
    } / 400;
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

fn parse_azure_retry_month(value: &str) -> Option<i64> {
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

fn format_azure_responses_http_error(status: u16, body: &str) -> String {
    let (sdk_message, sdk_error) = azure_openai_sdk_error_details(status, body);
    let extracted_body = sdk_error
        .as_ref()
        .filter(|error| matches!(error, Value::Object(object) if !object.is_empty()))
        .map(Value::to_string)
        .map(|body| truncate_azure_error_body(&body));
    let detail = match extracted_body.as_deref() {
        Some(extracted_body) if !sdk_message.contains(extracted_body) => extracted_body,
        _ => &sdk_message,
    };
    format!("Azure OpenAI API error ({status}): {detail}")
}

/// Reproduce the pinned OpenAI SDK's APIError message used by Pi's retry helper
/// when a provider-requested delay exceeds the configured cap. The SDK reads
/// response.text(), attempts JSON.parse, and builds APIError.message from the
/// nested `error` field before `retryProviderRequest` adds that message to its
/// cap error.
fn azure_openai_sdk_error_message(status: u16, body: &str) -> String {
    azure_openai_sdk_error_details(status, body).0
}

fn azure_openai_sdk_error_details(status: u16, body: &str) -> (String, Option<Value>) {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let fallback_message = parsed
        .as_ref()
        .filter(|value| !azure_js_truthy(value))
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

    let sdk_message = sdk_error
        .as_ref()
        .and_then(|error| match error {
            Value::Object(object) => object
                .get("message")
                .filter(|message| azure_js_truthy(message))
                .map(|message| match message {
                    Value::String(message) => message.clone(),
                    message => message.to_string(),
                }),
            _ => None,
        })
        .or_else(|| {
            sdk_error
                .as_ref()
                .filter(|error| azure_js_truthy(error))
                .map(Value::to_string)
        })
        .or_else(|| fallback_message.map(str::to_owned));
    let sdk_message = match sdk_message.filter(|message| !message.is_empty()) {
        Some(message) => format!("{status} {message}"),
        None => format!("{status} status code (no body)"),
    };
    (sdk_message, sdk_error)
}

fn azure_js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_none_or(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn truncate_azure_error_body(body: &str) -> String {
    let body = body.trim_matches(is_azure_js_trim_character);
    let utf16 = body.encode_utf16().collect::<Vec<_>>();
    if utf16.len() > 4_000 {
        format!(
            "{}... [truncated {} chars]",
            String::from_utf16_lossy(&utf16[..4_000]),
            utf16.len() - 4_000
        )
    } else {
        body.to_owned()
    }
}

fn is_azure_js_trim_character(character: char) -> bool {
    // Match JavaScript String.trim; Rust's `char::is_whitespace` also strips U+0085.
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

/// Match JavaScript `Number.parseFloat` prefix parsing used by Pi's retry helper.
fn parse_azure_float_prefix(value: &str) -> Option<f64> {
    let value = value.trim_start_matches(is_azure_js_trim_character);
    if value.starts_with("Infinity") || value.starts_with("+Infinity") {
        return Some(f64::INFINITY);
    }
    if value.starts_with("-Infinity") {
        return Some(f64::NEG_INFINITY);
    }

    let bytes = value.as_bytes();
    let mut end = usize::from(
        bytes
            .first()
            .is_some_and(|byte| *byte == b'+' || *byte == b'-'),
    );
    let mut has_digit = false;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        has_digit = true;
        end += 1;
    }
    if bytes.get(end) == Some(&b'.') {
        end += 1;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            has_digit = true;
            end += 1;
        }
    }
    if !has_digit {
        return None;
    }
    if bytes
        .get(end)
        .is_some_and(|byte| *byte == b'e' || *byte == b'E')
    {
        let mut exponent_end = end + 1;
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
            end = exponent_end;
        }
    }
    value[..end].parse().ok()
}

async fn sleep_azure_retry(
    duration: Duration,
    signal: Option<&crate::CancellationToken>,
) -> Result<()> {
    match signal {
        Some(signal) => tokio::select! {
            biased;
            _ = signal.cancelled() => bail!("Request aborted"),
            _ = tokio::time::sleep(duration) => Ok(()),
        },
        None => {
            tokio::time::sleep(duration).await;
            Ok(())
        }
    }
}

/// Reads SSE frames one at a time so async provider event hooks run before the
/// adapter normalizes each parsed Responses event.
struct AzureResponsesSseReader {
    response: AzureResponsesResponse,
    buffer: Vec<u8>,
    finished: bool,
}

impl AzureResponsesSseReader {
    fn new(response: AzureResponsesResponse) -> Self {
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
            if let Some((frame_end, delimiter_len)) = find_azure_sse_frame_end(&self.buffer) {
                let frame = self.buffer.drain(..frame_end).collect::<Vec<_>>();
                self.buffer.drain(..delimiter_len);
                if let Some(data) = azure_sse_frame_data(&String::from_utf8_lossy(&frame)) {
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
                return Ok(azure_sse_frame_data(&frame));
            }
            match self.response.next_chunk(signal).await? {
                Some(chunk) => self.buffer.extend_from_slice(&chunk),
                None => self.finished = true,
            }
        }
    }
}

fn find_azure_sse_frame_end(buffer: &[u8]) -> Option<(usize, usize)> {
    let line_ending_len = |index: usize| match buffer.get(index) {
        Some(&b'\r') if buffer.get(index + 1) == Some(&b'\n') => Some(2),
        Some(&b'\r' | &b'\n') => Some(1),
        _ => None,
    };
    let mut index = 0;
    while index < buffer.len() {
        let Some(first_ending_len) = line_ending_len(index) else {
            index += 1;
            continue;
        };
        let second_ending = index + first_ending_len;
        if let Some(second_ending_len) = line_ending_len(second_ending) {
            return Some((index, first_ending_len + second_ending_len));
        }
        index += first_ending_len;
    }
    None
}

fn azure_sse_frame_data(frame: &str) -> Option<String> {
    let data = frame
        .strip_prefix('\u{FEFF}')
        .unwrap_or(frame)
        .split(['\r', '\n'])
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|line| line.strip_prefix(' ').unwrap_or(line))
        .collect::<Vec<_>>();
    (!data.is_empty()).then(|| data.join("\n"))
}

fn azure_env_value(options: &ProviderRequestOptions, name: &str) -> Option<String> {
    options
        .env
        .as_ref()
        .and_then(|env| env.get(name))
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .or_else(|| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
}

/// Request-scoped Azure endpoint overrides win over the matching environment
/// value, which still applies when the override is absent or blank. This mirrors
/// pi-ai's `AzureEndpointOptions` precedence (azure-openai-config.ts:27-35,
/// :72-105).
fn azure_option_value(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn azure_request_config(
    provider: &AzureOpenAiResponsesProvider,
    options: &ProviderRequestOptions,
) -> Result<(String, String)> {
    let base_url = if let Some(base_url) = azure_option_value(options.azure_base_url.as_deref())
        .or_else(|| azure_env_value(options, "AZURE_OPENAI_BASE_URL"))
    {
        resolve_azure_base_url(Some(base_url), Some(provider.base_url.clone()))?
    } else if let Some(resource) = azure_option_value(options.azure_resource_name.as_deref())
        .or_else(|| azure_env_value(options, "AZURE_OPENAI_RESOURCE_NAME"))
    {
        resolve_azure_base_url(
            Some(format!(
                "https://{}.openai.azure.com/openai/v1",
                resource.trim()
            )),
            Some(provider.base_url.clone()),
        )?
    } else {
        provider.base_url.clone()
    };
    let api_version = azure_option_value(options.azure_api_version.as_deref())
        .or_else(|| azure_env_value(options, "AZURE_OPENAI_API_VERSION"))
        .unwrap_or_else(|| provider.api_version.clone());
    Ok((base_url, api_version))
}

fn azure_request_deployment(
    provider: &AzureOpenAiResponsesProvider,
    options: &ProviderRequestOptions,
) -> String {
    if let Some(deployment) = azure_option_value(options.azure_deployment_name.as_deref()) {
        return deployment;
    }
    let Some(deployment_map) = azure_env_value(options, "AZURE_OPENAI_DEPLOYMENT_NAME_MAP") else {
        return if provider.deployment_name.trim().is_empty() {
            provider.model.clone()
        } else {
            provider.deployment_name.clone()
        };
    };
    let mut deployment = None;
    for entry in deployment_map.split(',') {
        let Some((model, name)) = entry.trim().split_once('=') else {
            continue;
        };
        if model.trim() == provider.model && !name.trim().is_empty() {
            deployment = Some(name.trim().to_owned());
        }
    }
    deployment.unwrap_or_else(|| provider.model.clone())
}

fn azure_request_headers(
    base_url: &str,
    api_key: &str,
    identity: Option<&ClientIdentity>,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    insert_azure_header(
        &mut headers,
        USER_AGENT.as_str(),
        &azure_user_agent(identity),
    )?;
    // Azure OpenAI API keys use `api-key`; a bearer token would select the
    // wrong authentication scheme.
    insert_azure_header(&mut headers, "api-key", api_key)?;
    insert_azure_header(&mut headers, ACCEPT.as_str(), "text/event-stream")?;
    insert_azure_header(&mut headers, CONTENT_TYPE.as_str(), "application/json")?;
    if let Some(attribution) = identity.and_then(|identity| identity.attribution.as_ref()) {
        let host = Url::parse(base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_default();
        if host == "openrouter.ai" || host.ends_with(".openrouter.ai") {
            insert_azure_attribution_headers(&mut headers, attribution, "openrouter")?;
        } else if host == "integrate.api.nvidia.com" {
            insert_azure_attribution_headers(&mut headers, attribution, "nvidia")?;
        } else if host == "opencode.ai" || host.ends_with(".opencode.ai") {
            insert_azure_attribution_headers(&mut headers, attribution, "opencode")?;
        }
    }
    Ok(headers)
}

fn insert_azure_attribution_headers(
    headers: &mut HeaderMap,
    attribution: &ClientAttribution,
    target: &str,
) -> Result<()> {
    match target {
        "openrouter" => {
            insert_azure_header(headers, "HTTP-Referer", &attribution.url)?;
            insert_azure_header(headers, "X-OpenRouter-Title", &attribution.name)?;
            if let Some(categories) = attribution
                .categories
                .as_ref()
                .filter(|categories| !categories.is_empty())
            {
                insert_azure_header(headers, "X-OpenRouter-Categories", &categories.join(","))?;
            }
        }
        "nvidia" => {
            let mut chars = attribution.name.chars();
            let origin = chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default();
            insert_azure_header(headers, "X-BILLING-INVOKE-ORIGIN", &origin)?;
        }
        "opencode" => {
            insert_azure_header(headers, "x-opencode-client", &attribution.name)?;
        }
        _ => {}
    }
    Ok(())
}

fn apply_azure_request_headers(
    headers: &mut HeaderMap,
    defaults: HeaderMap,
    overrides: Option<&crate::ProviderHeaders>,
) -> Result<()> {
    // The shared client may carry model headers. Those defaults take priority
    // over identity headers, matching Pi's model-header-before-request-header
    // merge order. Replace reqwest's generated UA with Vanora's identity.
    for (name, value) in &defaults {
        let should_replace_reqwest_agent = name.as_str() == USER_AGENT.as_str()
            && headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("reqwest/"));
        if !headers.contains_key(name) || should_replace_reqwest_agent {
            headers.insert(name.clone(), value.clone());
        }
    }
    if let Some(overrides) = overrides {
        for (name, value) in overrides {
            let name = HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid Azure OpenAI Responses header name {name:?}"))?;
            if let Some(value) = value {
                let value = HeaderValue::from_str(value).with_context(|| {
                    format!("invalid value for Azure OpenAI Responses header {name}")
                })?;
                headers.insert(name, value);
            } else {
                headers.remove(name);
            }
        }
    }
    Ok(())
}

fn insert_azure_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<()> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("invalid Azure OpenAI Responses header name {name:?}"))?;
    let value = HeaderValue::from_str(value)
        .with_context(|| format!("invalid value for Azure OpenAI Responses header {name}"))?;
    headers.insert(name, value);
    Ok(())
}

fn azure_user_agent(identity: Option<&ClientIdentity>) -> String {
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

fn apply_azure_generation_options(
    request_body: &mut Value,
    supports_reasoning: bool,
    supports_prompt_cache_key: bool,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
    options: &ProviderRequestOptions,
) -> Result<()> {
    if let Some(temperature) = options.temperature {
        if !temperature.is_finite() {
            bail!("Azure OpenAI Responses temperature must be a finite number");
        }
        request_body["temperature"] = json!(temperature);
    }
    if let Some(max_tokens) = options.max_tokens.filter(|max_tokens| *max_tokens > 0) {
        request_body["max_output_tokens"] = json!(max_tokens.max(16));
    }
    if let Some(tool_choice) = &options.tool_choice {
        request_body["tool_choice"] = match tool_choice {
            ToolChoice::Auto => json!("auto"),
            ToolChoice::None => json!("none"),
            ToolChoice::Any | ToolChoice::Required => json!("required"),
            ToolChoice::Function { name } => json!({"type": "function", "name": name}),
        };
    }
    if supports_prompt_cache_key && let Some(session_id) = options.session_id.as_deref() {
        request_body["prompt_cache_key"] = json!(clamp_prompt_cache_key(session_id));
    }

    let reasoning_summary = options
        .reasoning_summary
        .as_deref()
        .filter(|summary| !summary.is_empty());
    if supports_reasoning {
        if let Some(summary) = reasoning_summary
            && !matches!(summary, "auto" | "concise" | "detailed")
        {
            bail!("unsupported Azure OpenAI Responses reasoning summary {summary:?}");
        }
        let requested_reasoning = options
            .reasoning
            .or_else(|| reasoning_summary.map(|_| ThinkingLevel::Medium));
        if let Some(requested) = requested_reasoning {
            let wire_effort = if options.reasoning.is_none() {
                // Pi uses the literal medium effort when a summary alone enables
                // reasoning; it does not resolve this fallback through the model map.
                "medium".to_owned()
            } else {
                let effort = clamp_azure_reasoning(requested, thinking_level_map)?;
                let key = thinking_level_key(effort);
                thinking_level_map
                    .and_then(|mapping| mapping.get(key))
                    .and_then(Option::as_deref)
                    .unwrap_or(key)
                    .to_owned()
            };
            request_body["reasoning"] = json!({
                "effort": wire_effort,
                "summary": reasoning_summary.unwrap_or("auto")
            });
            request_body["include"] = json!(["reasoning.encrypted_content"]);
        } else if !matches!(
            thinking_level_map.and_then(|mapping| mapping.get("off")),
            Some(None)
        ) {
            let off = thinking_level_map
                .and_then(|mapping| mapping.get("off"))
                .and_then(Option::as_deref)
                .unwrap_or("none");
            request_body["reasoning"] = json!({"effort": off});
        }
    }

    // Pi applies model and request sampling parameters after the named fields,
    // so explicit sampling values can override temperature, reasoning, and
    // other request properties. The shared Rust options currently carry only
    // the request-level map; preserve its last-write precedence here.
    if let Some(sampling_params) = &options.sampling_params {
        let payload = request_body
            .as_object_mut()
            .context("Azure OpenAI Responses payload must be an object")?;
        for (name, value) in sampling_params {
            payload.insert(name.clone(), value.clone());
        }
    }

    Ok(())
}

fn clamp_azure_reasoning(
    requested: ThinkingLevel,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
) -> Result<ThinkingLevel> {
    let levels = [
        ThinkingLevel::Minimal,
        ThinkingLevel::Low,
        ThinkingLevel::Medium,
        ThinkingLevel::High,
        ThinkingLevel::Xhigh,
        ThinkingLevel::Max,
    ];
    let requested_index = levels
        .iter()
        .position(|level| *level == requested)
        .context("invalid Azure OpenAI reasoning level")?;
    let supported = |level: ThinkingLevel| {
        let key = thinking_level_key(level);
        match thinking_level_map.and_then(|mapping| mapping.get(key)) {
            Some(None) => false,
            Some(Some(_)) => true,
            None => !matches!(level, ThinkingLevel::Xhigh | ThinkingLevel::Max),
        }
    };
    if supported(requested) {
        return Ok(requested);
    }
    if let Some(level) = levels
        .iter()
        .skip(requested_index + 1)
        .copied()
        .find(|level| supported(*level))
    {
        return Ok(level);
    }
    if let Some(level) = levels[..requested_index]
        .iter()
        .rev()
        .copied()
        .find(|level| supported(*level))
    {
        return Ok(level);
    }
    bail!("Azure OpenAI model has no compatible reasoning level")
}

fn thinking_level_key(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

fn clamp_prompt_cache_key(value: &str) -> String {
    value.chars().take(64).collect()
}

/// Resolve Azure's request-scoped endpoint settings with Pi's precedence:
/// explicit base URL, ambient Azure base URL, resource name, then model URL.
pub(crate) fn resolve_azure_base_url(
    explicit_base_url: Option<String>,
    model_base_url: Option<String>,
) -> Result<String> {
    let env_base_url = std::env::var("AZURE_OPENAI_BASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let resource_base_url = std::env::var("AZURE_OPENAI_RESOURCE_NAME")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(|resource| format!("https://{resource}.openai.azure.com/openai/v1"));
    let value = explicit_base_url
        .filter(|value| !value.trim().is_empty())
        .or(env_base_url)
        .or(resource_base_url)
        .or(model_base_url)
        .context(
            "Azure OpenAI base URL is required. Set AZURE_OPENAI_BASE_URL or AZURE_OPENAI_RESOURCE_NAME, or provide a model base URL.",
        )?;
    let value = value.trim().trim_end_matches('/');
    let url =
        Url::parse(value).with_context(|| format!("invalid Azure OpenAI base URL: {value}"))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        bail!("Azure OpenAI base URL must use http or https");
    }
    Ok(value.to_owned())
}

/// Resolve Azure-specific API version and deployment overrides from the
/// environment when no request-level options are available.
pub(crate) fn azure_api_version() -> String {
    std::env::var("AZURE_OPENAI_API_VERSION")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "v1".to_owned())
}

pub(crate) fn azure_deployment_name(model: &str) -> String {
    let mut deployment = None;
    if let Ok(value) = std::env::var("AZURE_OPENAI_DEPLOYMENT_NAME_MAP") {
        for entry in value.split(',') {
            let Some((model_id, deployment_name)) = entry.trim().split_once('=') else {
                continue;
            };
            if model_id.trim() == model && !deployment_name.trim().is_empty() {
                // Pi applies the map in order, so a later duplicate wins.
                deployment = Some(deployment_name.trim().to_owned());
            }
        }
    }
    deployment.unwrap_or_else(|| model.to_owned())
}

/// Resolve the Azure Responses endpoint and retain Azure's `api-version` query.
///
/// For Azure host roots, mirror Pi's URL normalization to `/openai/v1`. Custom
/// proxy paths and their query parameters are retained. The Azure SDK sends the
/// deployment name in the request body for Responses, rather than inserting it
/// into this endpoint path.
fn responses_endpoint(base_url: &str, api_version: &str) -> Result<Url> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let mut url = Url::parse(trimmed)
        .with_context(|| format!("invalid Azure OpenAI base URL: {base_url}"))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        bail!("Azure OpenAI base URL must use http or https");
    }

    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let azure_host = host.ends_with(".openai.azure.com")
        || host.ends_with(".cognitiveservices.azure.com")
        || host.ends_with(".ai.azure.com");
    let path = url.path().trim_end_matches('/');
    if azure_host
        && (path.is_empty() || path == "/" || path == "/openai" || path == "/openai/v1/responses")
    {
        url.set_path("/openai/v1");
        // Pi strips query parameters when normalizing Azure resource URLs.
        url.set_query(None);
    }

    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("Azure OpenAI base URL cannot be a base"))?
        .pop_if_empty()
        .push("responses");

    let mut query = url
        .query_pairs()
        .filter(|(key, _)| key.as_ref() != "api-version")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    query.push(("api-version".to_owned(), api_version.to_owned()));
    url.set_query(None);
    url.query_pairs_mut().extend_pairs(query);
    Ok(url)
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
        .context("Azure Responses event is missing a valid output_index")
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
                        bail!("Azure Responses custom tool input must be a string, got {other}")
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
                "Azure Responses custom tool call is missing call_id"
            } else {
                "Azure Responses function call is missing call_id"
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
                "Azure Responses custom tool call is missing name"
            } else {
                "Azure Responses function call is missing name"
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
            Some(other) => bail!("Azure Responses custom tool input must be a string, got {other}"),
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
        content.insert(index, super::openai::response_tool_content(&call, &item));
        calls.insert(index, call);
    }
}

fn response_message_text(item: &Value) -> String {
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

fn azure_responses_usage(value: &Value) -> ProviderUsage {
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
    ProviderUsage {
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

fn split_responses_tool_call_id(id: &str) -> (&str, Option<&str>) {
    let mut parts = id.split('|');
    let call_id = parts.next().unwrap_or(id);
    (call_id, parts.next())
}

fn grammar_call_ids(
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
        .map(|call| split_responses_tool_call_id(&call.id).0.to_owned())
        .collect()
}

fn normalize_responses_id(id: &str) -> String {
    // Pi applies a JavaScript regex before slicing, so supplementary Unicode
    // characters become two replacement underscores (one per UTF-16 unit).
    id.encode_utf16()
        .map(|unit| {
            let character = char::from_u32(unit as u32).unwrap_or('_');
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

fn normalize_responses_item_id(id: &str) -> String {
    let id = normalize_responses_id(id);
    if id.starts_with("fc_") {
        id
    } else {
        format!("fc_{id}").chars().take(64).collect()
    }
}

fn response_error(response: &Value) -> String {
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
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
