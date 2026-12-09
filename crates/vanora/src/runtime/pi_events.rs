//! Maps core agent lifecycle events to Pi's JSON/RPC event wire format.

use std::collections::BTreeMap;

use crate::runtime::ProviderUsage;
use crate::runtime::{AgentEvent, AssistantStreamEvent};
use anyhow::Result;
use serde_json::{Value, json};

const TOOL_UPDATE_MAX_BYTES: usize = 50 * 1024;
const TOOL_UPDATE_MAX_LINES: usize = 2_000;

struct StreamingToolUpdate {
    name: String,
    args: Value,
    output: String,
    truncated: bool,
}

impl StreamingToolUpdate {
    fn new(name: String, args: Value) -> Self {
        Self {
            name,
            args,
            output: String::new(),
            truncated: false,
        }
    }

    fn append(&mut self, delta: &str, delta_truncated: bool) {
        if delta_truncated {
            // The core deliberately drops older bytes when one output interval
            // exceeds its per-event bound, so only this new suffix is known.
            self.output.clear();
            self.truncated = true;
        }
        self.output.push_str(delta);

        if self.output.len() > TOOL_UPDATE_MAX_BYTES {
            let mut start = self.output.len() - TOOL_UPDATE_MAX_BYTES;
            while !self.output.is_char_boundary(start) {
                start += 1;
            }
            if let Some(newline) = self.output[start..].find('\n') {
                start += newline + 1;
            }
            self.output.drain(..start);
            self.truncated = true;
        }

        let newline_count = self.output.bytes().filter(|byte| *byte == b'\n').count();
        let line_count = newline_count + usize::from(!self.output.ends_with('\n'));
        if line_count > TOOL_UPDATE_MAX_LINES {
            let skipped = line_count - TOOL_UPDATE_MAX_LINES;
            let mut new_start = 0;
            for _ in 0..skipped {
                let Some(relative_newline) = self.output[new_start..].find('\n') else {
                    break;
                };
                new_start += relative_newline + 1;
            }
            self.output.drain(..new_start);
            self.truncated = true;
        }
    }
}

/// Stateful Pi JSON event mapping shared by one-shot JSON and RPC output.
pub struct PiJsonEventMapper {
    messages: Vec<Value>,
    typed_stream_started: bool,
    fallback_text_started: bool,
    fallback_text: String,
    content_indices: BTreeMap<usize, usize>,
    streaming_tools: BTreeMap<String, StreamingToolUpdate>,
    /// Latest provider-reported usage for the current assistant response.
    latest_usage: Value,
    /// A terminal content-block update held until provider usage arrives.
    deferred_assistant_update: Option<Value>,
    /// Whether the most recent turn in the current pass ended with an error.
    last_turn_errored: bool,
    /// An `AgentEnd` held until the next event reveals whether a retry starts.
    deferred_agent_end: bool,
    /// Whether to emit Vanora-specific RPC diagnostics and edit previews.
    include_vanora_extensions: bool,
}

impl Default for PiJsonEventMapper {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            typed_stream_started: false,
            fallback_text_started: false,
            fallback_text: String::new(),
            content_indices: BTreeMap::new(),
            streaming_tools: BTreeMap::new(),
            latest_usage: empty_usage(),
            deferred_assistant_update: None,
            last_turn_errored: false,
            deferred_agent_end: false,
            include_vanora_extensions: false,
        }
    }
}

