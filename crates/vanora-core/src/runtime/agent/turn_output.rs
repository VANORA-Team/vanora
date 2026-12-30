//! Transcript records and event output for completed and cancelled turns.

use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde_json::Value;

use crate::runtime::{
    AgentEvent, AssistantStreamEvent, ProviderUsage,
    model::{
        Completion, Message, PiAssistantContent, PiInputContent, PiStopReason, PiTextContent,
        PiThinkingContent, PiToolResultMessage, ToolCall, UserInput,
        pending_pi_assistant_event_value,
    },
    provider::{ProviderClient, estimate},
    session_read::{MIN_TIMED_RESPONSE_MS, MIN_TIMED_TOKENS},
};

/// Coalesces chunks unpacked from the same buffered network read into a segment's initial
/// arrival burst so pre-generated tokens are not credited to the subsequent elapsed window.
const INITIAL_BURST_WINDOW: Duration = Duration::from_millis(5);

/// When a block has closed and no token arrives for at least this long, start a new writing
/// segment instead of counting the non-writing server pause as generation time.
const INTER_BLOCK_PAUSE_SPLIT: Duration = Duration::from_millis(500);

/// Placeholder Bedrock emits once when opaque encrypted reasoning bytes arrive.
const REDACTED_THINKING_PLACEHOLDER: &str = "[Reasoning redacted]";

#[derive(Clone, Copy, Debug)]
struct StreamSegment {
    first_at: Instant,
    initial_end_at: Instant,
    last_at: Instant,
    initial_len: u64,
    after_len: u64,
}

#[derive(Clone, Debug, Default)]
struct StreamWindow {
    first_at: Option<Instant>,
    active: Option<StreamSegment>,
    /// Whether the active block has ended, meaning a long gap before the next token is an
    /// inter-block pause rather than slow continuous generation inside one block.
    at_block_boundary: bool,
    completed_elapsed: Duration,
    completed_initial_len: u64,
    completed_after_len: u64,
}

impl StreamWindow {
    fn commit_active(&mut self) {
        if let Some(seg) = self.active.take() {
            self.completed_elapsed = self
                .completed_elapsed
                .saturating_add(seg.last_at.saturating_duration_since(seg.initial_end_at));
            self.completed_initial_len = self.completed_initial_len.saturating_add(seg.initial_len);
            self.completed_after_len = self.completed_after_len.saturating_add(seg.after_len);
        }
    }

    fn record_chunk(&mut self, len: u64, now: Instant) {
        if len == 0 {
            return;
        }
        self.first_at.get_or_insert(now);
        if let Some(seg) = self.active
            && self.at_block_boundary
            && now.saturating_duration_since(seg.last_at) >= INTER_BLOCK_PAUSE_SPLIT
        {
            self.commit_active();
        }
        if let Some(seg) = &mut self.active {
            if seg.after_len == 0
                && now.saturating_duration_since(seg.first_at) <= INITIAL_BURST_WINDOW
            {
                seg.initial_end_at = now;
                seg.last_at = now;
                seg.initial_len = seg.initial_len.saturating_add(len);
            } else {
                seg.last_at = now;
                seg.after_len = seg.after_len.saturating_add(len);
            }
        } else {
            self.active = Some(StreamSegment {
                first_at: now,
                initial_end_at: now,
                last_at: now,
                initial_len: len,
                after_len: 0,
            });
        }
        self.at_block_boundary = false;
    }

    fn mark_block_end(&mut self) {
        self.at_block_boundary = true;
    }

    fn interrupt_phase(&mut self) {
        self.commit_active();
        self.at_block_boundary = false;
    }

    fn totals(&self) -> (Duration, u64, u64) {
        let mut elapsed = self.completed_elapsed;
        let mut initial_len = self.completed_initial_len;
        let mut after_len = self.completed_after_len;
        if let Some(seg) = self.active {
            elapsed =
                elapsed.saturating_add(seg.last_at.saturating_duration_since(seg.initial_end_at));
            initial_len = initial_len.saturating_add(seg.initial_len);
            after_len = after_len.saturating_add(seg.after_len);
        }
        (elapsed, initial_len, after_len)
    }
}

fn responses_has_raw_reasoning_content(content: &[PiAssistantContent]) -> bool {
    content.iter().any(|block| {
        let PiAssistantContent::Thinking(thinking) = block else {
            return false;
        };
        let Some(signature) = thinking.thinking_signature.as_deref() else {
            return false;
        };
        serde_json::from_str::<Value>(signature)
            .ok()
            .and_then(|item| {
                item.get("content").and_then(Value::as_array).map(|parts| {
                    parts.iter().any(|part| {
                        part.get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|text| !text.is_empty())
                    })
                })
            })
            .unwrap_or(false)
    })
}

/// Measures a provider response's TTFT and active writing window directly on the runtime stream
/// so prefill waits, unstreamed or summarized reasoning, initial buffered bursts, inter-block
/// pauses, and post-token server work do not distort token speed.
#[derive(Clone, Debug)]
pub(crate) struct ResponseStreamTiming {
    request_started: Instant,
    all_stream: StreamWindow,
    output_stream: StreamWindow,
    thinking_len: u64,
}

impl ResponseStreamTiming {
    pub(crate) fn new(request_started: Instant) -> Self {
        Self {
            request_started,
            all_stream: StreamWindow::default(),
            output_stream: StreamWindow::default(),
            thinking_len: 0,
        }
    }

    pub(crate) fn reset_attempt(&mut self, request_started: Instant) {
        *self = Self::new(request_started);
    }

    pub(crate) fn observe_text(&mut self, text: &str, now: Instant) {
        if text.is_empty() {
            return;
        }
        let len = estimate::text_length(text);
        self.all_stream.record_chunk(len, now);
        self.output_stream.record_chunk(len, now);
    }

