//! Normalize Responses events from either transport while preserving provider-specific
//! terminal statuses, service tiers and compaction results.

use super::{
    ProviderCallContext,
    callbacks::{StreamEventCallback, TextCallback},
    openai::{
        self, backfill_response_reasoning_signatures, raw_responses_stop_reason,
        response_message_text, response_text_content, response_thinking_content,
        response_tool_content, responses_input_transformation_diagnostics,
    },
    responses_common::{
        PartialToolCall, ReasoningDeltaKind, emit_tool_call_start, event_index,
        finish_partial_response_tool_calls, is_client_tool_call, merge_partial_tool_call,
        response_tool_call, set_final_text,
    },
};
use crate::runtime::{
    AssistantStreamEvent, ProviderUsage,
    model::{
        Completion, PiAssistantContent, PiAssistantMessageDiagnostic, PiTextContent,
        PiThinkingContent, ResponsesCompactionOutput, ToolCall, is_server_compaction_item,
    },
    tool_sampling::{append_grammar_tool_input_json_delta, close_grammar_tool_input_json},
};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct StreamResult {
    pub completion: Completion,
    pub compaction_items: Vec<Value>,
    pub output_item_count: usize,
    pub missing_output: bool,
}

#[derive(Default)]
pub(super) struct ResponseStream {
    text_by_index: BTreeMap<usize, String>,
    content_by_index: BTreeMap<usize, PiAssistantContent>,
    reasoning_delta_kinds: BTreeMap<usize, ReasoningDeltaKind>,
    active_text_indexes: BTreeSet<usize>,
    text_delta_indexes: BTreeSet<usize>,
    finalized_text_indexes: BTreeSet<usize>,
    started_tool_indexes: BTreeSet<usize>,
    calls: BTreeMap<usize, ToolCall>,
    partial_calls: BTreeMap<usize, PartialToolCall>,
    compaction_items: Vec<Value>,
    compaction_item: Option<(usize, Value)>,
    timing_by_index: BTreeMap<usize, Value>,
    completed_indexes: BTreeSet<usize>,
    missing_output: bool,
    pub draining: bool,
    grammar_tool_input_properties: BTreeMap<String, String>,
    pub terminal: bool,
    usage: Option<ProviderUsage>,
    model: String,
    codex: bool,
    request_service_tier: Option<String>,
    cost_multiplier: Option<f64>,
    stop_reason: Option<String>,
    pub response_id: Option<String>,
    response_model: Option<String>,
    raw_stop_reason: Option<String>,
    error_message: Option<String>,
    stream_error: Option<anyhow::Error>,
    end_turn: Option<bool>,
    diagnostics: Vec<PiAssistantMessageDiagnostic>,
}

impl ResponseStream {
    pub fn new(
        grammar_tool_input_properties: &BTreeMap<String, String>,
        context: &ProviderCallContext,
        request_service_tier: Option<&str>,
    ) -> Self {
        Self {
            grammar_tool_input_properties: grammar_tool_input_properties.clone(),
            model: context.model.clone(),
            codex: context.api == "openai-codex-responses",
            request_service_tier: request_service_tier.map(str::to_owned),
            ..Self::default()
        }
    }

    pub fn record_error(&mut self, message: String, aborted: bool) {
        self.error_message = Some(message);
        self.stop_reason = Some(if aborted { "aborted" } else { "error" }.to_owned());
        self.terminal = true;
    }

    pub fn record_stream_error(&mut self, error: anyhow::Error, aborted: bool) {
        self.record_error(format!("{error:#}"), aborted);
        self.stream_error = Some(error);
    }

