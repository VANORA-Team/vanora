//! Context-token estimation shared by the provider adapters, mirroring
//! pi-ai's `packages/ai/src/utils/estimate.ts` with CJK-aware character weights.

use serde_json::Value;

use crate::runtime::{
    ProviderUsage,
    model::{Message, PiAssistantContent, PiAssistantMessage, PiInputContent, PiUsage, ToolSpec},
};

/// Pi's `ESTIMATED_IMAGE_CHARS`: the placeholder size of one image block.
pub(crate) const ESTIMATED_IMAGE_CHARS: u64 = 4_800;

/// Weighted character units for token estimation. ASCII counts two units so
/// seven units per token preserve Pi's `chars / 3.5` estimate. Non-ASCII text
/// counts one token per UTF-16 code unit, keeping CJK text from being
/// underestimated.
pub(crate) fn char_weight(ch: char) -> u64 {
    if ch.is_ascii() {
        2
    } else {
        7 * ch.len_utf16() as u64
    }
}

/// The weighted length [`estimate_text_tokens`] counts in `text`. Text that arrives in pieces adds up its
/// lengths and estimates the total once, so each piece's rounding does not add up.
pub(crate) fn text_length(text: &str) -> u64 {
    text.chars()
        .map(char_weight)
        .fold(0_u64, u64::saturating_add)
}

/// [`estimate_text_tokens`] for text of [`text_length`] `length` weighted units.
pub(crate) fn estimate_tokens_for_length(length: u64) -> u64 {
    length.saturating_add(6) / 7
}

/// Pi `estimateTextTokens`, adjusted with [`char_weight`] for non-ASCII text.
pub(crate) fn estimate_text_tokens(text: &str) -> u64 {
    estimate_tokens_for_length(text_length(text))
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
fn tool_call_tokens(name: &str, arguments: &Value) -> u64 {
    let arguments = serde_json::to_string(arguments).unwrap_or_else(|_| "undefined".to_owned());
    estimate_text_tokens(name).saturating_add(estimate_text_tokens(&arguments))
}

/// The token estimate of `images` image blocks, each a placeholder of
/// [`ESTIMATED_IMAGE_CHARS`] ASCII characters.
fn image_tokens(images: usize) -> u64 {
    estimate_tokens_for_length(
        (images as u64)
            .saturating_mul(ESTIMATED_IMAGE_CHARS)
            .saturating_mul(2),
    )
}

/// Pi `estimateMessageTokens`.
pub(crate) fn estimate_message_tokens(message: &Message) -> u64 {
    match message {
        Message::User(content) | Message::UserAt { text: content, .. } => {
            estimate_text_tokens(content)
        }
        Message::UserWithImages { text, images, .. } => {
            estimate_text_tokens(text).saturating_add(image_tokens(images.len()))
        }
        Message::Developer { text, .. } => estimate_text_tokens(text),
        Message::Notification { text, .. } => {
            estimate_text_tokens(&message.text_for_provider(text))
        }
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
                        .fold(estimate_text_tokens(text), |total, call| {
                            total.saturating_add(tool_call_tokens(&call.name, &call.input))
                        })
                },
                |replay| {
                    replay.content.iter().fold(0_u64, |total, block| {
                        total.saturating_add(match block {
                            PiAssistantContent::Text(text) => estimate_text_tokens(&text.text),
                            PiAssistantContent::Thinking(thinking) => {
                                estimate_text_tokens(&thinking.thinking)
                            }
                            PiAssistantContent::ToolCall(call) => {
                                tool_call_tokens(&call.name, &Value::Object(call.arguments.clone()))
                            }
                        })
                    })
                },
            ),
        Message::ToolResult {
            content, replay, ..
        } => replay.as_ref().map_or_else(
            || estimate_text_tokens(content),
            |result| {
                result.content.iter().fold(0_u64, |total, part| {
                    total.saturating_add(match part {
                        PiInputContent::Text(text) => estimate_text_tokens(&text.text),
                        PiInputContent::Image(_) => image_tokens(1),
                    })
                })
            },
        ),
        Message::Archived(archived) => archived
            .load_message()
            .map(|loaded| estimate_message_tokens(&loaded))
            .unwrap_or(0),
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
                crate::runtime::model::PiStopReason::Error
                    | crate::runtime::model::PiStopReason::Aborted
            )
        })
}

/// The timestamp Pi records on every message, when this transcript carries it.
///
/// Legacy `User`/`Assistant`/`ToolResult` variants predate timestamps. Replay
/// records and the timestamped user variants carry the original Pi value; a
/// zero timestamp is the documented placeholder for an old transcript, so it is
/// treated as unknown rather than as the Unix epoch.
fn message_timestamp(message: &Message) -> Option<u64> {
    let timestamp = match message {
        Message::User(_) => None,
        Message::UserAt { timestamp, .. } => Some(*timestamp),
        Message::UserWithImages { timestamp, .. } => Some(*timestamp),
        Message::Developer { timestamp, .. } | Message::Notification { timestamp, .. } => {
            Some(*timestamp)
        }
        Message::Assistant { replay, .. } => replay.as_ref().map(|replay| replay.timestamp),
        Message::ToolResult { replay, .. } => replay.as_ref().map(|replay| replay.timestamp),
        Message::Archived(_) => None,
    }?;
    (timestamp > 0).then_some(timestamp)
}

