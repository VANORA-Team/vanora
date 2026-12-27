//! Stateless Gemini Interactions using the developer API key.
//!
//! Vanora owns the conversation and sends typed steps on each turn so that
//! forks, compaction, and model switches all use the same local history.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url, header::HeaderMap};
use serde_json::{Map, Value, json};

use super::{
    ProviderCallContext, ProviderRequestOptions, ToolChoice,
    callbacks::{StreamEventCallback, TextCallback},
    google_genai::{
        GoogleRequestAuth, GoogleSseReader, SendGoogleRequestParams, check_google_response,
        google_replay_content, google_thinking_config, google_tool_schema, response_metadata,
        send_google_request, supports_google_strict_tool_sampling,
    },
    request::apply_on_payload_hook,
    responses_common::prepare_responses_messages,
};
use crate::runtime::{
    AssistantStreamEvent, ProviderUsage,
    model::{
        Completion, Message, PiAssistantContent, PiInputContent, PiTextContent, PiThinkingContent,
        PiToolCall, ToolCall, ToolCallArgumentsStream, ToolSpec, developer_turn_text,
        normalize_tool_call_arguments,
    },
    model_catalog::ModelRecord,
};

const LABEL: &str = "Google Interactions";

pub(super) struct GoogleInteractionsProvider {
    pub(super) client: Client,
    pub(super) context: ProviderCallContext,
    pub(super) base_url: String,
    pub(super) api_key: String,
    pub(super) model_headers: HeaderMap,
    pub(super) model_record: Option<ModelRecord>,
}

impl GoogleInteractionsProvider {
    pub(super) async fn complete_with_stream_events(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut TextCallback<'_>,
        emit: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        let key = options
            .api_key
            .as_ref()
            .map_or(self.api_key.as_str(), |key| key.expose_secret());
        if key.is_empty() {
            bail!("No API key for provider: {}", self.context.provider);
        }
        let mut payload = self.request(messages, system, tools, options)?;
        apply_on_payload_hook(options.on_payload.as_ref(), &mut payload, &self.context).await?;
        let mut endpoint =
            Url::parse(&self.base_url).context("parse Google Interactions API root")?;
        endpoint
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid Google Interactions API root"))?
            .pop_if_empty()
            .push("interactions");
        let response = send_google_request(SendGoogleRequestParams {
            client: &self.client,
            endpoint,
            auth: GoogleRequestAuth::ApiKey(key),
            body: &payload,
            options,
            base_url: &self.base_url,
            model_headers: &self.model_headers,
            provider: &self.context.provider,
            provider_label: LABEL,
        })
        .await?;
        if let Some(hook) = &options.on_response {
            hook(&response_metadata(&response), &self.context).await?;
        }
        let response = check_google_response(response, options.signal.as_ref(), LABEL).await?;
        emit(AssistantStreamEvent::Start)?;
        let mut reader = GoogleSseReader::new(response);
        let mut state = Interaction::default();
        let mut text_error = None;
        let result: Result<()> = async {
            while let Some(data) = reader.next_event(options.signal.as_ref()).await? {
                if data == "[DONE]" {
                    break;
                }
                let event: Value =
                    serde_json::from_str(&data).context("parse Google Interactions event")?;
                if let Some(hook) = &options.on_provider_stream_event {
                    hook(&event, &self.context).await?;
                }
                state.event(
                    &event,
                    &mut |fragment| {
                        if let Err(error) = on_text(fragment) {
                            text_error = Some(error);
                            bail!("Google Interactions text callback failed");
                        }
                        Ok(())
                    },
                    emit,
                )?;
                if state.output.stop_reason.is_some() {
                    return Ok(());
                }
            }
            bail!("Google stream ended before interaction.completed");
        }
        .await;
        if let Some(error) = text_error {
            return Err(error);
        }
        let aborted = options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled());
        let error = if aborted {
            Some(anyhow::anyhow!("Request was aborted"))
        } else {
            result.err()
        };
        if let Some(error) = error {
            state.output.stop_reason = Some(if aborted { "aborted" } else { "error" }.to_owned());
            state.output.error_message = Some(error.to_string());
            state.output.stream_error = Some(error);
        }
        Ok(state.output)
    }

    fn request(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
    ) -> Result<Value> {
        let model = self.model_record.as_ref();
        let supports_images = model.is_none_or(|model| {
            model
                .capabilities
                .input_modalities
                .iter()
                .any(|m| m == "image")
        });
        let mut payload = json!({
            "model": self.context.model,
            "input": input_steps(messages, &self.context, supports_images)?,
            "store": false,
            "stream": true,
        });
        if !system.is_empty() {
            payload["system_instruction"] = json!(system);
        }
        let mut config = Map::new();
        if let Some(limit) = options.max_tokens {
            config.insert("max_output_tokens".into(), json!(limit));
        }
        if let Some(thinking) = google_thinking_config(&self.context.model, model, options)?
            && let Some(level) = thinking["thinkingLevel"]
                .as_str()
                .filter(|s| *s != "THINKING_LEVEL_UNSPECIFIED")
        {
            config.insert("thinking_level".into(), json!(level.to_ascii_lowercase()));
            config.insert("thinking_summaries".into(), json!("auto"));
        }
        if !tools.is_empty() {
            let supports_strict = model
                .and_then(|model| model.compat.as_ref())
                .and_then(|compat| compat["supportsStrictMode"].as_bool())
                .unwrap_or_else(|| supports_google_strict_tool_sampling(&self.context.model));
            let mut strict = false;
            let declarations = tools
                .iter()
                .map(|tool| {
                    let (schema, constrained) = google_tool_schema(tool, supports_strict)?;
                    strict |= constrained;
                    Ok(json!({
                        "type": "function",
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": schema,
                    }))
                })
                .collect::<Result<Vec<_>>>()?;
            payload["tools"] = Value::Array(declarations);
            config.insert("stream_function_call_arguments".into(), json!(true));
            let choice = match &options.tool_choice {
                None | Some(ToolChoice::Auto) if strict => Some(json!("validated")),
                Some(ToolChoice::Required | ToolChoice::Any) => Some(json!("any")),
                Some(ToolChoice::Function { name }) => {
                    Some(json!({"allowed_tools": {"mode": "any", "tools": [name]}}))
                }
                Some(choice) => Some(json!(choice)),
                None => None,
            };
            if let Some(choice) = choice {
                config.insert("tool_choice".into(), choice);
            }
        }
        if !config.is_empty() {
            payload["generation_config"] = Value::Object(config);
        }
        Ok(payload)
    }
}