    /// Steering is settled by the original response's terminal event, even
    /// when the service rejects the interrupt or sends no acknowledgement.
    pub fn drain(&mut self, payload: Value) -> Result<()> {
        let id = self.response_id.as_deref().context("missing response ID")?;
        if payload.get("response_id").is_some_and(|value| value != id) {
            bail!("Responses drain received an event for a different response");
        }
        match payload["type"].as_str() {
            Some("response.output_item.done") => {}
            Some("response.completed" | "response.done" | "response.incomplete") => {
                let response = &payload["response"];
                let interrupted = response["status"] == "incomplete"
                    && response["incomplete_details"]["reason"] == "interrupted";
                if response["id"] != id || !(interrupted || response["status"] == "completed") {
                    bail!("Responses drain did not settle the active response");
                }
                // The accumulator also holds streamed drafts. Only a finished
                // output item belongs to the server's continuation prefix.
                self.partial_calls.clear();
                self.text_by_index
                    .retain(|index, _| self.completed_indexes.contains(index));
                self.content_by_index
                    .retain(|index, _| self.completed_indexes.contains(index));
                self.reasoning_delta_kinds
                    .retain(|index, _| self.completed_indexes.contains(index));
            }
            Some("response.created" | "response.failed" | "response.cancelled" | "error") => {
                bail!("Responses drain ended without a reusable response");
            }
            _ => return Ok(()),
        }
        self.consume(payload, &mut |_| Ok(()), &mut |_| Ok(()))
    }