    pub(crate) fn observe_stream_event(&mut self, event: &AssistantStreamEvent, now: Instant) {
        match event {
            AssistantStreamEvent::Start => {
                self.all_stream = StreamWindow::default();
                self.output_stream = StreamWindow::default();
                self.thinking_len = 0;
            }
            AssistantStreamEvent::ThinkingStart { .. } => {
                // Opening a reasoning item (such as OpenAI Responses `output_item.added`) emits
                // no tokens yet, and closes any preceding commentary output segment.
                self.output_stream.interrupt_phase();
            }
            AssistantStreamEvent::ThinkingDelta { delta, .. } => {
                self.output_stream.interrupt_phase();
                if delta.is_empty()
                    || delta == REDACTED_THINKING_PLACEHOLDER
                    || (self.thinking_len == 0 && delta.trim().is_empty())
                {
                    return;
                }
                let len = estimate::text_length(delta);
                self.thinking_len = self.thinking_len.saturating_add(len);
                self.all_stream.record_chunk(len, now);
            }
            AssistantStreamEvent::ThinkingEnd { .. } => {
                self.all_stream.mark_block_end();
                self.output_stream.interrupt_phase();
            }
            // Visible text already reaches `observe_text` via `on_text`; skip `TextDelta` here
            // to avoid double-counting streamed chunks.
            AssistantStreamEvent::TextStart { .. } | AssistantStreamEvent::TextDelta { .. } => {}
            AssistantStreamEvent::TextEnd { .. } | AssistantStreamEvent::ToolCallEnd { .. } => {
                self.all_stream.mark_block_end();
                self.output_stream.mark_block_end();
            }
            AssistantStreamEvent::ToolCallStart {
                name, arguments, ..
            } => {
                let len =
                    estimate::text_length(name).saturating_add(estimate::text_length(arguments));
                self.all_stream.record_chunk(len, now);
                self.output_stream.record_chunk(len, now);
            }
            AssistantStreamEvent::ToolCallDelta { delta, .. } => {
                let len = estimate::text_length(delta);
                self.all_stream.record_chunk(len, now);
                self.output_stream.record_chunk(len, now);
            }
            AssistantStreamEvent::ReasoningDeadline { .. }
            | AssistantStreamEvent::Done { .. }
            | AssistantStreamEvent::Error { .. } => {}
        }
    }

    pub(crate) fn apply_to_message(&self, message: &mut Message, steered: bool) {
        let Message::Assistant {
            replay: Some(replay),
            ..
        } = message
        else {
            return;
        };
        if matches!(
            replay.stop_reason,
            PiStopReason::Error
                | PiStopReason::Aborted
                | PiStopReason::Steered
                | PiStopReason::Pending
        ) {
            replay.first_token_ms = None;
            replay.writing_ms = None;
            replay.writing_tokens = None;
            return;
        }
        // A steered WebSocket response that drained a settled prefix still has `Stop` or
        // `ToolUse`, while `stream_timing` observed discarded draft tokens. Mark it explicitly
        // untimed (`Some(0)`) so readers do not fall back to `duration_ms`.
        if steered {
            replay.first_token_ms = None;
            replay.writing_ms = Some(0);
            replay.writing_tokens = Some(0);
            return;
        }
        replay.first_token_ms = self.all_stream.first_at.map(|first| {
            first
                .saturating_duration_since(self.request_started)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64
        });

        let has_redacted_thinking = replay.content.iter().any(|block| {
            matches!(block, PiAssistantContent::Thinking(thinking) if thinking.redacted == Some(true))
        });
        let reasoning_tokens = replay.usage.reasoning.unwrap_or(0);
        let estimated_thinking = estimate::estimate_tokens_for_length(self.thinking_len);
        let summarized_thinking_api = match replay.api.as_str() {
            "google-generative-ai" | "google-vertex" | "google-interactions" => true,
            "openai-responses" | "openai-codex-responses" | "azure-openai-responses" => {
                !responses_has_raw_reasoning_content(&replay.content)
            }
            _ => false,
        };
        let unstreamed_or_summarized_thinking = has_redacted_thinking
            || (reasoning_tokens > 0
                && (summarized_thinking_api
                    || estimated_thinking.saturating_mul(2) < reasoning_tokens));
        let (window, reported_tokens) = if unstreamed_or_summarized_thinking {
            (
                &self.output_stream,
                replay.usage.output.saturating_sub(reasoning_tokens),
            )
        } else {
            (&self.all_stream, replay.usage.output)
        };

        let has_any_usage = replay.usage.input > 0
            || replay.usage.output > 0
            || replay.usage.cache_read > 0
            || replay.usage.cache_write > 0;
        if !has_any_usage {
            return;
        }

        let (elapsed, initial_len, after_len) = window.totals();
        let raw_writing_ms = elapsed.as_millis().min(u128::from(u64::MAX)) as u64;
        let total_len = initial_len.saturating_add(after_len);
        if raw_writing_ms < MIN_TIMED_RESPONSE_MS
            || after_len == 0
            || total_len == 0
            || reported_tokens == 0
        {
            replay.writing_ms = Some(0);
            replay.writing_tokens = Some(0);
            return;
        }

        // No byte-level BPE tokenizer can emit more than ~4x `estimate_tokens_for_length` plus
        // constant message framing for purely streamed text. Exceeding that ceiling indicates
        // unreported hidden tokens (such as proxies stripping `reasoning_tokens` or Anthropic
        // `redacted_thinking` without a split), so bound to the streamed text estimate instead.
        let estimated_total = estimate::estimate_tokens_for_length(total_len);
        let effective_total =
            if reported_tokens > estimated_total.saturating_mul(4).saturating_add(16) {
                estimated_total
            } else {
                reported_tokens
            };
        let timed_tokens =
            (effective_total as f64 * (after_len as f64 / total_len as f64)).round() as u64;
        if timed_tokens < MIN_TIMED_TOKENS {
            replay.writing_ms = Some(0);
            replay.writing_tokens = Some(0);
        } else {
            replay.writing_ms = Some(raw_writing_ms);
            replay.writing_tokens = Some(timed_tokens);
        }
    }
}

