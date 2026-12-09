//! Context projection, live usage, and compaction orchestration for an agent turn.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, OnceLock, atomic::AtomicBool},
    time::{Duration, Instant},
};

use anyhow::Result;
use regex::Regex;
use serde_json::Value;

use crate::runtime::{
    AgentEvent, CancellationToken, GoalState, ProviderRequestOptions, ProviderResponse,
    ProviderUsage, TodoState,
    model::{Message, ToolSpec},
    plugins::{PluginActions, PluginManager},
    provider::ProviderClient,
};

use super::{GoalWorkClock, RetryPolicy, compaction};

/// Context-compaction thresholds resolved from session settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CompactionSettings {
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
}

pub(super) fn is_context_overflow_error(
    error_text: &str,
    response: Option<&ProviderResponse>,
) -> bool {
    let error_text = error_text.to_ascii_lowercase();
    // Non-overflow errors can mention tokens (for example Bedrock throttling),
    // so Pi checks these exclusions before any overflow pattern, including 413.
    if error_text.starts_with("throttling error:")
        || error_text.starts_with("service unavailable:")
        || error_text.contains("rate limit")
        || error_text.contains("too many requests")
    {
        return false;
    }
    if response.is_some_and(|response| response.status == 413) {
        return true;
    }
    const CONTEXT_OVERFLOW_PATTERNS: &[&str] = &[
        "prompt is too long",
        "prompt too long",
        "prompt exceeds max length",
        "request_too_large",
        "input is too long for requested model",
        "exceeds the context window",
        "exceeds the model's maximum context length",
        "exceeds the models maximum context length",
        "maximum context length is",
        "context window exceeded",
        "exceeds the maximum allowed input length of",
        "is longer than the model's context length",
        "greater than the context length",
        "context window exceeds limit",
        "exceeded model token limit",
        "too large for model with",
        "configured context size is",
        "model_context_window_exceeded",
        "prompt too long; exceeded max context length",
        "range of input length should be",
        "reduce the length of the messages",
        "exceeds the available context size",
        "context_length_exceeded",
        "context_window_exceeded",
        "too many tokens",
        "token limit exceeded",
    ];
    if CONTEXT_OVERFLOW_PATTERNS
        .iter()
        .any(|pattern| error_text.contains(pattern))
    {
        return true;
    }
    static EXTRA_PATTERNS: OnceLock<Regex> = OnceLock::new();
    let extra_patterns = EXTRA_PATTERNS.get_or_init(|| {
        Regex::new(concat!(
            r"^(?:[a-z0-9_ -]+ api error \(413\):|413(?:\s|:|$))",
            r"|^4(?:00|13)\s*(?:status code)?\s*\(no body\)",
            r"|exceeds the limit of \d+",
            r"|maximum prompt length is \d+",
            r"|input token count.*exceeds the maximum",
        ))
        .expect("valid overflow provider error pattern")
    });
    if extra_patterns.is_match(&error_text) {
        return true;
    }

    let Some(object_start) = error_text.find('{') else {
        return false;
    };
    serde_json::from_str::<Value>(&error_text[object_start..])
        .ok()
        .is_some_and(|details| contains_context_overflow_code(&details))
}

fn contains_context_overflow_code(value: &Value) -> bool {
    const CONTEXT_OVERFLOW_CODES: &[&str] = &[
        "context_length_exceeded",
        "context_window_exceeded",
        "input_too_long",
        "input_tokens_exceeded",
        "max_context_length_exceeded",
        "model_context_window_exceeded",
        "prompt_too_long",
        "prompt_tokens_exceeded",
        "request_too_large",
    ];
    match value {
        Value::Object(object) => object.iter().any(|(key, value)| {
            (matches!(key.as_str(), "code" | "type")
                && value.as_str().is_some_and(|code| {
                    CONTEXT_OVERFLOW_CODES
                        .iter()
                        .any(|candidate| candidate.eq_ignore_ascii_case(code))
                }))
                || contains_context_overflow_code(value)
        }),
        Value::Array(items) => items.iter().any(contains_context_overflow_code),
        _ => false,
    }
}