    pub fn consume(
        &mut self,
        payload: Value,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<()> {
        let label = if self.codex {
            "OpenAI Codex Responses"
        } else {
            "OpenAI Responses"
        };
        match payload.get("type").and_then(Value::as_str) {
            Some("response.created") => {
                if let Some(response) = payload.get("response") {
                    self.response_id = response
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    self.response_model = response
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
            }
            Some("response.output_item.added") => {
                let Some(item) = payload.get("item") else {
                    return Ok(());
                };
                if is_client_tool_call(item) {
                    let index = event_index(&payload, label)?;
                    let partial = self.partial_calls.entry(index).or_default();
                    merge_partial_tool_call(
                        partial,
                        item,
                        &self.grammar_tool_input_properties,
                        label,
                    )?;
                    emit_tool_call_start(
                        index,
                        partial,
                        &mut self.started_tool_indexes,
                        on_stream_event,
                    )?;
                } else if item.get("type").and_then(Value::as_str) == Some("message") {
                    let index = event_index(&payload, label)?;
                    self.active_text_indexes.insert(index);
                    on_stream_event(AssistantStreamEvent::TextStart {
                        content_index: index,
                    })?;
                    self.content_by_index.entry(index).or_insert_with(|| {
                        PiAssistantContent::Text(PiTextContent {
                            text: String::new(),
                            text_signature: None,
                        })
                    });
                } else if item.get("type").and_then(Value::as_str) == Some("reasoning") {
                    let index = event_index(&payload, label)?;
                    on_stream_event(AssistantStreamEvent::ThinkingStart {
                        content_index: index,
                    })?;
                    self.content_by_index.entry(index).or_insert_with(|| {
                        PiAssistantContent::Thinking(PiThinkingContent {
                            thinking: String::new(),
                            thinking_signature: None,
                            redacted: None,
                        })
                    });
                }
            }
            Some(
                event_type @ ("response.reasoning_summary_text.delta"
                | "response.reasoning_text.delta"),
            ) => {
                let index = event_index(&payload, label)?;
                let kind = if event_type == "response.reasoning_summary_text.delta" {
                    ReasoningDeltaKind::Summary
                } else {
                    ReasoningDeltaKind::Text
                };
                if let (Some(delta), Some(PiAssistantContent::Thinking(block))) = (
                    payload
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|delta| !delta.is_empty()),
                    self.content_by_index.get_mut(&index),
                ) {
                    let active_kind = *self.reasoning_delta_kinds.entry(index).or_insert(kind);
                    if active_kind == kind {
                        block.thinking.push_str(delta);
                        on_stream_event(AssistantStreamEvent::ThinkingDelta {
                            content_index: index,
                            delta: delta.to_owned(),
                        })?;
                    }
                }
            }
            Some("response.reasoning_summary_part.done") => {
                let index = event_index(&payload, label)?;
                if self.reasoning_delta_kinds.get(&index) != Some(&ReasoningDeltaKind::Text)
                    && let Some(PiAssistantContent::Thinking(block)) =
                        self.content_by_index.get_mut(&index)
                {
                    block.thinking.push_str("\n\n");
                    on_stream_event(AssistantStreamEvent::ThinkingDelta {
                        content_index: index,
                        delta: "\n\n".to_owned(),
                    })?;
                }
            }
            Some("response.output_text.delta") | Some("response.refusal.delta") => {
                let index = event_index(&payload, label)?;
                if self.active_text_indexes.contains(&index)
                    && let Some(delta) = payload.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.text_by_index.entry(index).or_default().push_str(delta);
                    self.text_delta_indexes.insert(index);
                    if let Some(PiAssistantContent::Text(block)) =
                        self.content_by_index.get_mut(&index)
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
                let index = event_index(&payload, label)?;
                let delta = payload
                    .get("delta")
                    .and_then(Value::as_str)
                    .context("Responses tool argument delta is missing delta")?;
                if let Some(partial) = self.partial_calls.get_mut(&index)
                    && !partial.is_custom
                {
                    emit_tool_call_start(
                        index,
                        partial,
                        &mut self.started_tool_indexes,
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
                let index = event_index(&payload, label)?;
                let arguments = payload
                    .get("arguments")
                    .and_then(Value::as_str)
                    .context("Responses completed tool arguments are missing")?;
                if let Some(partial) = self.partial_calls.get_mut(&index)
                    && !arguments.trim().is_empty()
                    && !partial.is_custom
                {
                    // A blank completion marker carries no replacement for streamed arguments.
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
                let index = event_index(&payload, label)?;
                if let Some(partial) = self
                    .partial_calls
                    .get_mut(&index)
                    .filter(|partial| partial.is_custom && !partial.name.is_empty())
                {
                    let delta = payload
                        .get("delta")
                        .and_then(Value::as_str)
                        .context("Responses custom tool input delta is missing delta")?;
                    let input_property = self
                        .grammar_tool_input_properties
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
                            &mut self.started_tool_indexes,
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
                let index = event_index(&payload, label)?;
                if let Some(partial) = self
                    .partial_calls
                    .get_mut(&index)
                    .filter(|partial| partial.is_custom && !partial.name.is_empty())
                {
                    let final_input = payload.get("input").and_then(Value::as_str);
                    let input_property = self
                        .grammar_tool_input_properties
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
                            &mut self.started_tool_indexes,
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
                let index = event_index(&payload, label)?;
                self.completed_indexes.insert(index);
                if let Some(item) = payload.get("item") {
                    match item.get("type").and_then(Value::as_str) {
                        _ if is_client_tool_call(item) => {
                            let partial = self.partial_calls.remove(&index);
                            let call = match response_tool_call(
                                item,
                                partial.as_ref(),
                                &self.grammar_tool_input_properties,
                                label,
                            ) {
                                Ok(call) => call,
                                Err(error) => {
                                    if let Some(partial) = partial {
                                        self.partial_calls.insert(index, partial);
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
                                &mut self.started_tool_indexes,
                                on_stream_event,
                            )?;
                            on_stream_event(AssistantStreamEvent::ToolCallEnd {
                                content_index: index,
                                id: call.id.clone(),
                                name: call.name.clone(),
                                arguments: call.input.clone(),
                                arguments_error: call.arguments_error.clone(),
                            })?;
                            self.content_by_index
                                .insert(index, response_tool_content(&call, item));
                            self.calls.insert(index, call);
                        }
                        Some("compaction") if self.codex => {
                            self.compaction_items.push(item.clone())
                        }
                        Some("compaction") if is_server_compaction_item(item) => {
                            self.compaction_item = Some((index, item.clone()));
                        }
                        Some("message") => {
                            self.active_text_indexes.remove(&index);
                            let final_text = response_message_text(item);
                            set_final_text(
                                index,
                                final_text.clone(),
                                &mut self.text_by_index,
                                &self.text_delta_indexes,
                                &mut self.finalized_text_indexes,
                                on_text,
                            )?;
                            on_stream_event(AssistantStreamEvent::TextEnd {
                                content_index: index,
                                content: final_text.clone(),
                            })?;
                            self.content_by_index
                                .insert(index, response_text_content(item, final_text));
                        }
                        Some("reasoning") => {
                            let fallback = match self.content_by_index.get(&index) {
                                Some(PiAssistantContent::Thinking(block)) => {
                                    block.thinking.as_str()
                                }
                                _ => "",
                            };
                            self.content_by_index.insert(
                                index,
                                response_thinking_content(
                                    item,
                                    fallback,
                                    self.reasoning_delta_kinds.get(&index).copied(),
                                )?,
                            );
                            if let Some(PiAssistantContent::Thinking(block)) =
                                self.content_by_index.get(&index)
                            {
                                on_stream_event(AssistantStreamEvent::ThinkingEnd {
                                    content_index: index,
                                    content: block.thinking.clone(),
                                })?;
                            }
                        }
                        _ => self.record_timing_item(index, item, on_stream_event)?,
                    }
                }
            }
            Some("response.done" | "response.completed" | "response.incomplete") => {
                let response = payload
                    .get("response")
                    .context("Responses terminal event is missing its response")?;
                // Some gateways only return hosted items in the final envelope.
                // Indexing both forms by output_index avoids double replay.
                if let Some(output) = response["output"].as_array() {
                    for (index, item) in output.iter().enumerate() {
                        if !self.completed_indexes.contains(&index) {
                            self.record_timing_item(index, item, on_stream_event)?;
                        }
                    }
                }
                // A gateway may report additional output only in the terminal
                // envelope. The local transcript cannot stand in for those items.
                self.missing_output = response["output"]
                    .as_array()
                    .is_some_and(|output| output.len() > self.completed_indexes.len());
                if self.draining && self.missing_output {
                    bail!("Responses drain is missing completed output items");
                }
                if !self.codex
                    && let Some(output) = response.get("output").and_then(Value::as_array)
                    && let Some((index, item)) = output
                        .iter()
                        .enumerate()
                        .rev()
                        .find(|(_, item)| is_server_compaction_item(item))
                {
                    self.compaction_item = Some((index, item.clone()));
                }
                self.record_metadata(response);
                let mut status = response["status"].as_str().filter(|s| !s.is_empty());
                if self.codex {
                    status = normalized_codex_status(status);
                    self.end_turn = response["end_turn"].as_bool();
                }
                let reason = response["incomplete_details"]["reason"].as_str();
                self.raw_stop_reason = raw_responses_stop_reason(status, reason);
                let reason = reason.filter(|s| !s.is_empty());
                let mapped = match status {
                    _ if self.draining
                        && self.content_by_index.is_empty()
                        && self.timing_by_index.is_empty() =>
                    {
                        "steered"
                    }
                    _ if self.draining => "stop",
                    None | Some("completed" | "queued" | "in_progress") => "stop",
                    Some("incomplete") if reason == Some("max_output_tokens") => "length",
                    Some("incomplete") => {
                        self.error_message = Some(match reason {
                            Some(reason) => format!("Response incomplete: {reason}"),
                            None => "Response incomplete without a provider reason".to_owned(),
                        });
                        "error"
                    }
                    Some("failed" | "cancelled") => {
                        self.error_message = Some("An unknown error occurred".to_owned());
                        "error"
                    }
                    Some(other) => {
                        self.error_message = Some(format!("Unhandled stop reason: {other}"));
                        "error"
                    }
                };
                self.stop_reason = Some(
                    if mapped == "stop"
                        && (!self.calls.is_empty() || !self.partial_calls.is_empty())
                    {
                        "toolUse"
                    } else {
                        mapped
                    }
                    .to_owned(),
                );
                backfill_response_reasoning_signatures(&mut self.content_by_index, response);
                self.diagnostics
                    .extend(responses_input_transformation_diagnostics(
                        response.get("input_transformations"),
                    ));
                self.terminal = true;
            }
            Some("response.failed" | "error") => {
                if let Some(response) = payload.get("response") {
                    self.raw_stop_reason = response["status"].as_str().map(str::to_owned);
                    self.record_metadata(response);
                }
                let message = if self.codex {
                    super::openai_codex::codex_api_error(&payload)
                } else if payload["type"] == "response.failed" {
                    openai::response_error(payload.get("response").unwrap_or(&payload))
                } else {
                    let error = payload
                        .get("error")
                        .filter(|error| error.is_object())
                        .unwrap_or(&payload);
                    format!(
                        "Error Code {}: {}",
                        error["code"].as_str().unwrap_or("undefined"),
                        error["message"].as_str().unwrap_or("undefined")
                    )
                };
                self.record_error(message, false);
            }
            _ => {}
        }
        Ok(())
    }

    fn record_timing_item(
        &mut self,
        index: usize,
        item: &Value,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<()> {
        if !self.codex && openai::is_timing_item(item) {
            if let Some(deadline_ms) = crate::runtime::model::reasoning_deadline_ms(item) {
                on_stream_event(AssistantStreamEvent::ReasoningDeadline { deadline_ms })?;
            }
            self.completed_indexes.insert(index);
            self.timing_by_index.insert(index, item.clone());
        }
        Ok(())
    }

    fn record_metadata(&mut self, response: &Value) {
        if let Some(id) = response["id"].as_str() {
            self.response_id = Some(id.to_owned());
        }
        if let Some(model) = response["model"].as_str() {
            self.response_model = Some(model.to_owned());
        }
        self.usage = response
            .get("usage")
            .filter(|v| v.is_object())
            .and_then(openai::openai_responses_usage);
        let tier = response["service_tier"].as_str();
        let requested = self.request_service_tier.as_deref();
        // Codex sometimes reports default even when it applies the requested tier.
        let tier = if self.codex
            && tier == Some("default")
            && matches!(requested, Some("priority" | "flex"))
        {
            requested
        } else {
            tier.or(requested)
        };
        self.cost_multiplier = openai::openai_service_tier_cost_multiplier(&self.model, tier);
    }

    pub fn finish(mut self) -> StreamResult {
        if !self.terminal {
            let label = if self.codex {
                "OpenAI Codex Responses"
            } else {
                "OpenAI Responses"
            };
            self.record_error(
                format!("{label} stream ended before a terminal response event"),
                false,
            );
        }
        if self.stop_reason.as_deref() == Some("toolUse")
            && let Some((index, partial)) = self.partial_calls.first_key_value()
        {
            let name = if partial.name.is_empty() {
                "<unknown>"
            } else {
                &partial.name
            };
            self.record_error(
                format!("Responses stream completed with an unfinished tool call: {name} at output index {index}"),
                false,
            );
        }
        if self.error_message.is_some() {
            finish_partial_response_tool_calls(
                &mut self.partial_calls,
                &mut self.calls,
                &mut self.content_by_index,
                &self.grammar_tool_input_properties,
                "Responses",
            );
        }
        let responses_compaction = self
            .compaction_item
            .filter(|_| self.error_message.is_none())
            .map(|(index, item)| ResponsesCompactionOutput {
                item,
                preceding_assistant_blocks: self.content_by_index.range(..index).count(),
                preceding_timing_items: self.timing_by_index.range(..index).count(),
            });
        let responses_timing = self
            .timing_by_index
            .into_iter()
            .map(|(index, item)| (self.content_by_index.range(..index).count(), item))
            .collect();
        StreamResult {
            completion: Completion {
                responses_timing,
                text: self.text_by_index.into_values().collect(),
                tool_calls: self.calls.into_values().collect(),
                usage: self.usage,
                cost_multiplier: self.cost_multiplier,
                stop_reason: self.stop_reason,
                response_id: self.response_id,
                content: self.content_by_index.into_values().collect(),
                response_model: self.response_model,
                raw_stop_reason: self.raw_stop_reason,
                error_message: self.error_message,
                stream_error: self.stream_error,
                end_turn: self.end_turn,
                diagnostics: self.diagnostics,
                responses_compaction,
                ..Completion::default()
            },
            compaction_items: self.compaction_items,
            output_item_count: self.completed_indexes.len(),
            missing_output: self.missing_output,
        }
    }
}

fn normalized_codex_status(status: Option<&str>) -> Option<&str> {
    match status {
        Some("completed" | "incomplete" | "failed" | "cancelled" | "queued" | "in_progress") => {
            status
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Some Responses routes send the arguments only in deltas. A blank completion
    // marker must not discard them, and an explicit final object still takes priority.
    #[test]
    fn responses_stream_preserves_deferred_arguments() -> Result<()> {
        let context = ProviderCallContext {
            provider: "openai".into(),
            api: "openai-responses".into(),
            model: "gpt-5".into(),
        };
        let mut stream = ResponseStream::new(&BTreeMap::new(), &context, None);
        let input = json!({"name":"todo","arguments":{"todos":[]}});
        for (index, (delta, done)) in [
            (input.to_string(), ""),
            (input.to_string(), "{}"),
            (String::new(), ""),
        ]
        .into_iter()
        .enumerate()
        {
            let item = json!({"type":"function_call","name":"tool_call","call_id":format!("call_{index}"),"arguments":""});
            for event in [
                json!({"type":"response.output_item.added","output_index":index,"item":item}),
                json!({"type":"response.function_call_arguments.delta","output_index":index,"delta":delta}),
                json!({"type":"response.function_call_arguments.done","output_index":index,"arguments":done}),
                json!({"type":"response.output_item.done","output_index":index,"item":item}),
            ] {
                stream.consume(event, &mut |_| Ok(()), &mut |_| Ok(()))?;
            }
        }
        stream.consume(
            json!({"type":"response.completed","response":{"status":"completed"}}),
            &mut |_| Ok(()),
            &mut |_| Ok(()),
        )?;
        let calls = stream.finish().completion.tool_calls;
        assert_eq!(calls[0].input, input);
        assert_eq!(calls[1].input, json!({}));
        assert!(calls[1].arguments_error.is_none());
        assert!(calls[2].arguments_error.is_some());
        Ok(())
    }

    #[test]
    fn responses_stream_tool_search_call_becomes_a_tool_search_tool_call() {
        let context = ProviderCallContext {
            provider: "openai".into(),
            api: "openai-responses".into(),
            model: "gpt-5".into(),
        };
        let mut stream = ResponseStream::new(&BTreeMap::new(), &context, None);
        let mut seen = Vec::new();
        for event in [
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "type": "tool_search_call",
                    "call_id": "call_search",
                    "execution": "client",
                    "status": "in_progress"
                }
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "tool_search_call",
                    "id": "tsc_1",
                    "call_id": "call_search",
                    "execution": "client",
                    "status": "completed",
                    "arguments": {"query": "browser navigate", "limit": 3}
                }
            }),
            json!({
                "type": "response.completed",
                "response": {"id": "resp_1", "status": "completed", "output": [{}]}
            }),
        ] {
            stream
                .consume(
                    event,
                    &mut |_| panic!("tool search is not assistant text"),
                    &mut |event| {
                        seen.push(event);
                        Ok(())
                    },
                )
                .unwrap();
        }
        let completion = stream.finish().completion;
        assert_eq!(completion.stop_reason.as_deref(), Some("toolUse"));
        assert_eq!(completion.tool_calls.len(), 1);
        let call = &completion.tool_calls[0];
        assert_eq!(call.name, "tool_search");
        assert_eq!(call.id, "call_search");
        assert_eq!(call.input, json!({"query": "browser navigate", "limit": 3}));
        assert!(call.arguments_error.is_none());
        let start = seen
            .iter()
            .find_map(|event| match event {
                AssistantStreamEvent::ToolCallStart { id, name, .. } => {
                    Some((id.as_str(), name.as_str()))
                }
                _ => None,
            })
            .expect("tool search start event");
        assert_eq!(start, ("call_search", "tool_search"));
        let end = seen
            .iter()
            .find_map(|event| match event {
                AssistantStreamEvent::ToolCallEnd {
                    id,
                    name,
                    arguments,
                    ..
                } => Some((id, name, arguments)),
                _ => None,
            })
            .expect("tool search end event");
        assert_eq!(end.0, "call_search");
        assert_eq!(end.1, "tool_search");
        assert_eq!(end.2, &json!({"query": "browser navigate", "limit": 3}));
    }

    #[rstest::rstest]
    #[case::summary_first(true)]
    #[case::raw_text_first(false)]
    fn responses_stream_locks_reasoning_to_first_delta_kind(
        #[case] summary_first: bool,
    ) -> Result<()> {
        let context = ProviderCallContext {
            provider: "openai".into(),
            api: "openai-responses".into(),
            model: "gpt-5".into(),
        };
        let mut stream = ResponseStream::new(&BTreeMap::new(), &context, None);
        let mut events = Vec::new();
        let (
            first_empty,
            first_part,
            second_part,
            third_part,
            fourth_part,
            expected_stream,
            expected_final,
        ) = if summary_first {
            (
                json!({"type": "response.reasoning_text.delta", "output_index": 0, "delta": ""}),
                json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "**Plan**"}),
                json!({"type": "response.reasoning_text.delta", "output_index": 0, "delta": "Raw step 1"}),
                json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "Check tests"}),
                json!({"type": "response.reasoning_text.delta", "output_index": 0, "delta": "Raw step 2"}),
                "**Plan**\n\nCheck tests",
                "**Plan**\n\nCheck tests",
            )
        } else {
            (
                json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": ""}),
                json!({"type": "response.reasoning_text.delta", "output_index": 0, "delta": "Raw step 1\n"}),
                json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "**Plan**"}),
                json!({"type": "response.reasoning_text.delta", "output_index": 0, "delta": "Raw step 2"}),
                json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "Check tests"}),
                "Raw step 1\nRaw step 2",
                "Raw step 1\nRaw step 2",
            )
        };