impl PiJsonEventMapper {
    /// Construct a mapper that also emits Vanora RPC extension events (`warning`
    /// and `tool_execution_preview`) for interactive frontends such as Desktop.
    pub fn with_vanora_extensions() -> Self {
        Self {
            include_vanora_extensions: true,
            ..Self::default()
        }
    }
    /// Convert one core event to the Pi wire record(s) that have real lifecycle support.
    pub fn map(&mut self, event: AgentEvent) -> Result<Vec<Value>> {
        let mut records = Vec::new();
        if !matches!(event, AgentEvent::AutoRetryStart { .. }) {
            self.flush_deferred_agent_end(&mut records, false);
        }
        match event {
            AgentEvent::AgentStart => {
                self.flush_deferred_assistant_update(&mut records);
                self.messages.clear();
                self.content_indices.clear();
                self.streaming_tools.clear();
                self.typed_stream_started = false;
                self.fallback_text_started = false;
                self.fallback_text.clear();
                self.latest_usage = empty_usage();
                self.last_turn_errored = false;
                records.push(json!({"type": "agent_start"}));
            }
            AgentEvent::TurnStart { .. } => {
                self.flush_deferred_assistant_update(&mut records);
                self.content_indices.clear();
                self.typed_stream_started = false;
                self.fallback_text_started = false;
                self.fallback_text.clear();
                self.last_turn_errored = false;
                records.push(json!({"type": "turn_start"}));
            }
            AgentEvent::MessageStart { message } => {
                if message.get("role").and_then(Value::as_str) == Some("assistant") {
                    self.flush_deferred_assistant_update(&mut records);
                    self.typed_stream_started = false;
                    self.fallback_text_started = false;
                    self.fallback_text.clear();
                    self.content_indices.clear();
                    self.latest_usage = message.get("usage").cloned().unwrap_or_else(empty_usage);
                }
                records.push(json!({"type": "message_start", "message": message}));
            }
            AgentEvent::MessageEnd { message } => {
                if message.get("role").and_then(Value::as_str) == Some("assistant") {
                    if let Some(usage) = message.get("usage") {
                        self.latest_usage = usage.clone();
                    }
                    self.flush_deferred_assistant_update(&mut records);
                    if !self.typed_stream_started {
                        records.extend(self.final_assistant_text_end(&message));
                    }
                }
                self.messages.push(message.clone());
                records.push(json!({"type": "message_end", "message": message}));
            }
            AgentEvent::TextDelta { text } => {
                if !self.typed_stream_started {
                    if !self.fallback_text_started {
                        records.push(message_update(
                            json!({"type": "text_start", "contentIndex": 0}),
                            self.latest_usage.clone(),
                        ));
                        self.fallback_text_started = true;
                    }
                    self.fallback_text.push_str(&text);
                    records.push(message_update(
                        json!({
                            "type": "text_delta",
                            "contentIndex": 0,
                            "delta": text,
                        }),
                        self.latest_usage.clone(),
                    ));
                }
            }
            AgentEvent::AssistantStream { event } => {
                if let AssistantStreamEvent::Done { usage, .. } = &event {
                    if let Some(usage) = usage {
                        self.latest_usage = pi_usage(usage);
                    }
                    self.flush_deferred_assistant_update(&mut records);
                } else if matches!(&event, AssistantStreamEvent::Error { .. }) {
                    self.flush_deferred_assistant_update(&mut records);
                } else {
                    self.flush_deferred_assistant_update(&mut records);
                    if matches!(&event, AssistantStreamEvent::Start) {
                        self.typed_stream_started = true;
                    }
                    if let Some(assistant_message_event) = self.assistant_message_event(&event) {
                        if is_terminal_assistant_event(&event) {
                            self.deferred_assistant_update = Some(assistant_message_event);
                        } else {
                            records.push(message_update(
                                assistant_message_event,
                                self.latest_usage.clone(),
                            ));
                        }
                    }
                }
            }
            AgentEvent::ToolCallStart {
                id, name, input, ..
            } => {
                self.streaming_tools.insert(
                    id.clone(),
                    StreamingToolUpdate::new(name.clone(), input.clone()),
                );
                records.push(json!({
                    "type": "tool_execution_start",
                    "toolCallId": id,
                    "toolName": name,
                    "args": input,
                }));
            }
            // Edit previews are omitted from strict Pi JSONL streams unless RPC extensions are enabled.
            AgentEvent::ToolCallPreview { id, details } => {
                if self.include_vanora_extensions {
                    let tool_name = self
                        .streaming_tools
                        .get(&id)
                        .map(|tool| tool.name.clone())
                        .unwrap_or_default();
                    records.push(json!({
                        "type": "tool_execution_preview",
                        "toolCallId": id,
                        "toolName": tool_name,
                        "details": details,
                    }));
                }
            }
            // Runtime warnings are emitted only for Vanora RPC clients; cancellation
            // state is already represented by agent_settled.aborted.
            AgentEvent::Warning { message } => {
                if self.include_vanora_extensions {
                    records.push(json!({
                        "type": "warning",
                        "message": message,
                    }));
                }
            }
            AgentEvent::AgentCancelled => {}
            // Applied pending-switch events are server session-state changes;
            // the headless server publishes them outside the Pi JSON mapper.
            AgentEvent::SessionModelChanged { .. }
            | AgentEvent::SessionThinkingLevelChanged { .. }
            | AgentEvent::SessionSettingsChanged { .. } => {}
            AgentEvent::ToolCallOutput {
                id,
                delta,
                truncated,
            } => {
                if let Some(active) = self.streaming_tools.get_mut(&id) {
                    active.append(&delta, truncated);
                    let details = if active.truncated {
                        json!({"truncated": true})
                    } else {
                        json!({})
                    };
                    records.push(json!({
                        "type": "tool_execution_update",
                        "toolCallId": id,
                        "toolName": active.name,
                        "args": active.args,
                        "partialResult": {
                            "content": [{"type": "text", "text": active.output}],
                            "details": details,
                        },
                    }));
                }
            }
            AgentEvent::ToolCallEnd {
                id,
                name,
                content,
                is_error,
                duration_ms,
                details,
            } => {
                self.streaming_tools.remove(&id);
                let mut pi_event = json!({
                    "type": "tool_execution_end",
                    "toolCallId": id,
                    "toolName": name,
                    "result": {
                        "content": [{"type": "text", "text": content}],
                        "details": details.clone().unwrap_or_else(|| json!({})),
                    },
                    "isError": is_error,
                });
                if let Some(duration_ms) = duration_ms {
                    pi_event["durationMs"] = json!(duration_ms);
                }
                records.push(pi_event);
            }
            AgentEvent::GoalTodoStateChanged { goal, todos } => {
                records.push(serde_json::to_value(AgentEvent::GoalTodoStateChanged {
                    goal,
                    todos,
                })?);
            }
            // A Vanora extension, like the goal state above: Pi reports context usage only in
            // `get_session_stats`.
            AgentEvent::ContextUsage {
                tokens,
                context_window,
            } => {
                records.push(serde_json::to_value(AgentEvent::ContextUsage {
                    tokens,
                    context_window,
                })?);
            }
            AgentEvent::SessionInfoChanged { name } => {
                let mut record = json!({"type": "session_info_changed"});
                if let Some(name) = name {
                    record["name"] = json!(name);
                }
                records.push(record);
            }
            AgentEvent::CompactionStart { reason } => {
                records.push(json!({
                    "type": "compaction_start",
                    "reason": reason,
                }));
            }
            AgentEvent::CompactionEnd {
                reason,
                result,
                aborted,
                will_retry,
                error_message,
            } => {
                let mut record = json!({
                    "type": "compaction_end",
                    "reason": reason,
                    "aborted": aborted,
                    "willRetry": will_retry,
                });
                if let Some(result) = result {
                    let mut pi_result = json!({
                        "tokensBefore": result.tokens_before,
                        "estimatedTokensAfter": result.estimated_tokens_after,
                    });
                    if let Some(summary) = result.summary {
                        pi_result["summary"] = json!(summary);
                    }
                    if let Some(entry_id) = result.first_kept_entry_id {
                        pi_result["firstKeptEntryId"] = json!(entry_id);
                    }
                    if let Some(usage) = result.usage {
                        pi_result["usage"] = pi_usage(&usage);
                    }
                    record["result"] = pi_result;
                }
                if let Some(error_message) = error_message {
                    record["errorMessage"] = json!(error_message);
                }
                records.push(record);
            }
            AgentEvent::TurnEnd {
                stop_reason,
                error_message,
                message,
                tool_results,
                ..
            } => {
                self.flush_deferred_assistant_update(&mut records);
                self.last_turn_errored =
                    stop_reason.as_deref() == Some("error") || error_message.is_some();
                let mut record = json!({"type": "turn_end", "toolResults": tool_results});
                if let Some(message) = message {
                    record["message"] = message;
                }
                records.push(record);
            }
            AgentEvent::AgentEnd => {
                self.flush_deferred_assistant_update(&mut records);
                if self.last_turn_errored {
                    self.deferred_agent_end = true;
                } else {
                    records.push(self.agent_end_record(false));
                }
            }
            AgentEvent::AgentError { message } => {
                self.flush_deferred_assistant_update(&mut records);
                records.push(serde_json::to_value(AgentEvent::AgentError { message })?);
            }
            AgentEvent::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => {
                self.flush_deferred_assistant_update(&mut records);
                self.deferred_agent_end = false;
                records.push(self.agent_end_record(true));
                records.push(json!({
                    "type": "auto_retry_start",
                    "attempt": attempt,
                    "maxAttempts": max_attempts,
                    "delayMs": delay_ms,
                    "errorMessage": error_message,
                }));
            }
            AgentEvent::AutoRetryEnd {
                success,
                attempt,
                final_error,
            } => {
                let mut record = json!({
                    "type": "auto_retry_end",
                    "success": success,
                    "attempt": attempt,
                });
                if let Some(final_error) = final_error {
                    record["finalError"] = json!(final_error);
                }
                records.push(record);
            }
            other => records.push(serde_json::to_value(other)?),
        }
        Ok(records)
    }