/// Accumulates streamed thinking and text blocks by provider `content_index` so an aborted or
/// failed request can still persist what the model already showed to the user.
#[derive(Default)]
pub(crate) struct StreamedAssistantContent {
    blocks: BTreeMap<usize, PiAssistantContent>,
}

impl StreamedAssistantContent {
    pub(crate) fn clear(&mut self) {
        self.blocks.clear();
    }

    pub(crate) fn observe_stream_event(&mut self, event: &AssistantStreamEvent) {
        match event {
            AssistantStreamEvent::Start => self.blocks.clear(),
            AssistantStreamEvent::ThinkingStart { content_index } => {
                self.blocks.entry(*content_index).or_insert_with(|| {
                    PiAssistantContent::Thinking(PiThinkingContent {
                        thinking: String::new(),
                        thinking_signature: None,
                        redacted: None,
                    })
                });
            }
            AssistantStreamEvent::ThinkingDelta {
                content_index,
                delta,
            } => match self.blocks.entry(*content_index).or_insert_with(|| {
                PiAssistantContent::Thinking(PiThinkingContent {
                    thinking: String::new(),
                    thinking_signature: None,
                    redacted: None,
                })
            }) {
                PiAssistantContent::Thinking(block) => block.thinking.push_str(delta),
                slot => {
                    *slot = PiAssistantContent::Thinking(PiThinkingContent {
                        thinking: delta.clone(),
                        thinking_signature: None,
                        redacted: None,
                    });
                }
            },
            AssistantStreamEvent::ThinkingEnd {
                content_index,
                content,
            } => {
                let slot = self.blocks.entry(*content_index).or_insert_with(|| {
                    PiAssistantContent::Thinking(PiThinkingContent {
                        thinking: String::new(),
                        thinking_signature: None,
                        redacted: None,
                    })
                });
                if !content.trim().is_empty() {
                    match slot {
                        PiAssistantContent::Thinking(block) => block.thinking = content.clone(),
                        slot => {
                            *slot = PiAssistantContent::Thinking(PiThinkingContent {
                                thinking: content.clone(),
                                thinking_signature: None,
                                redacted: None,
                            });
                        }
                    }
                }
            }
            AssistantStreamEvent::TextStart { content_index } => {
                self.blocks.entry(*content_index).or_insert_with(|| {
                    PiAssistantContent::Text(PiTextContent {
                        text: String::new(),
                        text_signature: None,
                    })
                });
            }
            AssistantStreamEvent::TextDelta {
                content_index,
                delta,
            } => match self.blocks.entry(*content_index).or_insert_with(|| {
                PiAssistantContent::Text(PiTextContent {
                    text: String::new(),
                    text_signature: None,
                })
            }) {
                PiAssistantContent::Text(block) => block.text.push_str(delta),
                slot => {
                    *slot = PiAssistantContent::Text(PiTextContent {
                        text: delta.clone(),
                        text_signature: None,
                    });
                }
            },
            AssistantStreamEvent::TextEnd {
                content_index,
                content,
            } => {
                let slot = self.blocks.entry(*content_index).or_insert_with(|| {
                    PiAssistantContent::Text(PiTextContent {
                        text: String::new(),
                        text_signature: None,
                    })
                });
                if !content.trim().is_empty() {
                    match slot {
                        PiAssistantContent::Text(block) => block.text = content.clone(),
                        slot => {
                            *slot = PiAssistantContent::Text(PiTextContent {
                                text: content.clone(),
                                text_signature: None,
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn into_content(self, fallback_text: &str) -> Vec<PiAssistantContent> {
        let mut content: Vec<PiAssistantContent> = self
            .blocks
            .into_values()
            .filter(|block| match block {
                PiAssistantContent::Thinking(thinking) => !thinking.thinking.trim().is_empty(),
                PiAssistantContent::Text(text) => !text.text.is_empty(),
                PiAssistantContent::ToolCall(_) => true,
            })
            .collect();
        let has_text = content
            .iter()
            .any(|block| matches!(block, PiAssistantContent::Text(text) if !text.text.is_empty()));
        if !has_text && !fallback_text.is_empty() {
            content.push(PiAssistantContent::Text(PiTextContent {
                text: fallback_text.to_owned(),
                text_signature: None,
            }));
        }
        content
    }
}

/// Build the assistant transcript message and its tool-call projection from one
/// completed provider response. Shared by the interactive agent loop and the
/// Durable generation phase so replay records cannot drift between them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn assistant_message_from_completion(
    completion: &Completion,
    provider_id: &str,
    api: &str,
    model_id: &str,
    thinking_level: Option<String>,
    streamed_text: &str,
    timestamp: u64,
    duration_ms: Option<u64>,
) -> (Message, Vec<ToolCall>) {
    let replay = completion.to_pi_assistant_message(
        provider_id,
        api,
        model_id,
        thinking_level,
        streamed_text,
        timestamp,
        duration_ms,
    );
    let text = replay.text_projection();
    let tool_calls = replay.tool_call_projection();
    let mut message = Message::Assistant {
        text,
        tool_calls: tool_calls.clone(),
        usage: completion.usage.clone(),
        stop_reason: completion.stop_reason.clone(),
        response_id: completion.response_id.clone(),
        replay: Some(Box::new(replay)),
    };
    super::bridge_privacy::redact_message(&mut message);
    (message, tool_calls)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finish_cancelled<P, F>(
    messages: &mut Vec<Message>,
    text: String,
    content: Vec<PiAssistantContent>,
    thinking_level: Option<String>,
    turn: usize,
    assistant_started: bool,
    assistant_timestamp: Option<u64>,
    provider: &ProviderClient,
    tool_results: Vec<Value>,
    persist: &mut P,
    sink: &mut F,
) -> Result<()>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    let (provider_id, api, model_id) = provider.history_identity();
    let timestamp = assistant_timestamp.unwrap_or_else(unix_timestamp_ms);
    let completion = Completion {
        text: text.clone(),
        stop_reason: Some("aborted".to_owned()),
        error_message: Some("Request was aborted".to_owned()),
        content,
        ..Completion::default()
    };
    let replay = completion.to_pi_assistant_message(
        provider_id,
        api,
        model_id,
        thinking_level,
        &text,
        timestamp,
        None,
    );
    let projected_text = if text.is_empty() {
        replay.text_projection()
    } else {
        text
    };
    let mut message = Message::Assistant {
        text: projected_text,
        tool_calls: Vec::new(),
        usage: None,
        stop_reason: Some("aborted".to_owned()),
        response_id: None,
        replay: Some(Box::new(replay)),
    };
    super::bridge_privacy::redact_message(&mut message);
    if !assistant_started {
        sink(AgentEvent::MessageStart {
            message: pending_pi_assistant_event_value(provider_id, api, model_id, None, timestamp)?,
        })?;
    }
    let event_value = message.pi_event_value(timestamp)?;
    append_message(messages, message, persist)?;
    sink(AgentEvent::MessageEnd {
        message: event_value.clone(),
    })?;
    sink(AgentEvent::TurnEnd {
        turn,
        tool_calls: tool_results.len(),
        usage: None,
        stop_reason: Some("aborted".to_owned()),
        response_id: None,
        error_message: Some("Request was aborted".to_owned()),
        message: Some(event_value),
        tool_results,
    })?;
    sink(AgentEvent::AgentCancelled)
}

/// Record a plugin-owned turn as an ordinary assistant reply.
///
/// The text travels through the same transcript and event path as a provider
/// completion so history, sinks, and reconnect replay cannot distinguish it.
#[allow(clippy::too_many_arguments)]
pub(super) fn finish_plugin_reply<P, F>(
    messages: &mut Vec<Message>,
    reply: super::PluginReply,
    turn: usize,
    provider: &ProviderClient,
    request_options: &crate::runtime::ProviderRequestOptions,
    persist: &mut P,
    sink: &mut F,
) -> Result<super::RunPromptOutcome>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    log::debug!(
        "vanora: plugin {} supplied the reply for turn {turn}",
        reply.plugin
    );
    let text = reply.text;
    let (provider_id, api, model_id) = provider.history_identity();
    let timestamp = unix_timestamp_ms();
    let completion = Completion {
        text: text.clone(),
        stop_reason: Some("stop".to_owned()),
        content: vec![PiAssistantContent::Text(PiTextContent {
            text: text.clone(),
            text_signature: None,
        })],
        ..Completion::default()
    };
    let (message, tool_calls) = assistant_message_from_completion(
        &completion,
        provider_id,
        api,
        model_id,
        request_options.thinking_name().map(str::to_owned),
        &text,
        timestamp,
        None,
    );
    debug_assert!(
        tool_calls.is_empty(),
        "a plugin reply carries no tool calls"
    );
    let event_value = message.pi_event_value(unix_timestamp_ms())?;
    sink(AgentEvent::MessageStart {
        message: pending_pi_assistant_event_value(
            provider_id,
            api,
            model_id,
            provider.provider_thinking_level(request_options),
            timestamp,
        )?,
    })?;
    sink(AgentEvent::TextDelta { text: text.clone() })?;
    append_message(messages, message, persist)?;
    sink(AgentEvent::MessageEnd {
        message: event_value.clone(),
    })?;
    sink(AgentEvent::TurnEnd {
        turn,
        tool_calls: 0,
        usage: None,
        stop_reason: Some("stop".to_owned()),
        response_id: None,
        error_message: None,
        message: Some(event_value),
        tool_results: Vec::new(),
    })?;
    Ok(super::RunPromptOutcome::Completed(text))
}

pub(super) fn unix_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

pub(super) fn tool_result_message(
    call: &ToolCall,
    content: String,
    is_error: bool,
    duration_ms: Option<u64>,
) -> Message {
    tool_result_message_with_blocks(call, content, is_error, duration_ms, Vec::new())
}

/// Build a canonical error tool-result message for an interrupted tool call
/// when restoring a persisted subagent conversation checkpoint.
pub(crate) fn synthetic_interrupted_tool_result(call: &ToolCall, content: String) -> Message {
    tool_result_message(call, content, true, None)
}

fn tool_result_message_with_blocks(
    call: &ToolCall,
    content: String,
    is_error: bool,
    duration_ms: Option<u64>,
    content_blocks: Vec<PiInputContent>,
) -> Message {
    tool_result_message_with_blocks_and_details(
        call,
        content,
        is_error,
        duration_ms,
        content_blocks,
        None,
        None,
        None,
    )
}

pub(super) fn tool_result_message_with_details(
    call: &ToolCall,
    content: String,
    is_error: bool,
    duration_ms: Option<u64>,
    details: Value,
) -> Message {
    tool_result_message_with_blocks_and_details(
        call,
        content,
        is_error,
        duration_ms,
        Vec::new(),
        None,
        Some(details),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn tool_result_message_with_blocks_and_details(
    call: &ToolCall,
    content: String,
    is_error: bool,
    duration_ms: Option<u64>,
    content_blocks: Vec<PiInputContent>,
    ordered_content: Option<Vec<PiInputContent>>,
    details: Option<Value>,
    usage: Option<ProviderUsage>,
) -> Message {
    let replay_content = ordered_content.unwrap_or_else(|| {
        let mut replay_content = Vec::with_capacity(content_blocks.len() + 1);
        replay_content.push(PiInputContent::Text(PiTextContent {
            text: content.clone(),
            text_signature: None,
        }));
        replay_content.extend(content_blocks);
        replay_content
    });
    let replay = PiToolResultMessage {
        tool_call_id: call.id.clone(),
        tool_name: call.name.clone(),
        content: replay_content,
        details,
        usage: usage.as_ref().map(crate::runtime::model::PiUsage::from),
        nested_calls: None,
        is_error,
        timestamp: unix_timestamp_ms(),
        duration_ms,
    };
    Message::ToolResult {
        id: call.id.clone(),
        content,
        is_error,
        replay: Some(Box::new(replay)),
    }
}

pub(super) fn append_tool_result_message<P, F>(
    messages: &mut Vec<Message>,
    message: Message,
    persist: &mut P,
    sink: &mut F,
) -> Result<Value>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    let mut message = message;
    // The scheduler operates on the target, but a provider pairs the result
    // with the original call by name as well as ID, including on cancellation.
    if let Message::ToolResult {
        id,
        replay: Some(result),
        ..
    } = &mut message
        && let Some(Message::Assistant { tool_calls, .. }) = messages
            .iter()
            .rev()
            .find(|m| matches!(m, Message::Assistant { .. }))
        && tool_calls
            .iter()
            .any(|call| call.id == *id && call.name == "tool_call")
    {
        result.tool_name = "tool_call".to_owned();
    }
    let event_value = message.pi_event_value(unix_timestamp_ms())?;
    append_message(messages, message, persist)?;
    emit_message_start_end_value(event_value.clone(), sink)?;
    Ok(event_value)
}

pub(super) fn emit_message_start_end<F>(message: &Message, sink: &mut F) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    // Runtime instructions such as a goal continuation are model context, not
    // conversation. Pi keeps them out of the transcript event stream.
    if matches!(message, Message::Developer { .. }) {
        return Ok(());
    }
    emit_message_start_end_value(message.pi_event_value(unix_timestamp_ms())?, sink)
}

/// Record what people in a shared session wrote to each other. It asks nothing
/// of the agent.
pub(super) fn record_room_chatter<P, F>(
    inputs: &mut Vec<UserInput>,
    messages: &mut Vec<Message>,
    persist: &mut P,
    sink: &mut F,
) -> Result<()>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    for input in inputs.drain(..) {
        let message =
            input.into_message_with_class(Some(crate::protocol::RoomMessageClass::Chitchat));
        append_message(messages, message.clone(), persist)?;
        emit_message_start_end(&message, sink)?;
    }
    Ok(())
}

fn emit_message_start_end_value<F>(message: Value, sink: &mut F) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    sink(AgentEvent::MessageStart {
        message: message.clone(),
    })?;
    sink(AgentEvent::MessageEnd { message })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finish_cancelled_tool_batch<P, F>(
    messages: &mut Vec<Message>,
    calls: &[ToolCall],
    first_unfinished: usize,
    first_was_started: bool,
    first_duration_ms: Option<u64>,
    turn: usize,
    provider: &ProviderClient,
    tool_calls: usize,
    usage: Option<ProviderUsage>,
    stop_reason: Option<String>,
    response_id: Option<String>,
    error_message: Option<String>,
    assistant_message: Value,
    tool_results: &mut Vec<Value>,
    persist: &mut P,
    sink: &mut F,
) -> Result<()>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    let first_was_dispatched = first_was_started && first_duration_ms.is_some();
    for (index, call) in calls.iter().enumerate().skip(first_unfinished) {
        // Cancellation skips argument validation in Pi's prepareToolCall; keep
        // its outcome precedence while the start event still carries any known
        // arguments_error diagnostic.
        let content = if index == first_unfinished && first_was_dispatched {
            "tool execution interrupted by cancellation; side effects may have completed"
        } else {
            "Operation aborted"
        };

        if index != first_unfinished || !first_was_started {
            let (input, arguments_error) = crate::runtime::browser_use::recorded_call(call);
            sink(AgentEvent::ToolCallStart {
                id: call.id.clone(),
                name: call.name.clone(),
                input,
                arguments_error,
            })?;
        }
        let duration_ms = (index == first_unfinished)
            .then_some(first_duration_ms)
            .flatten();
        sink(AgentEvent::ToolCallEnd {
            id: call.id.clone(),
            name: call.name.clone(),
            content: content.to_owned(),
            is_error: true,
            details: None,
            duration_ms,
        })?;
        tool_results.push(append_tool_result_message(
            messages,
            tool_result_message(call, content.to_owned(), true, duration_ms),
            persist,
            sink,
        )?);
    }

    finish_cancelled_after_tool_turn(
        messages,
        turn,
        tool_calls,
        provider,
        usage,
        stop_reason,
        response_id,
        error_message,
        assistant_message,
        tool_results.clone(),
        persist,
        sink,
    )
}

/// Close the tool-call turn before recording the aborted follow-up request.
/// Pi emits the assistant-with-tool-calls `turn_end`, then starts the next
/// turn, where the already-aborted request produces an aborted assistant.
#[allow(clippy::too_many_arguments)]
pub(super) fn finish_cancelled_after_tool_turn<P, F>(
    messages: &mut Vec<Message>,
    turn: usize,
    tool_calls: usize,
    provider: &ProviderClient,
    usage: Option<ProviderUsage>,
    stop_reason: Option<String>,
    response_id: Option<String>,
    error_message: Option<String>,
    assistant_message: Value,
    tool_results: Vec<Value>,
    persist: &mut P,
    sink: &mut F,
) -> Result<()>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    sink(AgentEvent::TurnEnd {
        turn,
        tool_calls,
        usage,
        stop_reason,
        response_id,
        error_message,
        message: Some(assistant_message),
        tool_results,
    })?;
    let aborted_turn = turn.saturating_add(1);
    sink(AgentEvent::TurnStart { turn: aborted_turn })?;
    finish_cancelled(
        messages,
        String::new(),
        Vec::new(),
        None,
        aborted_turn,
        false,
        None,
        provider,
        Vec::new(),
        persist,
        sink,
    )
}

pub(super) fn append_message<P>(
    messages: &mut Vec<Message>,
    message: Message,
    persist: &mut P,
) -> Result<()>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
{
    persist(&message)?;
    messages.push(message);
    Ok(())
}

#[cfg(test)]
mod timing_tests {
    use super::*;
    use crate::runtime::model::{PiAssistantMessage, PiUsage, PiUsageCost};
    use rstest::rstest;

    fn assistant_message(
        api: &str,
        output: u64,
        reasoning: Option<u64>,
        stop_reason: PiStopReason,
        content: Vec<PiAssistantContent>,
    ) -> Message {
        Message::Assistant {
            text: String::new(),
            tool_calls: Vec::new(),
            stop_reason: None,
            usage: None,
            response_id: None,
            replay: Some(Box::new(PiAssistantMessage {
                content,
                api: api.to_owned(),
                provider: "test".to_owned(),
                model: "test-model".to_owned(),
                response_model: None,
                response_id: None,
                provider_thinking_level: None,
                thinking_level: None,
                usage: PiUsage {
                    input: 1_000,
                    output,
                    cache_read: 0,
                    cache_write: 0,
                    cache_read_unreported: false,
                    cache_write_unreported: false,
                    cache_write_1h: None,
                    reasoning,
                    total_tokens: 1_000 + output,
                    cost: PiUsageCost::default(),
                },
                stop_reason,
                error_message: None,
                diagnostics: Vec::new(),
                deferred: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp: 0,
                duration_ms: Some(30_000),
                first_token_ms: None,
                writing_ms: None,
                writing_tokens: None,
                responses_timing: Vec::new(),
                reasoning_deadline_ms: None,
            })),
        }
    }

    fn timing_fields(message: &Message) -> (Option<u64>, Option<u64>, Option<u64>) {
        let Message::Assistant {
            replay: Some(replay),
            ..
        } = message
        else {
            panic!("expected assistant message with replay");
        };
        (
            replay.first_token_ms,
            replay.writing_ms,
            replay.writing_tokens,
        )
    }

    fn speed_from(message: &Message) -> Option<f64> {
        let (_, writing_ms, writing_tokens) = timing_fields(message);
        let ms = writing_ms?;
        let tokens = writing_tokens?;
        (ms >= MIN_TIMED_RESPONSE_MS && tokens >= MIN_TIMED_TOKENS)
            .then(|| tokens as f64 / (ms as f64 / 1_000.0))
    }

    /// Streams `count` uniform ~1-token chunks (`"tok "` = 4 ASCII chars ≈ 1 token) evenly across
    /// `start_ms..=start_ms + span_ms`.
    fn stream_text_chunks(
        timing: &mut ResponseStreamTiming,
        base: Instant,
        start_ms: u64,
        span_ms: u64,
        count: usize,
    ) {
        let denom = count.saturating_sub(1).max(1) as u64;
        for idx in 0..count {
            let offset_ms = start_ms + span_ms * idx as u64 / denom;
            timing.observe_text("tok ", base + Duration::from_millis(offset_ms));
        }
    }

    /// Streams `count` uniform ~1-token thinking deltas evenly across `start_ms..=start_ms + span_ms`.
    fn stream_thinking_chunks(
        timing: &mut ResponseStreamTiming,
        base: Instant,
        start_ms: u64,
        span_ms: u64,
        count: usize,
    ) {
        let denom = count.saturating_sub(1).max(1) as u64;
        for idx in 0..count {
            let offset_ms = start_ms + span_ms * idx as u64 / denom;
            timing.observe_stream_event(
                &AssistantStreamEvent::ThinkingDelta {
                    content_index: 0,
                    delta: "rea ".to_owned(),
                },
                base + Duration::from_millis(offset_ms),
            );
        }
    }

    #[test]
    fn early_thinking_start_and_post_token_compaction_do_not_dilute_speed() {
        let base = Instant::now();
        let mut timing = ResponseStreamTiming::new(base);
        timing.observe_stream_event(
            &AssistantStreamEvent::Start,
            base + Duration::from_millis(50),
        );
        // OpenAI/Codex emits ThinkingStart immediately before prefill completes.
        timing.observe_stream_event(
            &AssistantStreamEvent::ThinkingStart { content_index: 0 },
            base + Duration::from_millis(200),
        );
        timing.observe_stream_event(
            &AssistantStreamEvent::TextStart { content_index: 1 },
            base + Duration::from_millis(14_900),
        );
        // 101 tokens stream evenly over 1,000 ms after a 15 s prefill wait, followed by a 12 s
        // inline compaction tail before `apply_to_message` runs.
        stream_text_chunks(&mut timing, base, 15_000, 1_000, 101);
        timing.observe_stream_event(
            &AssistantStreamEvent::TextEnd {
                content_index: 1,
                content: String::new(),
            },
            base + Duration::from_millis(16_010),
        );

        let mut msg = assistant_message(
            "openai-codex-responses",
            101,
            Some(0),
            PiStopReason::Stop,
            Vec::new(),
        );
        timing.apply_to_message(&mut msg, false);

        let (first_token_ms, writing_ms, writing_tokens) = timing_fields(&msg);
        assert_eq!(first_token_ms, Some(15_000));
        assert_eq!(writing_ms, Some(1_000));
        assert_eq!(writing_tokens, Some(100));
        let speed = speed_from(&msg).expect("timed speed");
        assert!((98.0..=102.0).contains(&speed), "{speed}");
    }

    #[rstest]
    #[case::codex_summarized_reasoning("openai-codex-responses", true)]
    #[case::google_thought_summary("google-generative-ai", true)]
    #[case::completions_silent_reasoning("openai-completions", false)]
    fn unstreamed_or_summarized_reasoning_does_not_spike_token_speed(
        #[case] api: &str,
        #[case] emit_summary: bool,
    ) {
        let base = Instant::now();
        let mut timing = ResponseStreamTiming::new(base);
        timing.observe_stream_event(
            &AssistantStreamEvent::Start,
            base + Duration::from_millis(20),
        );
        if emit_summary {
            // A short 40-token summary arrives near the end of 8 s of hidden reasoning.
            timing.observe_stream_event(
                &AssistantStreamEvent::ThinkingStart { content_index: 0 },
                base + Duration::from_millis(200),
            );
            stream_thinking_chunks(&mut timing, base, 7_900, 100, 40);
            timing.observe_stream_event(
                &AssistantStreamEvent::ThinkingEnd {
                    content_index: 0,
                    content: String::new(),
                },
                base + Duration::from_millis(8_000),
            );
        }
        // 61 non-reasoning tokens stream over 600 ms (true writing speed = 100 tok/s).
        stream_text_chunks(&mut timing, base, 8_050, 600, 61);

        let mut msg = assistant_message(api, 1_261, Some(1_200), PiStopReason::Stop, Vec::new());
        timing.apply_to_message(&mut msg, false);

        let speed = speed_from(&msg).expect("output stream is timed");
        assert!(
            (95.0..=105.0).contains(&speed),
            "api={api} emit_summary={emit_summary} speed={speed}"
        );
    }

    #[test]
    fn short_responses_reasoning_with_verbose_summary_still_times_output_stream() {
        let base = Instant::now();
        let mut timing = ResponseStreamTiming::new(base);
        timing.observe_stream_event(
            &AssistantStreamEvent::Start,
            base + Duration::from_millis(20),
        );
        timing.observe_stream_event(
            &AssistantStreamEvent::ThinkingStart { content_index: 0 },
            base + Duration::from_millis(100),
        );
        // Verbose 60-token summary arrives in 100 ms after 64 hidden reasoning tokens.
        stream_thinking_chunks(&mut timing, base, 1_100, 100, 60);
        timing.observe_stream_event(
            &AssistantStreamEvent::ThinkingEnd {
                content_index: 0,
                content: String::new(),
            },
            base + Duration::from_millis(1_200),
        );
        // 31 visible tokens stream over 300 ms (true speed = 100 tok/s).
        stream_text_chunks(&mut timing, base, 1_250, 300, 31);

        let mut msg = assistant_message(
            "openai-codex-responses",
            95,
            Some(64),
            PiStopReason::Stop,
            vec![PiAssistantContent::Thinking(PiThinkingContent {
                thinking: "verbose summary".to_owned(),
                thinking_signature: Some(
                    r#"{"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"verbose summary"}]}"#
                        .to_owned(),
                ),
                redacted: None,
            })],
        );
        timing.apply_to_message(&mut msg, false);

        let speed = speed_from(&msg).expect("output stream is timed");
        assert!((95.0..=105.0).contains(&speed), "{speed}");
    }

    #[test]
    fn dense_symbol_raw_reasoning_on_completions_stays_classified_as_raw() {
        let base = Instant::now();
        let mut timing = ResponseStreamTiming::new(base);
        timing.observe_stream_event(
            &AssistantStreamEvent::Start,
            base + Duration::from_millis(20),
        );
        // 500 estimated tokens of symbol-dense math/code raw `reasoning_content` over 8 s
        // corresponding to 800 BPE reasoning tokens, followed by a tiny 5-token answer.
        stream_thinking_chunks(&mut timing, base, 1_000, 8_000, 500);
        stream_text_chunks(&mut timing, base, 9_010, 40, 5);

        let mut msg = assistant_message(
            "openai-completions",
            805,
            Some(800),
            PiStopReason::Stop,
            Vec::new(),
        );
        timing.apply_to_message(&mut msg, false);

        let speed = speed_from(&msg).expect("dense raw reasoning is timed on full stream");
        assert!((95.0..=105.0).contains(&speed), "{speed}");
    }

    #[rstest]
    #[case::anthropic_raw_thinking("anthropic-messages", None)]
    #[case::completions_raw_reasoning("openai-completions", Some(800))]
    fn raw_streamed_reasoning_times_the_full_stream(
        #[case] api: &str,
        #[case] reasoning_tokens: Option<u64>,
    ) {
        let base = Instant::now();
        let mut timing = ResponseStreamTiming::new(base);
        timing.observe_stream_event(
            &AssistantStreamEvent::Start,
            base + Duration::from_millis(50),
        );
        // 800 raw thinking tokens over 8 s + 100 visible text tokens over 1 s = 900 tok / 9 s.
        stream_thinking_chunks(&mut timing, base, 1_000, 8_000, 800);
        stream_text_chunks(&mut timing, base, 9_010, 990, 100);

        let mut msg = assistant_message(api, 900, reasoning_tokens, PiStopReason::Stop, Vec::new());
        timing.apply_to_message(&mut msg, false);

        let speed = speed_from(&msg).expect("full raw stream is timed");
        assert!((95.0..=105.0).contains(&speed), "api={api} speed={speed}");
    }

    #[test]
    fn interleaved_preamble_reasoning_pause_and_tool_call_excludes_hidden_thinking_gap() {
        let base = Instant::now();
        let mut timing = ResponseStreamTiming::new(base);
        timing.observe_stream_event(
            &AssistantStreamEvent::Start,
            base + Duration::from_millis(20),
        );
        // Commentary preamble: 21 tokens over 200 ms.
        stream_text_chunks(&mut timing, base, 1_000, 200, 21);
        timing.observe_stream_event(
            &AssistantStreamEvent::TextEnd {
                content_index: 0,
                content: String::new(),
            },
            base + Duration::from_millis(1_200),
        );
        // 12 seconds of hidden reasoning (1,000 reasoning tokens).
        timing.observe_stream_event(
            &AssistantStreamEvent::ThinkingStart { content_index: 1 },
            base + Duration::from_millis(1_210),
        );
        timing.observe_stream_event(
            &AssistantStreamEvent::ThinkingEnd {
                content_index: 1,
                content: String::new(),
            },
            base + Duration::from_millis(13_200),
        );
        // Tool call: 41 tokens streamed over 400 ms.
        timing.observe_stream_event(
            &AssistantStreamEvent::ToolCallStart {
                content_index: 2,
                id: "call_1".to_owned(),
                name: "read".to_owned(),
                arguments: String::new(),
            },
            base + Duration::from_millis(13_200),
        );
        for idx in 1..=40 {
            timing.observe_stream_event(
                &AssistantStreamEvent::ToolCallDelta {
                    content_index: 2,
                    delta: "arg ".to_owned(),
                },
                base + Duration::from_millis(13_200 + idx * 10),
            );
        }

        let mut msg = assistant_message(
            "openai-codex-responses",
            1_062,
            Some(1_000),
            PiStopReason::ToolUse,
            Vec::new(),
        );
        timing.apply_to_message(&mut msg, false);

        let (_, writing_ms, _) = timing_fields(&msg);
        assert_eq!(writing_ms, Some(600));
        let speed = speed_from(&msg).expect("combined output segments are timed");
        assert!((92.0..=105.0).contains(&speed), "{speed}");
    }

    #[test]
    fn single_chunk_initial_burst_and_stripped_reasoning_do_not_spike_speed() {
        let base = Instant::now();

        // 1. Single-chunk 1,500-token tool call (e.g. Google functionCall) is marked untimed.
        let mut single_chunk = ResponseStreamTiming::new(base);
        single_chunk.observe_stream_event(&AssistantStreamEvent::Start, base);
        single_chunk.observe_stream_event(
            &AssistantStreamEvent::ToolCallStart {
                content_index: 0,
                id: "call_g".to_owned(),
                name: "write_file".to_owned(),
                arguments: String::new(),
            },
            base + Duration::from_millis(9_500),
        );
        single_chunk.observe_stream_event(
            &AssistantStreamEvent::ToolCallDelta {
                content_index: 0,
                delta: "a".repeat(5_250),
            },
            base + Duration::from_millis(9_500),
        );
        let mut single_msg = assistant_message(
            "google-generative-ai",
            1_500,
            Some(0),
            PiStopReason::ToolUse,
            Vec::new(),
        );
        single_chunk.apply_to_message(&mut single_msg, false);
        assert_eq!(timing_fields(&single_msg), (Some(9_500), Some(0), Some(0)));
        assert_eq!(speed_from(&single_msg), None);

        // 2. Proxy initial burst (400 tokens in one read at t=4s) + 30 streamed tokens over 300ms.
        let mut burst = ResponseStreamTiming::new(base);
        burst.observe_stream_event(&AssistantStreamEvent::Start, base);
        burst.observe_text(&"tok ".repeat(400), base + Duration::from_millis(4_000));
        stream_text_chunks(&mut burst, base, 4_010, 290, 30);
        let mut burst_msg = assistant_message(
            "openai-completions",
            430,
            Some(0),
            PiStopReason::Stop,
            Vec::new(),
        );
        burst.apply_to_message(&mut burst_msg, false);
        let burst_speed = speed_from(&burst_msg).expect("post-burst tokens are timed");
        assert!(
            (90.0..=110.0).contains(&burst_speed),
            "post-burst speed should reflect only the 30 streamed tokens: {burst_speed}"
        );

        // 3. Proxy stripping `reasoning_tokens` (`reasoning = 0` while billing 1,200 hidden tokens)
        //    is bounded by the byte-BPE ceiling to the streamed text estimate.
        let mut stripped = ResponseStreamTiming::new(base);
        stripped.observe_stream_event(&AssistantStreamEvent::Start, base);
        stream_text_chunks(&mut stripped, base, 8_000, 400, 41);
        let mut stripped_msg = assistant_message(
            "openai-completions",
            1_241,
            Some(0),
            PiStopReason::Stop,
            Vec::new(),
        );
        stripped.apply_to_message(&mut stripped_msg, false);
        let stripped_speed = speed_from(&stripped_msg).expect("bounded streamed estimate");
        assert!(
            (85.0..=125.0).contains(&stripped_speed),
            "unreported hidden reasoning must not inflate speed: {stripped_speed}"
        );
    }

    #[test]
    fn slow_single_block_stream_is_not_split_and_failed_turns_clear_timing() {
        let base = Instant::now();
        let mut slow = ResponseStreamTiming::new(base);
        slow.observe_stream_event(&AssistantStreamEvent::Start, base);
        // 30 tokens arriving at 1.5 tok/s (every 667 ms > INTER_BLOCK_PAUSE_SPLIT) inside one
        // continuous open text block must not be split into segments.
        for idx in 0..30_u64 {
            slow.observe_text("tok ", base + Duration::from_millis(1_000 + idx * 667));
        }
        let mut slow_msg = assistant_message(
            "openai-completions",
            30,
            Some(0),
            PiStopReason::Stop,
            Vec::new(),
        );
        slow.apply_to_message(&mut slow_msg, false);
        let slow_speed = speed_from(&slow_msg).expect("slow stream is timed");
        assert!((1.3..=1.7).contains(&slow_speed), "{slow_speed}");

        for stop_reason in [
            PiStopReason::Error,
            PiStopReason::Aborted,
            PiStopReason::Steered,
        ] {
            let mut failed =
                assistant_message("openai-completions", 30, Some(0), stop_reason, Vec::new());
            slow.apply_to_message(&mut failed, false);
            assert_eq!(timing_fields(&failed), (None, None, None));
        }

        // A steered WebSocket turn that drained a settled prefix (`Stop`) marks itself explicitly
        // untimed (`Some(0)`) so readers neither pair discarded draft deltas nor fall back to
        // `duration_ms`.
        let mut drained_steered = assistant_message(
            "openai-codex-responses",
            30,
            Some(0),
            PiStopReason::Stop,
            Vec::new(),
        );
        slow.apply_to_message(&mut drained_steered, true);
        assert_eq!(timing_fields(&drained_steered), (None, Some(0), Some(0)));
        assert_eq!(speed_from(&drained_steered), None);
    }
}
