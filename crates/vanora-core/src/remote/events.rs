//! Decode a Core's Pi-shaped session stream back into agent events.
//!
//! Every client that renders a conversation the way the agent reports it
//! locally, the terminal UI and the text output of a headless run alike,
//! decodes the Core's stream here.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::runtime::{AgentEvent, AssistantStreamEvent, ProviderUsage};

/// Decodes one session stream; it keeps the turn number and the tool output
/// already seen, which the stream's records leave out.
#[derive(Default)]
pub struct RemoteEventDecoder {
    turn: usize,
    tool_output: HashMap<String, String>,
}

impl RemoteEventDecoder {
    /// Decode one event record. Records that are not agent events, such as
    /// the Core's queue or presence updates, return an error.
    pub fn decode(&mut self, mut record: Value) -> Result<AgentEvent> {
        let fields = record.as_object_mut().context("expected an event object")?;
        match fields.get("type").and_then(Value::as_str).unwrap_or("") {
            "agent_start" => {
                self.turn = 0;
                self.tool_output.clear();
            }
            "turn_start" => {
                if !fields.contains_key("turn") {
                    fields.insert("turn".to_owned(), json!(self.turn.saturating_add(1)));
                }
                let event = serde_json::from_value(record)?;
                if let AgentEvent::TurnStart { turn } = event {
                    self.turn = turn;
                }
                return Ok(event);
            }
            "turn_end" if !fields.contains_key("turn") => {
                let message = fields.remove("message");
                let tool_results: Vec<Value> = serde_json::from_value(
                    fields.remove("toolResults").unwrap_or_else(|| json!([])),
                )?;
                return Ok(AgentEvent::TurnEnd {
                    turn: self.turn.max(1),
                    tool_calls: tool_results.len(),
                    usage: message
                        .as_ref()
                        .and_then(|message| pi_usage(&message["usage"])),
                    stop_reason: message
                        .as_ref()
                        .and_then(|message| message["stopReason"].as_str())
                        .map(str::to_owned),
                    response_id: None,
                    error_message: message
                        .as_ref()
                        .and_then(|message| message["errorMessage"].as_str())
                        .map(str::to_owned),
                    message,
                    tool_results,
                });
            }
            "message_update" => {
                let mut update = fields
                    .remove("assistantMessageEvent")
                    .context("missing assistantMessageEvent")?;
                let update_fields = update
                    .as_object_mut()
                    .context("expected assistant message event object")?;
                rename_fields(update_fields, &[("contentIndex", "content_index")]);
                match update_fields
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                {
                    "toolcall_start" => {
                        update_fields.insert("type".into(), json!("tool_call_start"));
                        update_fields.insert("arguments".into(), json!(""));
                        rename_fields(update_fields, &[("toolName", "name")]);
                    }
                    "toolcall_delta" => {
                        update_fields.insert("type".into(), json!("tool_call_delta"));
                    }
                    "toolcall_end" => {
                        update_fields.insert("type".into(), json!("tool_call_end"));
                        let tool = update_fields
                            .remove("toolCall")
                            .context("missing toolCall")?;
                        for (wire, core) in [
                            ("id", "id"),
                            ("name", "name"),
                            ("arguments", "arguments"),
                            ("argumentsError", "arguments_error"),
                        ] {
                            if let Some(value) = tool.get(wire) {
                                update_fields.insert(core.into(), value.clone());
                            }
                        }
                    }
                    _ => {}
                }
                return Ok(match serde_json::from_value(update)? {
                    // The local runner emits a separate text event for the incremental renderer.
                    AssistantStreamEvent::TextDelta { delta, .. } => {
                        AgentEvent::TextDelta { text: delta }
                    }
                    event => AgentEvent::AssistantStream { event },
                });
            }
            "tool_execution_start" => {
                fields.insert("type".into(), json!("tool_call_start"));
                rename_fields(
                    fields,
                    &[
                        ("toolCallId", "id"),
                        ("toolName", "name"),
                        ("args", "input"),
                    ],
                );
                if let Some(id) = fields.get("id").and_then(Value::as_str) {
                    self.tool_output.remove(id);
                }
            }
            "tool_execution_update" => {
                let id = record["toolCallId"]
                    .as_str()
                    .context("missing tool call ID")?;
                let partial = &record["partialResult"];
                let output = result_text(partial)?;
                let previous = self.tool_output.entry(id.to_owned()).or_default();
                let (delta, truncated) = match output.strip_prefix(previous.as_str()) {
                    Some(delta)
                        if !previous.is_empty() || partial["details"]["truncated"] != true =>
                    {
                        (delta, false)
                    }
                    _ => (output.as_str(), true),
                };
                let delta = delta.to_owned();
                *previous = output;
                return Ok(AgentEvent::ToolCallOutput {
                    id: id.to_owned(),
                    delta,
                    truncated,
                });
            }
            "tool_execution_end" => {
                fields.insert("type".into(), json!("tool_call_end"));
                rename_fields(
                    fields,
                    &[
                        ("toolCallId", "id"),
                        ("toolName", "name"),
                        ("isError", "is_error"),
                        ("durationMs", "duration_ms"),
                    ],
                );
                if let Some(id) = fields.get("id").and_then(Value::as_str) {
                    self.tool_output.remove(id);
                }
                let result = fields.remove("result").context("missing tool result")?;
                fields.insert("content".into(), json!(result_text(&result)?));
                if let Some(details) = result.get("details") {
                    fields.insert("details".into(), details.clone());
                }
            }
            // An edit preview, which only clients asking for Vanora's
            // extensions receive.
            "tool_execution_preview" => {
                return Ok(AgentEvent::ToolCallPreview {
                    id: fields
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .context("missing toolCallId")?
                        .to_owned(),
                    details: fields.remove("details").unwrap_or(Value::Null),
                });
            }
            "auto_retry_start" | "auto_retry_end" => rename_fields(
                fields,
                &[
                    ("maxAttempts", "max_attempts"),
                    ("delayMs", "delay_ms"),
                    ("errorMessage", "error_message"),
                    ("finalError", "final_error"),
                ],
            ),
            "compaction_end" => {
                rename_fields(
                    fields,
                    &[
                        ("willRetry", "will_retry"),
                        ("errorMessage", "error_message"),
                    ],
                );
                if let Some(result) = fields.get_mut("result").and_then(Value::as_object_mut) {
                    result.entry("retainedMessages").or_insert(json!(0));
                    if let Some(usage) = result.get_mut("usage")
                        && let Some(decoded) = pi_usage(usage)
                    {
                        *usage = serde_json::to_value(decoded)?;
                    }
                }
            }
            "session_settings_changed" if fields.contains_key("setting") => {
                let enabled = fields
                    .get("value")
                    .and_then(Value::as_bool)
                    .context("missing setting value")?;
                return match fields.get("setting").and_then(Value::as_str) {
                    Some("autoCompactionEnabled") => Ok(AgentEvent::SessionSettingsChanged {
                        auto_compaction_enabled: Some(enabled),
                        auto_retry_enabled: None,
                        ultracode_enabled: None,
                    }),
                    Some("autoRetryEnabled") => Ok(AgentEvent::SessionSettingsChanged {
                        auto_compaction_enabled: None,
                        auto_retry_enabled: Some(enabled),
                        ultracode_enabled: None,
                    }),
                    Some("ultracodeEnabled") => Ok(AgentEvent::SessionSettingsChanged {
                        auto_compaction_enabled: None,
                        auto_retry_enabled: None,
                        ultracode_enabled: Some(enabled),
                    }),
                    _ => bail!("unknown session setting"),
                };
            }
            _ => {}
        }
        Ok(serde_json::from_value(record)?)
    }
}