    fn flush_deferred_assistant_update(&mut self, records: &mut Vec<Value>) {
        if let Some(event) = self.deferred_assistant_update.take() {
            records.push(message_update(event, self.latest_usage.clone()));
        }
    }

    fn flush_deferred_agent_end(&mut self, records: &mut Vec<Value>, will_retry: bool) {
        if std::mem::take(&mut self.deferred_agent_end) {
            records.push(self.agent_end_record(will_retry));
        }
    }

    fn assistant_message_event(&mut self, event: &AssistantStreamEvent) -> Option<Value> {
        let assistant_event = match event {
            AssistantStreamEvent::Start
            | AssistantStreamEvent::Done { .. }
            | AssistantStreamEvent::Error { .. } => return None,
            AssistantStreamEvent::TextStart {
                content_index: index,
            } => {
                let dense_index = self.content_index(*index);
                json!({"type": "text_start", "contentIndex": dense_index})
            }
            AssistantStreamEvent::TextDelta {
                content_index: index,
                delta,
            } => {
                let dense_index = self.content_index(*index);
                json!({"type": "text_delta", "contentIndex": dense_index, "delta": delta})
            }
            AssistantStreamEvent::TextEnd {
                content_index: index,
                content,
            } => {
                let dense_index = self.content_index(*index);
                json!({"type": "text_end", "contentIndex": dense_index, "content": content})
            }
            AssistantStreamEvent::ThinkingStart {
                content_index: index,
            } => {
                let dense_index = self.content_index(*index);
                json!({"type": "thinking_start", "contentIndex": dense_index})
            }
            AssistantStreamEvent::ThinkingDelta {
                content_index: index,
                delta,
            } => {
                let dense_index = self.content_index(*index);
                json!({"type": "thinking_delta", "contentIndex": dense_index, "delta": delta})
            }
            AssistantStreamEvent::ThinkingEnd {
                content_index: index,
                content,
            } => {
                let dense_index = self.content_index(*index);
                json!({"type": "thinking_end", "contentIndex": dense_index, "content": content})
            }
            AssistantStreamEvent::ToolCallStart {
                content_index: index,
                id,
                name,
                ..
            } => {
                let dense_index = self.content_index(*index);
                json!({
                    "type": "toolcall_start",
                    "contentIndex": dense_index,
                    "id": id,
                    "toolName": name,
                })
            }
            AssistantStreamEvent::ToolCallDelta {
                content_index: index,
                delta,
            } => {
                let dense_index = self.content_index(*index);
                json!({"type": "toolcall_delta", "contentIndex": dense_index, "delta": delta})
            }
            AssistantStreamEvent::ToolCallEnd {
                content_index: index,
                id,
                name,
                arguments,
                arguments_error,
            } => {
                let dense_index = self.content_index(*index);
                let mut tool_call = json!({
                    "type": "toolCall",
                    "id": id,
                    "name": name,
                    "arguments": arguments,
                });
                if let Some(error) = arguments_error {
                    tool_call["argumentsError"] = json!(error);
                }
                json!({
                    "type": "toolcall_end",
                    "contentIndex": dense_index,
                    "toolCall": tool_call,
                })
            }
        };
        Some(assistant_event)
    }

