//! OpenAI Responses API streaming adapter.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::{
    Client,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT},
};
use serde_json::{Value, json};

use crate::{
    CacheRetention, ClientIdentity, ProviderRequestOptions, ProviderResponse, ProviderUsage,
    StandardUserAgent, ThinkingLevel, ToolChoice, UserAgentMode,
    model::{Completion, Message, ToolCall, ToolSpec},
};

use super::{check_response, stream_sse};

pub(crate) struct OpenAiProvider {
    pub client: Client,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub model_headers: HeaderMap,
    pub compat: Option<Value>,
    pub thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    pub supports_reasoning: bool,
    pub supports_max_output_tokens: bool,
}

impl OpenAiProvider {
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
            .map(crate::provider::SecretString::expose_secret)
            .unwrap_or(&self.api_key);
        let is_chatgpt_sign_in = self.provider == "openai"
            && self.base_url == "https://api.openai.com/v1"
            && !api_key.starts_with("sk-");
        if options
            .temperature
            .is_some_and(|temperature| !temperature.is_finite())
        {
            bail!("OpenAI Responses temperature must be a finite number");
        }
        let messages = prepare_responses_messages(messages);
        let mut input = Vec::with_capacity(messages.len() + 1);
        if !system.is_empty() {
            input.push(json!({"role": "system", "content": system}));
        }
        for (message_index, message) in messages.iter().enumerate() {
            match message {
                Message::User(content) => {
                    input.push(json!({
                        "role": "user",
                        "content": [{"type": "input_text", "text": content}]
                    }));
                }
                Message::UserWithImages { text, images } => {
                    let mut content = Vec::new();
                    if !text.is_empty() {
                        content.push(json!({"type": "input_text", "text": text}));
                    }
                    content.extend(images.iter().map(|image| {
                        json!({
                            "type": "input_image",
                            "detail": "auto",
                            "image_url": image.data_url(),
                        })
                    }));
                    if content.is_empty() {
                        continue;
                    }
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
                        let (call_id, item_id) = split_responses_tool_call_id(&call.id);
                        let mut item = json!({
                            "type": "function_call",
                            "call_id": normalize_responses_id(call_id),
                            "name": call.name,
                            "arguments": call.input.to_string()
                        });
                        if let Some(item_id) = item_id.filter(|id| !id.is_empty()) {
                            item["id"] = json!(normalize_responses_item_id(item_id));
                        }
                        input.push(item);
                    }
                }
                Message::ToolResult { id, content, .. } => {
                    // Responses tool outputs use call_id; the optional output-item ID is
                    // carried only on the preceding function_call item.
                    let (call_id, _) = split_responses_tool_call_id(id);
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": normalize_responses_id(call_id),
                        "output": if content.trim().is_empty() {
                            "(no tool output)"
                        } else {
                            content.as_str()
                        }
                    }));
                }
            }
        }

        let tool_definitions = tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                    // pi-ai's Responses converter defaults function tools to non-strict mode.
                    "strict": false
                })
            })
            .collect::<Vec<_>>();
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
        apply_responses_options(
            &mut request_body,
            self.provider.as_str(),
            self.supports_reasoning,
            self.thinking_level_map.as_ref(),
            self.compat.as_ref(),
            options,
            is_chatgpt_sign_in,
        )?;

        let endpoint = format!("{}/responses", self.base_url);
        let call_context = crate::provider::ProviderCallContext {
            provider: self.provider.clone(),
            api: "openai-responses".to_owned(),
            model: self.model.clone(),
        };
        if let Some(on_payload) = &options.on_payload {
            on_payload(&mut request_body, &call_context).await?;
        }
        let headers = responses_headers(
            &self.provider,
            &self.base_url,
            &self.model_headers,
            self.compat.as_ref(),
            options.identity.as_ref(),
            options,
            api_key,
        )?;
        let mut request = self
            .client
            .post(endpoint)
            .headers(headers)
            .json(&request_body);
        if let Some(timeout_ms) = options.timeout_ms {
            request = request.timeout(Duration::from_millis(timeout_ms));
        }
        let response = request
            .send()
            .await
            .context("send OpenAI Responses request")?;
        if let Some(on_response) = &options.on_response {
            let response_metadata = ProviderResponse {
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
            };
            on_response(&response_metadata, &call_context).await?;
        }
        let response = check_response(response).await?;

        let mut text_by_index = BTreeMap::<usize, String>::new();
        let mut text_delta_indexes = BTreeSet::<usize>::new();
        let mut finalized_text_indexes = BTreeSet::<usize>::new();
        let mut calls = BTreeMap::<usize, ToolCall>::new();
        let mut partial_calls = BTreeMap::<usize, PartialToolCall>::new();
        let mut terminal = false;
        let mut usage = None;
        let mut stop_reason = None;
        let mut response_id = None;

        stream_sse(response, |event| {
            if event == "[DONE]" {
                return Ok(());
            }
            let payload: Value =
                serde_json::from_str(event).context("parse OpenAI Responses stream event")?;
            match payload.get("type").and_then(Value::as_str) {
                Some("response.created") => {
                    response_id = payload
                        .get("response")
                        .and_then(|response| response.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                Some("response.output_item.added") => {
                    let Some(item) = payload.get("item") else {
                        return Ok(());
                    };
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let index = event_index(&payload)?;
                        let partial = partial_calls.entry(index).or_default();
                        merge_partial_tool_call(partial, item);
                    }
                }
                Some("response.output_text.delta") | Some("response.refusal.delta") => {
                    let index = event_index(&payload)?;
                    if let Some(delta) = payload.get("delta").and_then(Value::as_str)
                        && !delta.is_empty()
                    {
                        text_by_index.entry(index).or_default().push_str(delta);
                        text_delta_indexes.insert(index);
                        on_text(delta)?;
                    }
                }
                Some("response.function_call_arguments.delta") => {
                    let index = event_index(&payload)?;
                    let delta = payload
                        .get("delta")
                        .and_then(Value::as_str)
                        .context("OpenAI Responses tool argument delta is missing delta")?;
                    partial_calls
                        .entry(index)
                        .or_default()
                        .arguments
                        .push_str(delta);
                }
                Some("response.function_call_arguments.done") => {
                    let index = event_index(&payload)?;
                    let arguments = payload
                        .get("arguments")
                        .and_then(Value::as_str)
                        .context("OpenAI Responses completed tool arguments are missing")?;
                    partial_calls.entry(index).or_default().arguments = arguments.to_owned();
                }
                Some("response.output_item.done") => {
                    let index = event_index(&payload)?;
                    if let Some(item) = payload.get("item") {
                        match item.get("type").and_then(Value::as_str) {
                            Some("function_call") => {
                                let partial = partial_calls.remove(&index);
                                let call = response_tool_call(item, partial.as_ref())?;
                                calls.insert(index, call);
                            }
                            Some("message") => {
                                let final_text = response_message_text(item);
                                set_final_text(
                                    index,
                                    final_text,
                                    &mut text_by_index,
                                    &text_delta_indexes,
                                    &mut finalized_text_indexes,
                                    on_text,
                                )?;
                            }
                            _ => {}
                        }
                    }
                }
                Some("response.completed") | Some("response.incomplete") => {
                    let event_type = payload
                        .get("type")
                        .and_then(Value::as_str)
                        .expect("matched terminal response event");
                    let response = payload
                        .get("response")
                        .context("OpenAI terminal event is missing its response")?;
                    if let Some(id) = response.get("id").and_then(Value::as_str) {
                        response_id = Some(id.to_owned());
                    }
                    if let Some(raw_usage) = response.get("usage") {
                        usage = openai_responses_usage(raw_usage);
                    }
                    if let Some(output) = response.get("output").and_then(Value::as_array) {
                        for (index, item) in output.iter().enumerate() {
                            match item.get("type").and_then(Value::as_str) {
                                Some("function_call") => {
                                    let partial = partial_calls.remove(&index);
                                    calls
                                        .insert(index, response_tool_call(item, partial.as_ref())?);
                                }
                                Some("message") => {
                                    let final_text = response_message_text(item);
                                    set_final_text(
                                        index,
                                        final_text,
                                        &mut text_by_index,
                                        &text_delta_indexes,
                                        &mut finalized_text_indexes,
                                        on_text,
                                    )?;
                                }
                                _ => {
                                    // Reasoning and custom tool output are not representable
                                    // by the current shared Completion/Message types.
                                }
                            }
                        }
                    }

                    let status = response.get("status").and_then(Value::as_str).unwrap_or(
                        if event_type == "response.incomplete" {
                            "incomplete"
                        } else {
                            "completed"
                        },
                    );
                    let incomplete_reason = response
                        .get("incomplete_details")
                        .and_then(|details| details.get("reason"))
                        .and_then(Value::as_str);
                    stop_reason = Some(match status {
                        "completed" => "stop".to_owned(),
                        "incomplete" if incomplete_reason == Some("max_output_tokens") => {
                            "length".to_owned()
                        }
                        // Completion cannot represent an error stop reason together with
                        // partial usage, so non-length incomplete responses become Err.
                        "incomplete" => bail!(
                            "OpenAI Responses response incomplete: {}",
                            incomplete_reason.unwrap_or("provider did not include a reason")
                        ),
                        "failed" | "cancelled" => {
                            // Completion has no error-message field for retaining usage on
                            // a provider error; expose these terminal states as Result errors.
                            bail!("OpenAI Responses {}: {}", status, response_error(response))
                        }
                        // pi-ai currently maps these unexpected terminal statuses to stop.
                        "in_progress" | "queued" => "stop".to_owned(),
                        other => bail!("unknown OpenAI Responses status {other:?}"),
                    });
                    if stop_reason.as_deref() == Some("stop")
                        && (!calls.is_empty() || !partial_calls.is_empty())
                    {
                        stop_reason = Some("toolUse".to_owned());
                    }
                    terminal = true;
                }
                Some("error") => {
                    bail!(
                        "Error Code {}: {}",
                        payload
                            .get("code")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown"),
                        payload
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("no message")
                    );
                }
                Some("response.failed") | Some("response.cancelled") => {
                    let response = payload.get("response").unwrap_or(&payload);
                    bail!(
                        "OpenAI Responses {}: {}",
                        payload["type"].as_str().unwrap_or("failed"),
                        response_error(response)
                    );
                }
                // The Responses stream includes events for content types the current
                // shared types cannot represent, plus metadata-only lifecycle events.
                _ => {}
            }
            Ok(())
        })
        .await?;

        if !terminal {
            bail!("OpenAI Responses stream ended before a terminal response event");
        }
        if stop_reason.as_deref() == Some("toolUse")
            && let Some((index, partial)) = partial_calls.first_key_value()
        {
            bail!(
                "OpenAI Responses stream completed with an unfinished function call: {} at output index {index}",
                if partial.name.is_empty() {
                    "<unknown>"
                } else {
                    &partial.name
                }
            );
        }

        Ok(Completion {
            text: text_by_index.into_values().collect(),
            tool_calls: calls.into_values().collect(),
            usage,
            stop_reason,
            response_id,
        })
    }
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
                // Pi's Responses converter drops a user block list with no content.
                close_pending_tool_calls(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
                continue;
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

#[derive(Default)]
struct PartialToolCall {
    call_id: String,
    item_id: String,
    name: String,
    arguments: String,
}

fn event_index(payload: &Value) -> Result<usize> {
    payload
        .get("output_index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .context("OpenAI Responses event is missing a valid output_index")
}

fn merge_partial_tool_call(partial: &mut PartialToolCall, item: &Value) {
    if let Some(value) = item.get("call_id").and_then(Value::as_str) {
        partial.call_id = value.to_owned();
    }
    if let Some(value) = item.get("id").and_then(Value::as_str) {
        partial.item_id = value.to_owned();
    }
    if let Some(value) = item.get("name").and_then(Value::as_str) {
        partial.name = value.to_owned();
    }
    if let Some(value) = item.get("arguments").and_then(Value::as_str)
        && !value.is_empty()
    {
        partial.arguments = value.to_owned();
    }
}

fn response_tool_call(item: &Value, partial: Option<&PartialToolCall>) -> Result<ToolCall> {
    let call_id = item
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            partial
                .map(|call| call.call_id.as_str())
                .filter(|id| !id.is_empty())
        })
        .context("OpenAI Responses function call is missing call_id")?;
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            partial
                .map(|call| call.name.as_str())
                .filter(|name| !name.is_empty())
        })
        .context("OpenAI Responses function call is missing name")?;
    let arguments = item
        .get("arguments")
        .filter(|arguments| !arguments.is_null());
    let input = match arguments {
        Some(Value::String(arguments)) if !arguments.is_empty() => {
            serde_json::from_str(arguments).context("parse OpenAI Responses tool arguments")?
        }
        Some(Value::Object(_) | Value::Array(_)) => arguments.expect("matched Some").clone(),
        Some(Value::String(_)) | Some(Value::Null) | None => {
            if let Some(arguments) = partial.map(|call| call.arguments.as_str())
                && !arguments.is_empty()
            {
                serde_json::from_str(arguments)
                    .context("parse streamed OpenAI Responses tool arguments")?
            } else {
                json!({})
            }
        }
        Some(other) => bail!("unsupported OpenAI Responses tool arguments: {other}"),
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
    })
}

