//! Transcript records and event output for completed and cancelled turns.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde_json::Value;

use crate::runtime::{
    AgentEvent, ProviderUsage,
    model::{
        Completion, Message, PiAssistantContent, PiInputContent, PiTextContent,
        PiToolResultMessage, ToolCall, pending_pi_assistant_event_value,
    },
    provider::ProviderClient,
};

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
        replay: Some(replay),
    };
    super::bridge_privacy::redact_message(&mut message);
    (message, tool_calls)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finish_cancelled<P, F>(
    messages: &mut Vec<Message>,
    text: String,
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
        content: if text.is_empty() {
            Vec::new()
        } else {
            vec![PiAssistantContent::Text(PiTextContent {
                text: text.clone(),
                text_signature: None,
            })]
        },
        ..Completion::default()
    };
    let replay = completion.to_pi_assistant_message(
        provider_id,
        api,
        model_id,
        None,
        &text,
        timestamp,
        None,
    );
    let message = Message::Assistant {
        text,
        tool_calls: Vec::new(),
        usage: None,
        stop_reason: Some("aborted".to_owned()),
        response_id: None,
        replay: Some(replay),
    };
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

/// Close the already emitted start event without entering the abort lifecycle.
pub(super) fn finish_steered_call<P, F>(
    call: &ToolCall,
    messages: &mut Vec<Message>,
    persist: &mut P,
    sink: &mut F,
) -> Result<Value>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    let content = crate::runtime::tools::STEERED_BEFORE_DISPATCH.to_owned();
    sink(AgentEvent::ToolCallEnd {
        id: call.id.clone(),
        name: call.name.clone(),
        content: content.clone(),
        is_error: true,
        details: None,
        duration_ms: None,
    })?;
    append_tool_result_message(
        messages,
        synthetic_interrupted_tool_result(call, content),
        persist,
        sink,
    )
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
        replay: Some(replay),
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