/// Reuse the stateless transcript repair that closes missing results and
/// excludes tools from failed turns before projecting to Google step types.
fn input_steps(
    messages: &[Message],
    context: &ProviderCallContext,
    supports_images: bool,
) -> Result<Vec<Value>> {
    let mut steps = Vec::new();
    let mut call_names = HashMap::new();
    for message in prepare_responses_messages(messages) {
        match message.as_ref() {
            Message::Developer { text, .. } => steps.push(json!({
                "type": "user_input", "content": [{"type": "text", "text": developer_turn_text(text)}]
            })),
            Message::User(text)
            | Message::UserAt { text, .. }
            | Message::Notification { text, .. } => {
                steps.push(json!({
                    "type": "user_input", "content": [{"type": "text", "text": message.text_for_provider(text)}]
                }));
            }
            Message::UserWithImages { text, images, .. } => {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
                if supports_images {
                    content.extend(images.iter().map(|image| json!({
                        "type": "image",
                        "mime_type": image.mime_type,
                        "data": image.data,
                    })));
                } else if !images.is_empty() {
                    content.push(json!({"type": "text", "text": "(image omitted: model does not support images)"}));
                }
                steps.push(json!({"type": "user_input", "content": content}));
            }
            Message::Assistant {
                replay,
                text,
                tool_calls,
                ..
            } => {
                let mut signed = false;
                for block in google_replay_content(
                    replay.as_deref(),
                    text,
                    tool_calls,
                    &context.provider,
                    &context.api,
                    &context.model,
                ) {
                    match block {
                        PiAssistantContent::Text(part) => append_text(&mut steps, &part.text),
                        PiAssistantContent::Thinking(part) => {
                            let mut step = json!({"type": "thought"});
                            if let Some(signature) = part.thinking_signature {
                                step["signature"] = Value::String(signature);
                                signed = true;
                            }
                            if !part.thinking.trim().is_empty() {
                                step["summary"] = json!([{"type": "text", "text": part.thinking}]);
                            }
                            steps.push(step);
                        }
                        PiAssistantContent::ToolCall(call) => {
                            if !signed {
                                // Google documents this marker for calls imported from other models.
                                steps.push(json!({"type": "thought", "signature": "skip_thought_signature_validator"}));
                                signed = true;
                            }
                            steps.push(json!({
                                "type": "function_call",
                                "id": call.id,
                                "name": call.name,
                                "arguments": call.arguments,
                            }));
                            call_names.insert(call.id, call.name);
                        }
                    }
                }
            }
            Message::ToolResult {
                id,
                content,
                is_error,
                replay,
            } => {
                let name = replay
                    .as_ref()
                    .map(|result| result.tool_name.as_str())
                    .or_else(|| call_names.get(id).map(String::as_str))
                    .with_context(|| {
                        format!("Google function response {id:?} has no matching function call")
                    })?;
                let result = if let Some(result) = replay {
                    let mut text = Vec::new();
                    let mut images = Vec::new();
                    for part in &result.content {
                        match part {
                            PiInputContent::Text(part) => text.push(part.text.as_str()),
                            PiInputContent::Image(image) if supports_images => {
                                images.push(json!({
                                    "type": "image",
                                    "mime_type": image.mime_type,
                                    "data": image.data,
                                }));
                            }
                            PiInputContent::Image(_) => {
                                text.push("(tool image omitted: model does not support images)")
                            }
                        }
                    }
                    let text = text.join("\n");
                    if images.is_empty() {
                        Value::String(text)
                    } else {
                        if !text.is_empty() {
                            images.insert(0, json!({"type": "text", "text": text}));
                        }
                        Value::Array(images)
                    }
                } else {
                    Value::String(content.clone())
                };
                let mut step =
                    json!({"type": "function_result", "call_id": id, "name": name, "result": result});
                if *is_error {
                    step["is_error"] = Value::Bool(true);
                }
                steps.push(step);
            }
            Message::Archived(_) => {}
        }
    }
    Ok(steps)
}

