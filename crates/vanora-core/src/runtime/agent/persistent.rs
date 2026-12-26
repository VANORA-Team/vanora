//! Client-side timing for Codex. Hosted Responses supplies its own clock and cutoff.

use std::borrow::Cow;

use super::{assistant_message_from_completion, unix_timestamp_ms};
use crate::runtime::{
    ProviderRequestOptions, ThinkingLevel,
    model::{COMPACTION_CHECKPOINT_STOP_REASON, Completion, Message, PiAssistantMessage, ToolSpec},
    pi_iso_timestamp,
    provider::{MidConvoUpdate, ProviderClient, codex_tiers::TurnBudget},
};
use serde_json::json;

pub(crate) const CLOCK_TOOL: &str = "curr_time";

pub(crate) fn clock_spec() -> ToolSpec {
    ToolSpec {
        name: CLOCK_TOOL.to_owned(),
        description: "Read the current UTC time to check the remaining task budget.".to_owned(),
        input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
        constrained_sampling: None,
        execution_mode: None,
    }
}

pub(crate) fn read_clock() -> String {
    json!({"current_time":pi_iso_timestamp(unix_timestamp_ms())}).to_string()
}

pub(crate) fn codex_budget(
    provider: &ProviderClient,
    options: &ProviderRequestOptions,
) -> Option<TurnBudget> {
    if options.reasoning != Some(ThinkingLevel::Persistent)
        || provider.history_identity().1 != "openai-codex-responses"
    {
        return None;
    }
    crate::runtime::provider::codex_tiers::persistent_budget(provider.model_record()?)
}

fn continues_turn(
    provider: &ProviderClient,
    replay: &PiAssistantMessage,
    stop: Option<&str>,
) -> bool {
    (stop != Some("stop") || replay.raw_stop_reason.as_deref() == Some("incomplete.interrupted"))
        && replay.thinking_level.as_deref() == Some("persistent")
        && (
            replay.provider.as_str(),
            replay.api.as_str(),
            replay.model.as_str(),
        ) == provider.history_identity()
}

/// A local summary or retry omission can remove the response that started a
/// still-active budget. Restore only its cutoff, never the suppressed output.
pub(super) fn restore_hosted_deadline(
    provider: &ProviderClient,
    messages: &[Message],
    projected: &mut Cow<'_, [Message]>,
) {
    let (id, api, model) = provider.history_identity();
    if api != "openai-responses" || messages.len() <= projected.len() {
        return;
    }
    for message in messages.iter().rev() {
        let Message::Assistant {
            stop_reason,
            replay,
            ..
        } = message
        else {
            continue;
        };
        if stop_reason.as_deref() == Some(COMPACTION_CHECKPOINT_STOP_REASON) {
            continue;
        }
        // An opaque server checkpoint already carries its own budget.
        let Some(replay) = replay else { return };
        if !continues_turn(provider, replay, stop_reason.as_deref()) {
            return;
        }
        let Some((_, deadline)) = replay
            .responses_timing
            .iter()
            .rev()
            .find(|(_, item)| item["type"] == "reasoning_deadline")
        else {
            continue;
        };
        if projected.iter().rev().any(|message| {
            matches!(message,
            Message::Assistant { replay: Some(previous), .. }
                if previous.responses_timing.iter().any(|(_, item)| item == deadline))
        }) {
            return;
        }
        let cutoff = Completion {
            responses_timing: vec![(0, deadline.clone())],
            provider_thinking_level: replay.provider_thinking_level.clone(),
            ..Default::default()
        };
        let (message, _) = assistant_message_from_completion(
            &cutoff,
            id,
            api,
            model,
            replay.thinking_level.clone(),
            "",
            replay.timestamp,
            None,
        );
        // Keep the summary before the cutoff and the remaining tool exchanges
        // after it. An omitted failed attempt belongs at the tail instead.
        let position = if matches!(stop_reason.as_deref(), Some("error" | "steered")) {
            projected.len()
        } else {
            projected
                .iter()
                .position(|m| matches!(m, Message::Assistant { .. }))
                .unwrap_or(projected.len())
        };
        projected.to_mut().insert(position, message);
        return;
    }
}

/// Consult the full transcript, including records omitted by compaction. A steer or tool result still
/// belongs to the original turn, including when the session has been reopened.
pub(crate) fn prepare_codex_request(
    provider: &ProviderClient,
    messages: &[Message],
    now: u64,
    options: &mut ProviderRequestOptions,
) -> Option<u64> {
    let budget = codex_budget(provider, options)?;
    let duration = u64::from(budget.budget_seconds) * 1000;
    let mut start = now;
    for message in messages.iter().rev() {
        match message {
            Message::Assistant {
                replay: Some(replay),
                stop_reason,
                ..
            } => {
                if !continues_turn(provider, replay, stop_reason.as_deref()) {
                    break;
                }
                if let Some(deadline) = replay.reasoning_deadline_ms {
                    start = deadline.saturating_sub(duration);
                    break;
                }
            }
            Message::UserAt { timestamp, .. } | Message::UserWithImages { timestamp, .. }
                if *timestamp > 0 =>
            {
                start = *timestamp
            }
            _ => {}
        }
    }
    if let Some(refresh) = budget
        .refresh_interval_seconds
        .filter(|&seconds| seconds > 0 && seconds < budget.budget_seconds)
        && now.saturating_sub(start) >= u64::from(refresh) * 1000
    {
        start = now;
    }
    let deadline = start.checked_add(duration)?;
    options
        .mid_convo
        .get_or_insert_default()
        .push(MidConvoUpdate {
            text: time_reminder(now, deadline)?,
            ..Default::default()
        });
    Some(deadline)
}

pub(crate) fn time_reminder(now: u64, deadline: u64) -> Option<String> {
    Some(format!(
        "Current UTC time: {}. Task deadline: {}. Check curr_time after extended work.",
        pi_iso_timestamp(now)?,
        pi_iso_timestamp(deadline)?
    ))
}