fn rename_fields(fields: &mut Map<String, Value>, keys: &[(&str, &str)]) {
    for (wire, core) in keys {
        if let Some(value) = fields.remove(*wire) {
            fields.insert((*core).to_owned(), value);
        }
    }
}

fn result_text(result: &Value) -> Result<String> {
    let blocks = result["content"]
        .as_array()
        .context("missing tool result content")?;
    Ok(blocks
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Decode the usage of a Pi message.
pub fn pi_usage(value: &Value) -> Option<ProviderUsage> {
    let count = |key: &str| value[key].as_u64().unwrap_or_default();
    Some(ProviderUsage {
        input_tokens: value["input"].as_u64()?,
        output_tokens: count("output"),
        cache_read_tokens: count("cacheRead"),
        cache_write_tokens: count("cacheWrite"),
        cache_read_unreported: value["cacheReadUnreported"] == true
            || !value["cacheRead"].is_number(),
        cache_write_unreported: value["cacheWriteUnreported"] == true
            || !value["cacheWrite"].is_number(),
        total_tokens: count("totalTokens"),
        cost: serde_json::from_value(value["cost"].clone()).ok(),
        ..ProviderUsage::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_the_servers_pi_stream_and_keeps_turn_lifecycle() -> Result<()> {
        let mut decoder = RemoteEventDecoder::default();
        assert!(matches!(
            decoder.decode(json!({"type":"turn_start"}))?,
            AgentEvent::TurnStart { turn: 1 }
        ));
        let event = decoder.decode(json!({"type":"message_update", "assistantMessageEvent":{
            "type":"text_delta", "contentIndex":2, "delta":"reply"
        }}))?;
        assert!(matches!(event, AgentEvent::TextDelta { text } if text == "reply"));
        assert!(matches!(
            decoder.decode(json!({"type":"turn_end", "toolResults":[]}))?,
            AgentEvent::TurnEnd { turn: 1, .. }
        ));
        // The next turn of the pass takes the next number, and a new pass starts again at 1.
        assert!(matches!(
            decoder.decode(json!({"type":"turn_start"}))?,
            AgentEvent::TurnStart { turn: 2 }
        ));
        decoder.decode(json!({"type":"agent_start"}))?;
        assert!(matches!(
            decoder.decode(json!({"type":"turn_start"}))?,
            AgentEvent::TurnStart { turn: 1 }
        ));
        Ok(())
    }

    #[test]
    fn cumulative_tool_updates_only_append_new_output() -> Result<()> {
        let mut decoder = RemoteEventDecoder::default();
        let update = |text: &str, truncated| {
            json!({"type":"tool_execution_update", "toolCallId":"call", "partialResult":{
                "content":[{"type":"text","text":text}], "details":{"truncated":truncated}
            }})
        };
        assert!(
            matches!(decoder.decode(update("first\n", false))?, AgentEvent::ToolCallOutput { delta, truncated: false, .. } if delta == "first\n")
        );
        assert!(
            matches!(decoder.decode(update("first\nsecond\n", false))?, AgentEvent::ToolCallOutput { delta, truncated: false, .. } if delta == "second\n")
        );
        assert!(
            matches!(decoder.decode(update("new tail", true))?, AgentEvent::ToolCallOutput { delta, truncated: true, .. } if delta == "new tail")
        );
        Ok(())
    }

    #[test]
    fn decodes_the_extension_records_a_terminal_asks_for() -> Result<()> {
        // The Core encodes warnings and edit previews with the mapper the
        // terminal decodes: a round trip keeps them.
        let mut mapper = crate::runtime::pi_events::PiJsonEventMapper::with_vanora_extensions();
        let mut decoder = RemoteEventDecoder::default();
        let mut round_trip = |event| -> Result<Vec<AgentEvent>> {
            mapper
                .map(event)?
                .into_iter()
                .map(|record| decoder.decode(record))
                .collect()
        };
        let warning = round_trip(AgentEvent::Warning {
            message: "sandbox unavailable".to_owned(),
        })?;
        assert!(
            matches!(warning.as_slice(), [AgentEvent::Warning { message }] if message == "sandbox unavailable")
        );
        let preview = round_trip(AgentEvent::ToolCallPreview {
            id: "call-1".to_owned(),
            details: json!({ "diff": "+hello" }),
        })?;
        assert!(
            matches!(preview.as_slice(), [AgentEvent::ToolCallPreview { id, details }] if id == "call-1" && details["diff"] == "+hello")
        );
        Ok(())
    }
}