fn append_text(steps: &mut Vec<Value>, text: &str) {
    if text.is_empty() {
        return;
    }
    let part = json!({"type": "text", "text": text});
    if let Some(previous) = steps
        .last_mut()
        .filter(|step| step["type"] == "model_output")
        && let Some(parts) = previous["content"].as_array_mut()
    {
        parts.push(part);
    } else {
        steps.push(json!({"type": "model_output", "content": [part]}));
    }
}

#[derive(Default)]
struct Interaction {
    output: Completion,
    // Wire indices include server-side steps that are not assistant blocks.
    open: HashMap<u64, usize>,
    arguments: HashMap<u64, ToolCallArgumentsStream>,
}

impl Interaction {
    fn event(
        &mut self,
        event: &Value,
        on_text: &mut TextCallback<'_>,
        emit: &mut StreamEventCallback<'_>,
    ) -> Result<()> {
        let index = || event["index"].as_u64().context("Google step missing index");
        match event["event_type"].as_str() {
            Some("step.start") => self.start(index()?, &event["step"], emit)?,
            Some("step.delta") => self.delta(index()?, &event["delta"], on_text, emit)?,
            Some("step.stop") => {
                if let Some(usage) = usage(&event["usage"]) {
                    self.output.usage = Some(usage);
                }
                self.stop(index()?, emit)?;
            }
            Some("interaction.completed") => {
                let turn = &event["interaction"];
                self.output.response_id = turn["id"].as_str().map(str::to_owned);
                self.output.response_model = turn["model"].as_str().map(str::to_owned);
                if let Some(usage) = usage(&turn["usage"]) {
                    self.output.usage = Some(usage);
                }
                let status = turn["status"]
                    .as_str()
                    .context("Google interaction missing status")?;
                self.output.raw_stop_reason = Some(status.to_owned());
                if !self.open.is_empty() {
                    bail!("Google interaction ended with unfinished steps");
                }
                let reason = match status {
                    "completed" if self.output.tool_calls.is_empty() => "stop",
                    "completed" | "requires_action" => "toolUse",
                    "incomplete" | "requires_continuation" => "length",
                    _ => bail!("Google interaction ended with status {status}"),
                };
                self.output.stop_reason = Some(reason.to_owned());
            }
            Some("error") => bail!(
                "{}",
                event["error"]["message"]
                    .as_str()
                    .unwrap_or("Google stream error")
            ),
            _ => {}
        }
        Ok(())
    }

    fn start(
        &mut self,
        index: u64,
        step: &Value,
        emit: &mut StreamEventCallback<'_>,
    ) -> Result<()> {
        let content_index = self.output.content.len();
        let block = match step["type"].as_str() {
            Some("model_output") => {
                emit(AssistantStreamEvent::TextStart { content_index })?;
                PiAssistantContent::Text(PiTextContent {
                    text: String::new(),
                    text_signature: None,
                })
            }
            Some("thought") => {
                emit(AssistantStreamEvent::ThinkingStart { content_index })?;
                PiAssistantContent::Thinking(PiThinkingContent {
                    thinking: String::new(),
                    thinking_signature: step["signature"].as_str().map(str::to_owned),
                    redacted: None,
                })
            }
            Some("function_call") => {
                let name = step["name"]
                    .as_str()
                    .context("Google function call missing name")?
                    .to_owned();
                let id = step["id"]
                    .as_str()
                    .context("Google function call missing ID")?
                    .to_owned();
                emit(AssistantStreamEvent::ToolCallStart {
                    content_index,
                    id: id.clone(),
                    name: name.clone(),
                    arguments: String::new(),
                })?;
                let (arguments, arguments_error) = match &step["arguments"] {
                    Value::Null => crate::runtime::model::missing_tool_arguments(&name),
                    arguments @ Value::Object(_) => {
                        normalize_tool_call_arguments(arguments.clone())
                    }
                    _ => (Value::Null, None),
                };
                PiAssistantContent::ToolCall(PiToolCall {
                    id,
                    name,
                    arguments: arguments.as_object().cloned().unwrap_or_default(),
                    thought_signature: None,
                    namespace: None,
                    arguments_error,
                })
            }
            _ => return Ok(()),
        };
        self.output.content.push(block);
        self.open.insert(index, content_index);
        Ok(())
    }

