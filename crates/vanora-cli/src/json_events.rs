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
#[derive(Default)]
pub(crate) struct PiJsonEventMapper {
    messages: Vec<Value>,
    typed_stream_started: bool,
    fallback_text_started: bool,
    fallback_text: String,
    content_indices: BTreeMap<usize, usize>,
    streaming_tools: BTreeMap<String, StreamingToolUpdate>,
}

impl PiJsonEventMapper {
    /// Convert one core event to the Pi wire record(s) that have real lifecycle support.
    pub(crate) fn map(&mut self, event: AgentEvent) -> Result<Vec<Value>> {
        let mut records = Vec::new();
        match event {
            AgentEvent::AgentStart => {
                self.messages.clear();
                self.content_indices.clear();
                self.streaming_tools.clear();
                self.typed_stream_started = false;
                self.fallback_text_started = false;
                self.fallback_text.clear();
                records.push(json!({"type": "agent_start"}));
            }
            AgentEvent::TurnStart { turn } => {
                self.content_indices.clear();
                self.typed_stream_started = false;
                self.fallback_text_started = false;
                self.fallback_text.clear();
                records.push(json!({"type": "turn_start", "turn": turn}));
            }
            AgentEvent::MessageStart { message } => {
                if message.get("role").and_then(Value::as_str) == Some("assistant") {
                    self.typed_stream_started = false;
                    self.fallback_text_started = false;
                    self.fallback_text.clear();
                    self.content_indices.clear();
                }
                records.push(json!({"type": "message_start", "message": message}));
            }
            AgentEvent::MessageEnd { message } => {
                if message.get("role").and_then(Value::as_str) == Some("assistant")
                    && !self.typed_stream_started
                {
                    records.extend(self.final_assistant_text_end(&message));
                }
                self.messages.push(message.clone());
                records.push(json!({"type": "message_end", "message": message}));
            }
            AgentEvent::TextDelta { text } => {
                if !self.typed_stream_started {
                    if !self.fallback_text_started {
                        records.push(message_update(
                            json!({"type": "text_start", "contentIndex": 0}),
                            empty_usage(),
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
                        empty_usage(),
                    ));
                }
                records.push(json!({"type": "text_delta", "text": text}));
            }
            AgentEvent::AssistantStream { event } => {
                if matches!(&event, AssistantStreamEvent::Start) {
                    self.typed_stream_started = true;
                }
                if let Some(assistant_message_event) = self.assistant_message_event(&event) {
                    records.push(message_update(assistant_message_event, empty_usage()));
                }
                records.push(serde_json::to_value(AgentEvent::AssistantStream { event })?);
            }
            AgentEvent::ToolCallStart {
                id,
                name,
                input,
                arguments_error,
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
                records.push(serde_json::to_value(AgentEvent::ToolCallStart {
                    id,
                    name,
                    input,
                    arguments_error,
                })?);
            }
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
                records.push(json!({
                    "type": "tool_call_output",
                    "id": id,
                    "delta": delta,
                    "truncated": truncated,
                }));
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
                records.push(serde_json::to_value(AgentEvent::ToolCallEnd {
                    id,
                    name,
                    content,
                    is_error,
                    details,
                    duration_ms,
                })?);
            }
            AgentEvent::GoalTodoStateChanged { goal, todos } => {
                records.push(serde_json::to_value(AgentEvent::GoalTodoStateChanged {
                    goal,
                    todos,
                })?);
            }
            AgentEvent::TurnEnd {
                turn,
                tool_calls,
                usage,
                stop_reason,
                response_id,
                error_message,
                message,
                tool_results,
            } => {
                let mut record = serde_json::to_value(AgentEvent::TurnEnd {
                    turn,
                    tool_calls,
                    usage,
                    stop_reason,
                    response_id,
                    error_message,
                    message: message.clone(),
                    tool_results: tool_results.clone(),
                })?;
                if let Some(message) = message {
                    record["message"] = message;
                }
                record["toolResults"] = json!(tool_results);
                records.push(record);
            }
            AgentEvent::AgentEnd => {
                records.push(self.agent_end_record(false));
            }
            AgentEvent::AgentError { message } => {
                records.push(serde_json::to_value(AgentEvent::AgentError { message })?);
            }
            AgentEvent::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => {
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