/// Index and context tokens of the most recent assistant turn whose usage still
/// describes the current prefix, matching Pi's `getLastAssistantUsageInfo`.
///
/// Pi walks the transcript forward and tracks the latest timestamp in the
/// prefix; an assistant usage is fresh only when the assistant is at least as
/// new as every message before it. If a newer message was inserted ahead of a
/// response (for example a compaction summary), that response's usage cannot
/// describe the current prefix and is skipped.
///
/// Exact limitation: the legacy `User`, `Assistant` (without `replay`), and
/// `ToolResult` (without `replay`) variants have no timestamp. Messages with an
/// unknown timestamp do not advance the prefix watermark, and an assistant with
/// an unknown timestamp is accepted without a freshness comparison, because
/// there is no value to compare. Transcripts produced by the current adapters
/// carry replay records (and therefore timestamps), so the check applies there.
fn last_assistant_usage(messages: &[Message]) -> Option<(usize, u64)> {
    let mut latest_prefix_timestamp = None::<u64>;
    let mut usage = None;
    for (index, message) in messages.iter().enumerate() {
        if let Some(tokens) = assistant_context_tokens(message) {
            let fresh = match (message_timestamp(message), latest_prefix_timestamp) {
                (Some(timestamp), Some(prefix_timestamp)) => timestamp >= prefix_timestamp,
                _ => true,
            };
            if fresh {
                usage = Some((index, tokens));
            }
        }
        if let Some(timestamp) = message_timestamp(message) {
            latest_prefix_timestamp =
                Some(latest_prefix_timestamp.map_or(timestamp, |latest| latest.max(timestamp)));
        }
    }
    usage
}

/// Context tokens reported by one complete assistant turn, if any.
///
/// Incomplete turns (`error`, `aborted`) and turns without positive usage are
/// ignored, matching Pi's `getLastAssistantUsageInfo`.
pub(crate) fn assistant_context_tokens(message: &Message) -> Option<u64> {
    let Message::Assistant {
        usage,
        stop_reason,
        replay,
        ..
    } = message
    else {
        return None;
    };
    if assistant_turn_is_incomplete(stop_reason.as_deref(), replay.as_deref()) {
        return None;
    }
    replay
        .as_ref()
        .map(|replay| calculate_pi_usage_context_tokens(&replay.usage))
        .filter(|tokens| *tokens > 0)
        .or_else(|| {
            usage
                .as_ref()
                .map(calculate_context_tokens)
                .filter(|tokens| *tokens > 0)
        })
}

/// Pi `estimateContextTokens`: reported usage plus everything after it, or a
/// full character estimate when no usage block applies.
pub(crate) fn estimate_context_tokens(
    messages: &[Message],
    system: &str,
    tools: &[ToolSpec],
) -> u64 {
    // Reported usage already contains the system prompt and the tools of its request.
    let (counted, tokens) = last_assistant_usage(messages).map_or_else(
        || {
            let prefix = estimate_text_tokens(system).saturating_add(estimate_tools_tokens(tools));
            (0, prefix)
        },
        |(index, tokens)| (index + 1, tokens),
    );
    messages[counted..]
        .iter()
        .map(estimate_message_tokens)
        .fold(tokens, u64::saturating_add)
}

/// Pi's `CONTEXT_SAFETY_TOKENS`, the fixed room kept free below the context window.
const CONTEXT_SAFETY_TOKENS: u64 = 4_096;
/// Pi's `CONTEXT_SAFETY_RATIO` (0.15) as a percentage.
const CONTEXT_SAFETY_RATIO_PERCENT: u64 = 15;
/// Pi's `MIN_OUTPUT_WITH_RATIO_MARGIN`.
const MIN_OUTPUT_WITH_RATIO_MARGIN: u64 = 32_768;
/// Pi's `MIN_MAX_TOKENS`.
const MIN_MAX_TOKENS: u64 = 1;

/// The room kept free below the context window for an input the provider counts
/// higher than estimated: Pi's fixed `CONTEXT_SAFETY_TOKENS` or
/// `CONTEXT_SAFETY_RATIO` of the estimated input, whichever is larger.
///
/// Automatic compaction uses the same margin so it stops a request before the
/// provider has to reject it for not fitting even with a minimal output.
pub(crate) fn context_safety_margin(context_tokens: u64) -> u64 {
    // Pi clamps the ratio margin with Math.ceil(input * 0.15).
    let ratio_margin = context_tokens
        .saturating_mul(CONTEXT_SAFETY_RATIO_PERCENT)
        .saturating_add(99)
        / 100;
    CONTEXT_SAFETY_TOKENS.max(ratio_margin)
}

