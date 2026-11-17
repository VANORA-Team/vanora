//! Context-token estimation shared by the provider adapters, mirroring
//! pi-ai's `packages/ai/src/utils/estimate.ts`.

use serde_json::Value;

use crate::{
    ProviderUsage,
    model::{Message, PiAssistantContent, PiAssistantMessage, PiInputContent, PiUsage, ToolSpec},
};

/// Pi's `ESTIMATED_IMAGE_CHARS`: the placeholder size of one image block.
const ESTIMATED_IMAGE_CHARS: u64 = 4_800;

/// Pi uses `String.length`, which counts UTF-16 code units rather than chars.
fn ecmascript_string_length(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

/// Pi estimates ceil(chars / 3.5) tokens, which is `(chars * 2 + 6) / 7` in
/// integer arithmetic.
fn estimate_tokens_from_chars(chars: u64) -> u64 {
    chars.saturating_mul(2).saturating_add(6) / 7
}

/// Pi `estimateTextTokens`.
pub(crate) fn estimate_text_tokens(text: &str) -> u64 {
    estimate_tokens_from_chars(ecmascript_string_length(text))
}

/// Pi `calculateContextTokens`: the context a usage block describes.
pub(crate) fn calculate_context_tokens(usage: &ProviderUsage) -> u64 {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage
            .input_tokens
            .saturating_add(usage.output_tokens)
            .saturating_add(usage.cache_read_tokens)
            .saturating_add(usage.cache_write_tokens)
    }
}

fn calculate_pi_usage_context_tokens(usage: &PiUsage) -> u64 {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage
            .input
            .saturating_add(usage.output)
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write)
    }
}

/// Pi estimates one tool call as `name.length + JSON.stringify(arguments).length`.
fn tool_call_chars(name: &str, arguments: &Value) -> u64 {
    let arguments = serde_json::to_string(arguments).unwrap_or_else(|_| "undefined".to_owned());
    ecmascript_string_length(name).saturating_add(ecmascript_string_length(&arguments))
}

/// Pi `estimateMessageTokens`.
pub(crate) fn estimate_message_tokens(message: &Message) -> u64 {
    estimate_tokens_from_chars(message_chars(message))
}

fn message_chars(message: &Message) -> u64 {
    match message {
        Message::User(content) => ecmascript_string_length(content),
        Message::UserWithImages { text, images } => ecmascript_string_length(text)
            .saturating_add((images.len() as u64).saturating_mul(ESTIMATED_IMAGE_CHARS)),
        // Pi counts the assistant's ordered content blocks. Transcripts without a
        // replay record only carry the legacy text and tool-call projection, so
        // that projection stands in for the block list.
        Message::Assistant {
            text,
            tool_calls,
            replay,
            ..
        } => replay
            .as_ref()
            .filter(|replay| !replay.content.is_empty())
            .map_or_else(
                || {
                    tool_calls
                        .iter()
                        .fold(ecmascript_string_length(text), |total, call| {
                            total.saturating_add(tool_call_chars(&call.name, &call.input))
                        })
                },
                |replay| {
                    replay.content.iter().fold(0_u64, |total, block| {
                        total.saturating_add(match block {
                            PiAssistantContent::Text(text) => ecmascript_string_length(&text.text),
                            PiAssistantContent::Thinking(thinking) => {
                                ecmascript_string_length(&thinking.thinking)
                            }
                            PiAssistantContent::ToolCall(call) => {
                                tool_call_chars(&call.name, &Value::Object(call.arguments.clone()))
                            }
                        })
                    })
                },
            ),
        Message::ToolResult {
            content, replay, ..
        } => replay.as_ref().map_or_else(
            || ecmascript_string_length(content),
            |result| {
                result.content.iter().fold(0_u64, |total, part| {
                    total.saturating_add(match part {
                        PiInputContent::Text(text) => ecmascript_string_length(&text.text),
                        PiInputContent::Image(_) => ESTIMATED_IMAGE_CHARS,
                    })
                })
            },
        ),
    }
}

/// Pi `estimateToolsTokens`: the serialized tool loadout is measured as text.
///
/// Pi serializes each tool as `{name, description, parameters}`. `ToolSpec` also
/// carries `constrained_sampling` and `execution_mode`, which Pi's tool definition
/// does not include, so they are left out of the estimate.
pub(crate) fn estimate_tools_tokens(tools: &[ToolSpec]) -> u64 {
    if tools.is_empty() {
        return 0;
    }
    let declarations = tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.input_schema,
            })
        })
        .collect::<Vec<_>>();
    estimate_text_tokens(&Value::Array(declarations).to_string())
}

fn assistant_turn_is_incomplete(
    stop_reason: Option<&str>,
    replay: Option<&PiAssistantMessage>,
) -> bool {
    matches!(stop_reason, Some("error" | "aborted"))
        || replay.is_some_and(|replay| {
            matches!(
                replay.stop_reason,
                crate::model::PiStopReason::Error | crate::model::PiStopReason::Aborted
            )
        })
}

/// Index and context tokens of the most recent assistant turn whose usage still
/// describes the current prefix, matching Pi's `getLastAssistantUsageInfo`.
///
/// Unlike Pi, the search does not apply the prefix-timestamp freshness rule:
/// `getLastAssistantUsageInfo` in `estimate.ts` drops a usage block when a newer
/// message was inserted after it (for example a compaction summary), comparing
/// `message.timestamp`. `Message` stores no timestamp, so that comparison has no
/// local equivalent.
fn last_assistant_usage(messages: &[Message]) -> Option<(usize, u64)> {
    for (index, message) in messages.iter().enumerate().rev() {
        let Message::Assistant {
            usage,
            stop_reason,
            replay,
            ..
        } = message
        else {
            continue;
        };
        if assistant_turn_is_incomplete(stop_reason.as_deref(), replay.as_ref()) {
            continue;
        }
        let tokens = replay
            .as_ref()
            .map(|replay| calculate_pi_usage_context_tokens(&replay.usage))
            .filter(|tokens| *tokens > 0)
            .or_else(|| usage.as_ref().map(calculate_context_tokens));
        if let Some(tokens) = tokens.filter(|tokens| *tokens > 0) {
            return Some((index, tokens));
        }
    }
    None
}

/// Pi `estimateContextTokens`: reported usage plus everything after it, or a
/// full character estimate when no usage block applies.
pub(crate) fn estimate_context_tokens(
    messages: &[Message],
    system: &str,
    tools: &[ToolSpec],
) -> u64 {
    if let Some((index, tokens)) = last_assistant_usage(messages) {
        return messages[index + 1..].iter().fold(tokens, |total, message| {
            total.saturating_add(estimate_message_tokens(message))
        });
    }

    let message_tokens = messages.iter().fold(0_u64, |total, message| {
        total.saturating_add(estimate_message_tokens(message))
    });
    estimate_text_tokens(system)
        .saturating_add(estimate_tools_tokens(tools))
        .saturating_add(message_tokens)
}
