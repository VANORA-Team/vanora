//! Maps core agent lifecycle events to Pi's JSON/RPC event wire format.

use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::{Value, json};
use vanora_core::{AgentEvent, AssistantStreamEvent};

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
pub(crate) struct PiJsonEventMapper {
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
        }
    }
}

impl PiJsonEventMapper {
    /// Convert one core event to the Pi wire record(s) that have real lifecycle support.
    pub(crate) fn map(&mut self, event: AgentEvent) -> Result<Vec<Value>> {
        let mut records = Vec::new();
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
                records.push(json!({"type": "agent_start"}));
            }
            AgentEvent::TurnStart { .. } => {
                self.flush_deferred_assistant_update(&mut records);
                self.content_indices.clear();
                self.typed_stream_started = false;
                self.fallback_text_started = false;
                self.fallback_text.clear();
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
            // Edit previews are a TUI/server presentation event, not a Pi JSONL event.
            AgentEvent::ToolCallPreview { .. } => {}
            // These are Vanora runtime diagnostics, not Pi AgentSessionEvents.
            // Cancellation state is already represented by agent_settled.aborted.
            AgentEvent::Warning { .. } | AgentEvent::AgentCancelled => {}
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
                message,
                tool_results,
                ..
            } => {
                self.flush_deferred_assistant_update(&mut records);
                let mut record = json!({"type": "turn_end", "toolResults": tool_results});
                if let Some(message) = message {
                    record["message"] = message;
                }
                records.push(record);
            }
            AgentEvent::AgentEnd => {
                self.flush_deferred_assistant_update(&mut records);
                records.push(self.agent_end_record(false));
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

pub(crate) fn pi_usage(usage: &vanora_core::ProviderUsage) -> Value {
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
    fn pi_json_stream_omits_runtime_diagnostics_but_keeps_settlement() {
        let mut mapper = PiJsonEventMapper::default();

        assert!(
            mapper
                .map(AgentEvent::Warning {
                    message: "internal warning".to_owned(),
                })
                .unwrap()
                .is_empty()
        );
        assert!(mapper.map(AgentEvent::AgentCancelled).unwrap().is_empty());
        assert_eq!(
            mapper
                .map(AgentEvent::AgentSettled { aborted: true })
                .unwrap(),
            vec![json!({"type": "agent_settled", "aborted": true})],
        );
    }

    #[test]
    fn streaming_updates_carry_the_latest_provider_usage() {
        let mut mapper = PiJsonEventMapper::default();
        mapper.map(AgentEvent::AgentStart).unwrap();
        for event in [
            AssistantStreamEvent::Start,
            AssistantStreamEvent::TextStart { content_index: 0 },
            AssistantStreamEvent::TextDelta {
                content_index: 0,
                delta: "hello".to_owned(),
            },
        ] {
            mapper.map(AgentEvent::AssistantStream { event }).unwrap();
        }
        assert!(
            mapper
                .map(AgentEvent::AssistantStream {
                    event: AssistantStreamEvent::TextEnd {
                        content_index: 0,
                        content: "hello".to_owned(),
                    },
                })
                .unwrap()
                .is_empty()
        );
        let records = mapper
            .map(AgentEvent::AssistantStream {
                event: AssistantStreamEvent::Done {
                    stop_reason: Some("stop".to_owned()),
                    usage: Some(vanora_core::ProviderUsage {
                        input_tokens: 100,
                        output_tokens: 5,
                        cache_read_tokens: 3,
                        cache_write_tokens: 2,
                        total_tokens: 110,
                        ..vanora_core::ProviderUsage::default()
                    }),
                },
            })
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["assistantMessageEvent"]["type"], "text_end");
        assert_eq!(records[0]["usage"]["input"], json!(100));
        assert_eq!(records[0]["usage"]["output"], json!(5));
        assert_eq!(records[0]["usage"]["cacheRead"], json!(3));
        assert_eq!(records[0]["usage"]["cacheWrite"], json!(2));
        assert_eq!(records[0]["usage"]["totalTokens"], json!(110));
    }

    #[test]
    fn session_info_event_omits_an_unset_name() {
        let mut mapper = PiJsonEventMapper::default();

        assert_eq!(
            mapper
                .map(AgentEvent::SessionInfoChanged { name: None })
                .unwrap(),
            vec![json!({"type": "session_info_changed"})],
        );
        assert_eq!(
            mapper
                .map(AgentEvent::SessionInfoChanged {
                    name: Some("work".to_owned()),
                })
                .unwrap(),
            vec![json!({"type": "session_info_changed", "name": "work"})],
        );
    }

    #[test]
    fn compaction_events_match_pi_json_shapes() {
        let mut mapper = PiJsonEventMapper::default();

        assert_eq!(
            mapper
                .map(AgentEvent::CompactionStart {
                    reason: vanora_core::CompactionReason::Threshold,
                })
                .unwrap(),
            vec![json!({"type": "compaction_start", "reason": "threshold"})],
        );
        assert_eq!(
            mapper
                .map(AgentEvent::CompactionEnd {
                    reason: vanora_core::CompactionReason::Overflow,
                    result: Some(vanora_core::ManualCompactionResult {
                        summary: Some("summary".to_owned()),
                        tokens_before: 150_000,
                        estimated_tokens_after: 32_000,
                        first_kept_entry_id: Some("entry-1".to_owned()),
                        retained_messages: 3,
                        usage: None,
                    }),
                    aborted: false,
                    will_retry: true,
                    error_message: None,
                })
                .unwrap(),
            vec![json!({
                "type": "compaction_end",
                "reason": "overflow",
                "result": {
                    "summary": "summary",
                    "firstKeptEntryId": "entry-1",
                    "tokensBefore": 150_000,
                    "estimatedTokensAfter": 32_000,
                },
                "aborted": false,
                "willRetry": true,
            })],
        );
        assert_eq!(
            mapper
                .map(AgentEvent::CompactionEnd {
                    reason: vanora_core::CompactionReason::Manual,
                    result: None,
                    aborted: false,
                    will_retry: false,
                    error_message: Some("Compaction failed: provider error".to_owned()),
                })
                .unwrap(),
            vec![json!({
                "type": "compaction_end",
                "reason": "manual",
                "aborted": false,
                "willRetry": false,
                "errorMessage": "Compaction failed: provider error",
            })],
        );
    }
}