    fn content_index(&mut self, provider_index: usize) -> usize {
        let next = self.content_indices.len();
        *self.content_indices.entry(provider_index).or_insert(next)
    }

    fn agent_end_record(&mut self, will_retry: bool) -> Value {
        self.streaming_tools.clear();
        json!({
            "type": "agent_end",
            "messages": std::mem::take(&mut self.messages),
            "willRetry": will_retry,
        })
    }

    fn final_assistant_text_end(&mut self, message: &Value) -> Vec<Value> {
        if !self.fallback_text_started {
            return Vec::new();
        }
        let usage = message.get("usage").cloned().unwrap_or_else(empty_usage);
        let content = message
            .get("content")
            .and_then(Value::as_array)
            .and_then(|blocks| blocks.first())
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|block| block.get("text"))
            .cloned()
            .unwrap_or_else(|| json!(self.fallback_text));
        vec![message_update(
            json!({
                "type": "text_end",
                "contentIndex": 0,
                "content": content,
            }),
            usage,
        )]
    }
}

fn is_terminal_assistant_event(event: &AssistantStreamEvent) -> bool {
    matches!(
        event,
        AssistantStreamEvent::TextEnd { .. }
            | AssistantStreamEvent::ThinkingEnd { .. }
            | AssistantStreamEvent::ToolCallEnd { .. }
    )
}