/// Pi `clampMaxTokensToContext`: fit `max_tokens` into the context window while
/// leaving margin for an input the provider counts higher than estimated.
pub(crate) fn clamp_max_tokens_to_context(
    context_window: u64,
    context_tokens: u64,
    max_tokens: u64,
) -> u64 {
    if context_window == 0 {
        return max_tokens.max(MIN_MAX_TOKENS);
    }

    let margin = context_safety_margin(context_tokens);
    let mut room = context_window
        .saturating_sub(context_tokens)
        .saturating_sub(margin);
    if room < MIN_OUTPUT_WITH_RATIO_MARGIN {
        room = MIN_OUTPUT_WITH_RATIO_MARGIN.min(
            context_window
                .saturating_sub(context_tokens)
                .saturating_sub(CONTEXT_SAFETY_TOKENS),
        );
    }
    max_tokens.min(room.max(MIN_MAX_TOKENS))
}

/// Pi `buildBaseOptions` max-token resolution:
/// `clampMaxTokensToContext(model, context, options?.maxTokens ?? model.maxTokens)`.
///
/// `model_max_output_tokens == 0` means the catalog has no record for the model.
/// Pi's `model.maxTokens` is always known, so an unknown ceiling returns `None`
/// and leaves the adapter's own default in place.
pub(crate) fn resolve_base_max_tokens(
    context_window: u64,
    context_tokens: u64,
    model_max_output_tokens: u64,
    requested_max_tokens: Option<u64>,
) -> Option<u64> {
    let max_tokens = match requested_max_tokens {
        Some(requested) => requested,
        None if model_max_output_tokens > 0 => model_max_output_tokens,
        None => return None,
    };
    Some(clamp_max_tokens_to_context(
        context_window,
        context_tokens,
        max_tokens,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    // An estimate that counts the prompt twice shortens the answers of long conversations.
    #[test]
    fn reported_usage_already_contains_the_prompt_and_tools() {
        let system = "s".repeat(70_000);
        let tools = [ToolSpec {
            name: "read".to_owned(),
            description: "d".repeat(35_000),
            input_schema: serde_json::json!({"type": "object"}),
            constrained_sampling: None,
            execution_mode: None,
        }];
        let question = Message::User("question".to_owned());
        let answer = Message::Assistant {
            text: "answer".to_owned(),
            tool_calls: Vec::new(),
            usage: Some(ProviderUsage {
                total_tokens: 31_000,
                ..Default::default()
            }),
            stop_reason: Some("stop".to_owned()),
            response_id: None,
            replay: None,
        };
        let follow_up = Message::User("f".repeat(3_500));
        let first_request = [question.clone()];
        let next_request = [question, answer, follow_up.clone()];

        assert!(estimate_context_tokens(&first_request, &system, &tools) > 30_000);
        assert_eq!(
            estimate_context_tokens(&next_request, &system, &tools),
            31_000 + estimate_message_tokens(&follow_up)
        );
    }

    #[test]
    fn cjk_text_is_weighted_by_character_while_ascii_keeps_pis_ratio() {
        let ascii = "a".repeat(3_500);
        let cjk = "中".repeat(3_500);
        // Pi's chars / 3.5 estimate: 3500 ASCII characters are about 1000 tokens.
        assert_eq!(estimate_text_tokens(&ascii), 1_000);
        // 3500 CJK characters are about 3500 tokens, not 1000.
        assert_eq!(estimate_text_tokens(&cjk), 3_500);
        assert!(estimate_text_tokens(&cjk) > estimate_text_tokens(&ascii) * 3);
        // Non-BMP characters count two UTF-16 code units, so one emoji is two tokens.
        assert_eq!(estimate_text_tokens("🧪"), 2);
    }

    #[test]
    fn clamp_max_tokens_reserves_the_context_safety_margin() {
        const WINDOW: u64 = 200_000;
        const MAX_OUTPUT: u64 = 32_000;

        // Below the margin crossover the clamp leaves the full requested output.
        assert_eq!(
            clamp_max_tokens_to_context(WINDOW, 150_000, MAX_OUTPUT),
            MAX_OUTPUT
        );
        assert!(150_000 + context_safety_margin(150_000) <= WINDOW);

        // At 180,000 tokens the 27,000-token margin no longer fits, so the
        // clamp can only shrink the output instead of preserving it.
        assert!(180_000 + context_safety_margin(180_000) > WINDOW);
        assert!(clamp_max_tokens_to_context(WINDOW, 180_000, MAX_OUTPUT) < MAX_OUTPUT);
    }
}