fn response_message_text(item: &Value) -> String {
    // Message exposes one text string, so output/refusal blocks are flattened;
    // message phase, annotations, and text signatures cannot be retained here.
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
        ToolChoice::Required => json!("required"),
        ToolChoice::Function { name } => json!({"type": "function", "name": name}),
    }
}

fn apply_responses_options(
    request_body: &mut Value,
    provider: &str,
    supports_reasoning: bool,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
    compat: Option<&Value>,
    options: &ProviderRequestOptions,
    is_chatgpt_sign_in: bool,
) -> Result<()> {
    if let Some(service_tier) = options
        .service_tier
        .as_deref()
        .filter(|service_tier| !service_tier.is_empty())
    {
        request_body["service_tier"] = json!(service_tier);
    }
    let retention = resolve_responses_cache_retention(options);
    let prompt_cache_key_mode = compat
        .and_then(|compat| compat.get("promptCacheKeyMode"))
        .and_then(Value::as_str)
        .unwrap_or("auto");
    if retention != CacheRetention::None && prompt_cache_key_mode != "disabled" {
        if let Some(session_id) = options.session_id.as_deref() {
            request_body["prompt_cache_key"] = json!(clamp_responses_prompt_cache_key(session_id));
        }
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
        if let Some(summary) = options
            .reasoning_summary
            .as_deref()
            .filter(|summary| !summary.is_empty())
        {
            if !matches!(summary, "auto" | "concise" | "detailed") {
                bail!("unsupported OpenAI Responses reasoning summary {summary:?}");
            }
        }
        let requested_reasoning = options.reasoning.or_else(|| {
            options
                .reasoning_summary
                .as_ref()
                .map(|_| ThinkingLevel::Medium)
        });
        let effort = requested_reasoning
            .and_then(|requested| clamp_responses_reasoning(requested, thinking_level_map));
        if let Some(effort) = effort {
            request_body["reasoning"] = json!({
                "effort": effort,
                "summary": options.reasoning_summary.as_deref().unwrap_or("auto")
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
    if configured.as_deref() == Some("none") {
        return CacheRetention::None;
    }
    if configured.as_deref() == Some("long") {
        return CacheRetention::Long;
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

fn responses_headers(
    provider: &str,
    base_url: &str,
    model_headers: &HeaderMap,
    compat: Option<&Value>,
    identity: Option<&ClientIdentity>,
    options: &ProviderRequestOptions,
    api_key: &str,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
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
        let host = reqwest::Url::parse(base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default();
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
        } else if provider == "opencode" || host == "opencode.ai" || host.ends_with(".opencode.ai")
        {
            insert_responses_header(&mut headers, "x-opencode-client", &attribution.name)?;
        }
    }

    for (name, value) in model_headers {
        headers.insert(name.clone(), value.clone());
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

fn split_responses_tool_call_id(id: &str) -> (&str, Option<&str>) {
    id.split_once('|')
        .map_or((id, None), |(call_id, item_id)| (call_id, Some(item_id)))
}

fn normalize_responses_id(id: &str) -> String {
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

fn normalize_responses_item_id(id: &str) -> String {
    let id = normalize_responses_id(id);
    if id.starts_with("fc_") {
        id
    } else {
        format!("fc_{id}").chars().take(64).collect()
    }
}

fn openai_responses_usage(value: &Value) -> Option<ProviderUsage> {
    let reported_input_tokens = value.get("input_tokens")?.as_u64()?;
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
        total_tokens: value
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| reported_input_tokens.saturating_add(output_tokens)),
    })
}

fn response_error(response: &Value) -> String {
    if let Some(error) = response.get("error") {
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
    {
        return format!("incomplete: {reason}");
    }

    "Unknown error (no error details in response)".to_owned()
}