        for event in [
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_1", "summary": [], "content": []}
            }),
            first_empty,
            first_part,
            second_part,
            json!({"type": "response.reasoning_summary_part.done", "output_index": 0}),
            third_part,
            fourth_part,
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": [
                        {"type": "summary_text", "text": "**Plan**"},
                        {"type": "summary_text", "text": "Check tests"}
                    ],
                    "content": [
                        {"type": "reasoning_text", "text": "Raw step 1\nRaw step 2"}
                    ]
                }
            }),
            json!({
                "type": "response.completed",
                "response": {"id": "resp_1", "status": "completed", "output": [{}]}
            }),
        ] {
            stream.consume(event, &mut |_| Ok(()), &mut |event| {
                events.push(event);
                Ok(())
            })?;
        }

        let streamed = events
            .iter()
            .filter_map(|event| match event {
                AssistantStreamEvent::ThinkingDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect::<String>();
        let ended = events
            .iter()
            .find_map(|event| match event {
                AssistantStreamEvent::ThinkingEnd { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .expect("thinking end event");
        let completion = stream.finish().completion;
        let persisted = completion
            .content
            .iter()
            .find_map(|block| match block {
                PiAssistantContent::Thinking(thinking) => Some(thinking.thinking.as_str()),
                _ => None,
            })
            .expect("persisted thinking block");

        assert_eq!(streamed, expected_stream);
        assert_eq!(ended, expected_final);
        assert_eq!(persisted, expected_final);
        Ok(())
    }
}