    fn delta(
        &mut self,
        index: u64,
        delta: &Value,
        on_text: &mut TextCallback<'_>,
        emit: &mut StreamEventCallback<'_>,
    ) -> Result<()> {
        let Some(&content_index) = self.open.get(&index) else {
            return Ok(());
        };
        match (
            &mut self.output.content[content_index],
            delta["type"].as_str(),
        ) {
            (PiAssistantContent::Text(block), Some("text")) => {
                let text = delta["text"]
                    .as_str()
                    .context("Google text delta missing text")?;
                block.text.push_str(text);
                self.output.text.push_str(text);
                on_text(text)?;
                emit(AssistantStreamEvent::TextDelta {
                    content_index,
                    delta: text.to_owned(),
                })?;
            }
            (PiAssistantContent::Thinking(block), Some("thought_summary")) => {
                if let Some(text) = delta["content"]["text"].as_str() {
                    block.thinking.push_str(text);
                    emit(AssistantStreamEvent::ThinkingDelta {
                        content_index,
                        delta: text.to_owned(),
                    })?;
                }
            }
            (PiAssistantContent::Thinking(block), Some("thought_signature")) => {
                if let Some(signature) = delta["signature"].as_str() {
                    block
                        .thinking_signature
                        .get_or_insert_default()
                        .push_str(signature);
                }
            }
            (PiAssistantContent::ToolCall(block), Some("arguments_delta")) => {
                let fragment = delta["arguments"]
                    .as_str()
                    .context("Google argument delta missing arguments")?;
                let args = self.arguments.entry(index).or_default();
                args.append(fragment);
                if let Value::Object(partial) = args.partial() {
                    block.arguments = partial;
                }
                emit(AssistantStreamEvent::ToolCallDelta {
                    content_index,
                    delta: fragment.to_owned(),
                })?;
            }
            _ => {}
        }
        Ok(())
    }

    fn stop(&mut self, index: u64, emit: &mut StreamEventCallback<'_>) -> Result<()> {
        let Some(content_index) = self.open.remove(&index) else {
            return Ok(());
        };
        match &mut self.output.content[content_index] {
            PiAssistantContent::Text(block) => emit(AssistantStreamEvent::TextEnd {
                content_index,
                content: block.text.clone(),
            }),
            PiAssistantContent::Thinking(block) => emit(AssistantStreamEvent::ThinkingEnd {
                content_index,
                content: block.thinking.clone(),
            }),
            PiAssistantContent::ToolCall(call) => {
                let input = if let Some(arguments) = self.arguments.remove(&index) {
                    let (value, error) = arguments.finish(&call.name);
                    call.arguments = value.as_object().cloned().unwrap_or_default();
                    call.arguments_error = error;
                    value
                } else {
                    Value::Object(call.arguments.clone())
                };
                self.output.tool_calls.push(ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input: input.clone(),
                    arguments_error: call.arguments_error.clone(),
                });
                emit(AssistantStreamEvent::ToolCallEnd {
                    content_index,
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: input,
                    arguments_error: call.arguments_error.clone(),
                })
            }
        }
    }
}

fn usage(value: &Value) -> Option<ProviderUsage> {
    let value = value.as_object()?;
    let count = |key: &str| value.get(key).and_then(Value::as_u64).unwrap_or_default();
    let cached = count("total_cached_tokens");
    let thought = count("total_thought_tokens");
    Some(ProviderUsage {
        input_tokens: count("total_input_tokens").saturating_sub(cached),
        output_tokens: count("total_output_tokens").saturating_add(thought),
        cache_read_tokens: cached,
        cache_read_unreported: value
            .get("total_cached_tokens")
            .and_then(Value::as_u64)
            .is_none(),
        cache_write_unreported: true,
        reasoning_tokens: Some(thought),
        total_tokens: count("total_tokens"),
        ..ProviderUsage::default()
    })
}