pub(super) fn is_recoverable_length(
    provider: &ProviderClient,
    request_options: &ProviderRequestOptions,
    stop_reason: Option<&str>,
    usage: Option<&ProviderUsage>,
) -> bool {
    if stop_reason != Some("length") {
        return false;
    }
    let Some(usage) = usage else {
        return false;
    };
    let model_limit = provider.max_output_tokens();
    let output_limit = request_options
        .max_tokens
        .map(u64::from)
        .map_or(model_limit, |requested| requested.min(model_limit));
    usage.output_tokens < output_limit
}

pub(super) fn reported_context_usage_exceeds_window(
    provider: &ProviderClient,
    usage: &ProviderUsage,
) -> bool {
    let context_window = provider.context_window();
    context_window > 0
        && usage
            .input_tokens
            .saturating_add(usage.cache_read_tokens)
            .saturating_add(usage.cache_write_tokens)
            > context_window
}

/// How often a response that is still streaming reports the context usage it adds to.
const CONTEXT_USAGE_REFRESH: Duration = Duration::from_secs(3);

/// The context usage a run reports while it works. Each turn starts from the tokens of the
/// request it sends, estimated the way the session estimates its own context usage, and the
/// response streams onto them: what it streamed is estimated as text, and reported again at most
/// every [`CONTEXT_USAGE_REFRESH`], so a long response does not leave the figure standing.
pub(super) struct LiveContextUsage {
    context_window: u64,
    request_tokens: u64,
    streamed_length: u64,
    reported_at: Instant,
}

impl LiveContextUsage {
    /// The usage of a request of `request_tokens` to a model with `context_window`, reported at
    /// `now`.
    pub(super) fn new(context_window: u64, request_tokens: u64, now: Instant) -> Self {
        Self {
            context_window,
            request_tokens,
            streamed_length: 0,
            reported_at: now,
        }
    }

    pub(super) fn event(&self) -> AgentEvent {
        AgentEvent::ContextUsage {
            tokens: self.request_tokens.saturating_add(
                crate::runtime::provider::estimate::estimate_tokens_for_length(
                    self.streamed_length,
                ),
            ),
            context_window: self.context_window,
        }
    }

    /// Count `length` more of the streaming response (see
    /// [`crate::runtime::provider::estimate::text_length`]), and return the usage to report when the last
    /// report is [`CONTEXT_USAGE_REFRESH`] old at `now`.
    pub(super) fn streamed(&mut self, length: u64, now: Instant) -> Option<AgentEvent> {
        self.streamed_length = self.streamed_length.saturating_add(length);
        if now.saturating_duration_since(self.reported_at) < CONTEXT_USAGE_REFRESH {
            return None;
        }
        self.reported_at = now;
        Some(self.event())
    }
}

#[cfg(test)]
mod live_context_usage_tests {
    use super::*;

    fn tokens(event: &AgentEvent) -> u64 {
        match event {
            AgentEvent::ContextUsage { tokens, .. } => *tokens,
            event => panic!("expected context usage, got {event:?}"),
        }
    }

    #[test]
    fn a_streaming_response_reports_what_it_added_every_few_seconds() {
        let start = Instant::now();
        let mut usage = LiveContextUsage::new(200_000, 1_000, start);
        assert!(matches!(
            usage.event(),
            AgentEvent::ContextUsage {
                tokens: 1_000,
                context_window: 200_000
            }
        ));

        // Within the interval the response is only counted.
        assert!(
            usage
                .streamed(700, start + Duration::from_secs(1))
                .is_none()
        );
        // Once the interval has passed, the report carries everything streamed so far:
        // 1,400 units of text estimate at 400 tokens.
        let report = usage
            .streamed(700, start + CONTEXT_USAGE_REFRESH)
            .expect("a report after the interval");
        assert_eq!(tokens(&report), 1_400);
        // The interval starts again from that report.
        assert!(
            usage
                .streamed(35, start + CONTEXT_USAGE_REFRESH + Duration::from_secs(2))
                .is_none()
        );
        let report = usage
            .streamed(0, start + CONTEXT_USAGE_REFRESH * 2)
            .expect("a report one interval later");
        assert_eq!(tokens(&report), 1_410);
    }
}