fn message_update(assistant_message_event: Value, usage: Value) -> Value {
    json!({
        "type": "message_update",
        "usage": usage,
        "assistantMessageEvent": assistant_message_event,
    })
}

fn empty_usage() -> Value {
    json!({
        "input": 0,
        "output": 0,
        "cacheRead": 0,
        "cacheWrite": 0,
        "totalTokens": 0,
        "cost": {
            "input": 0.0,
            "output": 0.0,
            "cacheRead": 0.0,
            "cacheWrite": 0.0,
            "total": 0.0,
        },
    })
}

pub fn pi_usage(usage: &ProviderUsage) -> Value {
    let cost = usage.cost.as_ref().map_or_else(
        || json!({"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0}),
        |cost| {
            json!({
                "input": cost.input,
                "output": cost.output,
                "cacheRead": cost.cache_read,
                "cacheWrite": cost.cache_write,
                "total": cost.total,
            })
        },
    );
    json!({
        "input": usage.input_tokens,
        "output": usage.output_tokens,
        "cacheRead": usage.cache_read_tokens,
        "cacheWrite": usage.cache_write_tokens,
        "totalTokens": usage.total_tokens,
        "cost": cost,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_pass_emits_single_agent_end_with_messages_and_will_retry_flag() {
        let mut mapper = PiJsonEventMapper::default();
        let failed_message = json!({"role": "assistant", "content": [], "stopReason": "error"});
        let success_message = json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "done"}],
            "stopReason": "stop",
        });

        let mut records = Vec::new();
        for event in [
            AgentEvent::AgentStart,
            AgentEvent::TurnStart { turn: 1 },
            AgentEvent::MessageStart {
                message: failed_message.clone(),
            },
            AgentEvent::MessageEnd {
                message: failed_message.clone(),
            },
            AgentEvent::TurnEnd {
                turn: 1,
                tool_calls: 0,
                usage: None,
                stop_reason: Some("error".to_owned()),
                response_id: None,
                error_message: Some("429".to_owned()),
                message: Some(failed_message.clone()),
                tool_results: Vec::new(),
            },
            AgentEvent::AgentEnd,
            AgentEvent::AutoRetryStart {
                attempt: 1,
                max_attempts: 3,
                delay_ms: 100,
                error_message: "429".to_owned(),
            },
            AgentEvent::AgentStart,
            AgentEvent::TurnStart { turn: 1 },
            AgentEvent::MessageStart {
                message: success_message.clone(),
            },
            AgentEvent::MessageEnd {
                message: success_message.clone(),
            },
            AgentEvent::TurnEnd {
                turn: 1,
                tool_calls: 0,
                usage: None,
                stop_reason: Some("stop".to_owned()),
                response_id: None,
                error_message: None,
                message: Some(success_message.clone()),
                tool_results: Vec::new(),
            },
            AgentEvent::AgentEnd,
            AgentEvent::AutoRetryEnd {
                success: true,
                attempt: 1,
                final_error: None,
            },
            AgentEvent::AgentSettled { aborted: false },
        ] {
            records.extend(mapper.map(event).unwrap());
        }

        let agent_ends: Vec<&Value> = records
            .iter()
            .filter(|record| record["type"] == "agent_end")
            .collect();
        assert_eq!(agent_ends.len(), 2, "{records:?}");
        assert_eq!(agent_ends[0]["willRetry"], true);
        assert_eq!(agent_ends[0]["messages"], json!([failed_message]));
        assert_eq!(agent_ends[1]["willRetry"], false);
        assert_eq!(agent_ends[1]["messages"], json!([success_message]));
    }

    #[test]
    fn non_error_pass_emits_agent_end_immediately_without_waiting_for_settled() {
        let mut mapper = PiJsonEventMapper::default();
        let message = json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "ok"}],
            "stopReason": "stop",
        });
        assert_eq!(mapper.map(AgentEvent::AgentStart).unwrap().len(), 1);
        assert_eq!(
            mapper.map(AgentEvent::TurnStart { turn: 1 }).unwrap().len(),
            1
        );
        assert_eq!(
            mapper
                .map(AgentEvent::MessageStart {
                    message: message.clone(),
                })
                .unwrap()
                .len(),
            1
        );
        assert!(
            !mapper
                .map(AgentEvent::MessageEnd {
                    message: message.clone(),
                })
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            mapper
                .map(AgentEvent::TurnEnd {
                    turn: 1,
                    tool_calls: 0,
                    usage: None,
                    stop_reason: Some("stop".to_owned()),
                    response_id: None,
                    error_message: None,
                    message: Some(message.clone()),
                    tool_results: Vec::new(),
                })
                .unwrap()
                .len(),
            1
        );
        let records = mapper.map(AgentEvent::AgentEnd).unwrap();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["type"], "agent_end");
        assert_eq!(records[0]["willRetry"], false);
        assert_eq!(records[0]["messages"], json!([message]));
    }

    #[test]
    fn rpc_extensions_emit_warning_and_tool_preview_while_default_omits_them() {
        let mut strict = PiJsonEventMapper::default();
        assert!(
            strict
                .map(AgentEvent::Warning {
                    message: "quota alert".to_owned(),
                })
                .unwrap()
                .is_empty()
        );
        assert!(
            strict
                .map(AgentEvent::ToolCallPreview {
                    id: "call-1".to_owned(),
                    details: json!({"diff": "+hello"}),
                })
                .unwrap()
                .is_empty()
        );

        let mut extended = PiJsonEventMapper::with_vanora_extensions();
        extended
            .map(AgentEvent::ToolCallStart {
                id: "call-1".to_owned(),
                name: "edit".to_owned(),
                input: json!({"path": "a.rs"}),
                arguments_error: None,
            })
            .unwrap();
        let preview = extended
            .map(AgentEvent::ToolCallPreview {
                id: "call-1".to_owned(),
                details: json!({"diff": "+hello"}),
            })
            .unwrap();
        assert_eq!(
            preview,
            vec![json!({
                "type": "tool_execution_preview",
                "toolCallId": "call-1",
                "toolName": "edit",
                "details": {"diff": "+hello"},
            })]
        );
        let warning = extended
            .map(AgentEvent::Warning {
                message: "quota alert".to_owned(),
            })
            .unwrap();
        assert_eq!(
            warning,
            vec![json!({
                "type": "warning",
                "message": "quota alert",
            })]
        );
    }
}