pub(super) enum OverflowRecoveryOutcome {
    Retry,
    Cancelled,
    NotCompacted,
}

/// Allow user goal commands while the provider builds a compaction summary.
pub(super) struct CompactionGoalEvents<'a, F: ?Sized> {
    sink: Mutex<&'a mut F>,
    entry_ids: Option<&'a Mutex<Vec<crate::runtime::EntryId>>>,
}

impl<'a, F: FnMut(AgentEvent) -> Result<()> + ?Sized> CompactionGoalEvents<'a, F> {
    pub(super) fn new(
        sink: &'a mut F,
        entry_ids: Option<&'a Mutex<Vec<crate::runtime::EntryId>>>,
    ) -> Self {
        Self {
            sink: Mutex::new(sink),
            entry_ids,
        }
    }

    fn emit(&self, event: AgentEvent) -> Result<()> {
        (self
            .sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))(event)
    }

    pub(super) fn compact_event(&self, event: compaction::CompactionLifecycleEvent) -> Result<()> {
        self.emit(compaction_lifecycle_event_to_agent_event(
            event,
            self.entry_ids,
        ))
    }

    pub(super) async fn wait(
        &self,
        work: futures_util::future::BoxFuture<'_, Result<compaction::CompactionOutcome>>,
        control: Option<&crate::runtime::SessionGoalControl>,
        goal: &mut GoalState,
        goal_id: Option<u64>,
        todos: &TodoState,
        persist_goal: &mut (dyn FnMut(&GoalState) -> Result<()> + Send),
    ) -> Result<compaction::CompactionOutcome> {
        let mut clock = GoalWorkClock::new(goal_id, Instant::now());
        let outcome = crate::runtime::SessionGoalControl::while_running(control, work, |ctrl| {
            clock.apply_commands(ctrl, goal, todos, persist_goal, &mut |event| {
                self.emit(event)
            })
        })
        .await??;
        if let compaction::CompactionOutcome::Compacted(details) = &outcome {
            clock.account(
                goal,
                Instant::now(),
                details.usage.as_ref().map_or(0, ProviderUsage::goal_tokens),
            );
        }
        Ok(outcome)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn compact_and_retry_overflow<P, R, F>(
    provider: &ProviderClient,
    messages: &mut Vec<Message>,
    system_prompt: &str,
    tool_specs: &[crate::runtime::model::ToolSpec],
    cancellation: &CancellationToken,
    request_options: &ProviderRequestOptions,
    auto_retry_enabled: bool,
    retry_policy: RetryPolicy,
    compaction_settings: CompactionSettings,
    compaction_active: &AtomicBool,
    retry_excluded_messages: &mut HashSet<usize>,
    before_compact: Option<compaction::BeforeCompactContext<'_>>,
    failed_message_indices: &[usize],
    goal: &mut GoalState,
    request_goal_id: Option<u64>,
    live_goals: Option<&crate::runtime::SessionGoalControl>,
    todos: &TodoState,
    persist_goal: &mut (dyn FnMut(&GoalState) -> Result<()> + Send),
    persist: &mut P,
    persist_retry_exclusion: &mut R,
    recovery_attempted: &mut bool,
    message_entry_ids: Option<&Mutex<Vec<crate::runtime::EntryId>>>,
    sink: &mut F,
) -> Result<OverflowRecoveryOutcome>
where
    P: FnMut(&Message) -> Result<()> + Send + ?Sized,
    R: FnMut(usize, &str) -> Result<()> + Send + ?Sized,
    F: FnMut(AgentEvent) -> Result<()> + Send + ?Sized,
{
    *recovery_attempted = true;
    for &message_index in failed_message_indices {
        persist_retry_exclusion(message_index, "overflow_recovery")?;
        retry_excluded_messages.insert(message_index);
    }
    sink(AgentEvent::Warning {
        message: "The provider response could not fit the context window; compacting the failed attempt out of context and retrying once.".to_owned(),
    })?;
    let events = CompactionGoalEvents::new(sink, message_entry_ids);
    let mut compaction_events = |event| events.compact_event(event);
    let work = compaction::compact_after_overflow(
        provider,
        messages,
        system_prompt,
        tool_specs,
        cancellation,
        request_options,
        auto_retry_enabled,
        retry_policy,
        compaction_settings,
        compaction_active,
        retry_excluded_messages,
        before_compact,
        persist,
        true,
        &mut compaction_events,
    );
    let outcome = events
        .wait(
            Box::pin(work),
            live_goals,
            goal,
            request_goal_id,
            todos,
            persist_goal,
        )
        .await?;
    match outcome {
        compaction::CompactionOutcome::Compacted(_) => {
            sink(AgentEvent::AgentStart)?;
            Ok(OverflowRecoveryOutcome::Retry)
        }
        compaction::CompactionOutcome::Cancelled => {
            sink(AgentEvent::AgentCancelled)?;
            Ok(OverflowRecoveryOutcome::Cancelled)
        }
        compaction::CompactionOutcome::Unchanged => {
            sink(AgentEvent::Warning {
                message: "Could not compact the conversation after the context overflow; the request was not retried.".to_owned(),
            })?;
            Ok(OverflowRecoveryOutcome::NotCompacted)
        }
    }
}

pub(super) fn compaction_lifecycle_event_to_agent_event(
    event: compaction::CompactionLifecycleEvent,
    message_entry_ids: Option<&Mutex<Vec<crate::runtime::EntryId>>>,
) -> AgentEvent {
    match event {
        compaction::CompactionLifecycleEvent::Start { reason } => {
            AgentEvent::CompactionStart { reason }
        }
        compaction::CompactionLifecycleEvent::End {
            reason,
            details,
            aborted,
            will_retry,
            error_message,
        } => {
            let result = details.map(|details| {
                let first_kept_entry_id = details.first_kept_message_index.and_then(|index| {
                    message_entry_ids.and_then(|entry_ids| {
                        entry_ids
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .get(index)
                            .copied()
                    })
                });
                crate::runtime::ManualCompactionResult {
                    summary: details.summary,
                    tokens_before: details.tokens_before,
                    estimated_tokens_after: details.estimated_tokens_after,
                    first_kept_entry_id: first_kept_entry_id.map(|id| id.to_string()),
                    retained_messages: details.retained_messages,
                    usage: details.usage,
                }
            });
            AgentEvent::CompactionEnd {
                reason,
                result,
                aborted,
                will_retry,
                error_message,
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn compact_manually(
    provider: &ProviderClient,
    messages: &mut Vec<Message>,
    tool_specs: &[ToolSpec],
    system_prompt: &str,
    cancellation: &CancellationToken,
    request_options: &ProviderRequestOptions,
    auto_retry_enabled: bool,
    retry_policy: RetryPolicy,
    compaction_settings: CompactionSettings,
    compaction_active: &AtomicBool,
    excluded_messages: &HashSet<usize>,
    custom_instructions: Option<&str>,
    plugins: Option<&PluginManager>,
    cwd: &std::path::Path,
    session_id: &str,
    plugin_actions: Option<Arc<PluginActions>>,
    message_entry_ids: &[crate::runtime::EntryId],
    persist: &mut impl FnMut(&Message) -> Result<()>,
) -> Result<crate::runtime::ManualCompactionResult> {
    let before_compact = Some(compaction::BeforeCompactContext {
        plugins,
        cwd,
        session_id,
        actions: plugin_actions,
    });
    let details = compaction::compact_manually(
        provider,
        messages,
        system_prompt,
        tool_specs,
        cancellation,
        request_options,
        auto_retry_enabled,
        retry_policy,
        compaction_settings,
        compaction_active,
        excluded_messages,
        custom_instructions,
        before_compact,
        persist,
    )
    .await?;
    Ok(crate::runtime::ManualCompactionResult {
        summary: details.summary,
        tokens_before: details.tokens_before,
        estimated_tokens_after: details.estimated_tokens_after,
        first_kept_entry_id: details
            .first_kept_message_index
            .and_then(|index| message_entry_ids.get(index).copied())
            .map(|id| id.to_string()),
        retained_messages: details.retained_messages,
        usage: details.usage,
    })
}

/// Messages the next provider request would send, after compaction and context edits.
pub(crate) fn context_projection(
    messages: &[Message],
    identity: (&str, &str, &str),
    excluded_messages: &HashSet<usize>,
) -> Vec<Message> {
    compaction::project_context(messages, identity, excluded_messages)
}

/// Index of the newest compaction checkpoint that applies to `identity`.
pub(crate) fn context_checkpoint_index(
    messages: &[Message],
    identity: (&str, &str, &str),
) -> Option<usize> {
    compaction::context_checkpoint_index(messages, identity)
}

/// Pi-shaped compaction entry payload for a checkpoint message, if any.
pub(crate) fn compaction_entry_data(
    message: &Message,
    message_entry_ids: &[crate::runtime::EntryId],
) -> Option<Value> {
    compaction::compaction_entry_data(message, message_entry_ids)
}

/// Reconstruct the checkpoint message encoded by a persisted compaction entry.
pub(crate) fn compaction_entry_message(data: &Value) -> Result<Message> {
    compaction::compaction_entry_message(data)
}

/// The messages a request for `identity` sends from `messages`: the newest compaction checkpoint
/// that applies in place of what it summarized, without the messages a retry excluded.
pub(crate) fn request_context_messages(
    messages: &[Message],
    identity: (&str, &str, &str),
    excluded_messages: &HashSet<usize>,
) -> Vec<Message> {
    compaction::ContextView::new(messages, identity, excluded_messages)
        .request_messages(messages)
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_result_resolves_first_kept_message_to_session_entry() {
        let entry_ids = Mutex::new(vec![
            crate::runtime::EntryId::new(),
            crate::runtime::EntryId::new(),
        ]);
        let expected_entry_id = entry_ids.lock().unwrap()[1].to_string();
        let event = compaction_lifecycle_event_to_agent_event(
            compaction::CompactionLifecycleEvent::End {
                reason: crate::runtime::CompactionReason::Threshold,
                details: Some(Box::new(compaction::CompactionDetails {
                    first_kept_message_index: Some(1),
                    summary: Some("summary".to_owned()),
                    tokens_before: 100,
                    estimated_tokens_after: 25,
                    retained_messages: 1,
                    usage: None,
                })),
                aborted: false,
                will_retry: false,
                error_message: None,
            },
            Some(&entry_ids),
        );

        let AgentEvent::CompactionEnd {
            result: Some(result),
            ..
        } = event
        else {
            panic!("expected a completed compaction event");
        };
        assert_eq!(
            result.first_kept_entry_id.as_deref(),
            Some(expected_entry_id.as_str())
        );
    }

    #[test]
    fn context_overflow_detection_matches_pi_provider_phrases() {
        for message in [
            "prompt exceeds max length",
            "prompt token count of 12345 exceeds the limit of 8000",
            "400 status code (no body)",
            "413 status code (no body)",
            "github-copilot API error (413): failed to parse request",
            "openai API error (413): request too large",
            "413: request too large",
            "The input token count (1196265) exceeds the maximum number of tokens allowed (1048575)",
            "This model's maximum prompt length is 131072 but the request contains 537812 tokens",
            "Input length 265330 exceeds the maximum allowed input length of 262144 tokens",
        ] {
            assert!(
                is_context_overflow_error(message, None),
                "expected overflow for {message:?}"
            );
        }

        assert!(!is_context_overflow_error(
            "input token count is 120000",
            None
        ));
        assert!(!is_context_overflow_error("bad request", None));
    }

    #[test]
    fn non_overflow_errors_win_before_the_413_shortcut() {
        let response = ProviderResponse {
            status: 413,
            status_text: None,
            headers: Default::default(),
        };
        assert!(!is_context_overflow_error(
            "Throttling error: Too many tokens, please wait",
            Some(&response)
        ));
        assert!(is_context_overflow_error(
            "request_too_large",
            Some(&response)
        ));
    }
}
