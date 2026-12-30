//! Applying agent events and assistant stream events to the app.

use super::*;

#[derive(Default)]
pub(crate) struct StreamingTextContent {
    content_index: Option<usize>,
    start_offset: usize,
    initial_spacer: bool,
    body_start: Option<usize>,
    streamed: String,
    display: AssistantText,
}

/// A streamed text block that was closed early when another content block began.
#[derive(Clone, Debug)]
pub(crate) struct ClosedStreamingText {
    pub(crate) streamed: String,
    pub(crate) start_offset: usize,
    pub(crate) body_start: Option<usize>,
    pub(crate) end_offset: usize,
}

#[derive(Default)]
pub(crate) struct StreamingThinkingContent {
    runs: Vec<StreamingThinkingRun>,
    open: bool,
    streamed: String,
}

struct StreamingThinkingRun {
    range: std::ops::Range<usize>,
    /// Where this run ends in the provider block's accumulated visible text.
    streamed_end: usize,
}

impl StreamingThinkingContent {
    /// A final summary can correct text on either side of a tool. Map the run boundaries to
    /// the corrected text, using paragraph breaks or the shared prefix and suffix.
    fn final_run_ends(&self, content: &str) -> Vec<usize> {
        if self.runs.len() == 1 {
            return vec![content.len()];
        }
        let streamed = self.streamed.trim_end();
        if let Some(ends) = self.paragraph_run_ends(streamed, content) {
            return ends;
        }
        let prefix = streamed
            .chars()
            .zip(content.chars())
            .take_while(|(a, b)| a == b)
            .map(|(ch, _)| ch.len_utf8())
            .sum::<usize>();
        let suffix = streamed[prefix..]
            .chars()
            .rev()
            .zip(content[prefix..].chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(ch, _)| ch.len_utf8())
            .sum::<usize>();
        let old_end = streamed.len() - suffix;
        let new_end = content.len() - suffix;
        self.runs
            .iter()
            .enumerate()
            .map(|(index, run)| {
                let end = run.streamed_end.min(streamed.len());
                if index + 1 == self.runs.len() {
                    content.len()
                } else if end <= prefix {
                    end
                } else if end >= old_end {
                    new_end + (end - old_end)
                } else {
                    // Inside a replacement, keep the old cut as far as the new text allows.
                    content.floor_char_boundary(end.min(new_end))
                }
            })
            .collect()
    }

    /// If both summaries have the same paragraphs and each run ends at a break, a correction
    /// can change the length of both paragraphs without cutting one in two at the tool card.
    fn paragraph_run_ends(&self, streamed: &str, content: &str) -> Option<Vec<usize>> {
        const BREAK: &str = "\n\n";
        let breaks = |text: &str| {
            text.match_indices(BREAK)
                .map(|(offset, _)| offset)
                .collect::<Vec<_>>()
        };
        let old_breaks = breaks(streamed);
        let new_breaks = breaks(content);
        if old_breaks.len() != new_breaks.len() {
            return None;
        }
        let mut ends = Vec::with_capacity(self.runs.len());
        for run in &self.runs[..self.runs.len() - 1] {
            let index = old_breaks
                .partition_point(|offset| *offset <= run.streamed_end)
                .checked_sub(1)?;
            let within_break = run.streamed_end - old_breaks[index];
            if within_break > BREAK.len() {
                return None;
            }
            ends.push(new_breaks[index] + within_break);
        }
        ends.push(content.len());
        Some(ends)
    }
}

/// The delay before the next automatic retry attempt, as the status row counts it down.
#[derive(Clone, Copy)]
pub(crate) struct RetryStatus {
    pub(crate) attempt: u32,
    pub(crate) max_attempts: u32,
    pub(crate) deadline: Instant,
    pub(crate) remaining_secs: u64,
}

/// A response that streams for less than this is too short to time: its speed would be noise.
const MIN_TIMED_STREAM: Duration =
    Duration::from_millis(vanora_core::runtime::MIN_TIMED_RESPONSE_MS);

/// A response that writes fewer tokens than this after its initial arrival burst is too short
/// to separate generation speed from packet jitter.
const MIN_TIMED_TOKENS: u64 = vanora_core::runtime::MIN_TIMED_TOKENS;

/// How fast the model writes and responds: time to first token from the start of a request to its
/// first streamed token, and output tokens per second from that first token to the end of the
/// stream. The wait before the first token is reported separately as TTFT rather than diluting the
/// writing speed, and tool calls run after the stream ends so neither counts toward writing time.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct TokenSpeed {
    /// When the current model request started waiting for its first token.
    request_started_at: Option<Instant>,
    /// Whether the response stream has already opened, so mid-stream context updates cannot reset
    /// `request_started_at`.
    stream_started: bool,
    /// When the response streaming now sent its first token.
    first_token_at: Option<Instant>,
    /// Time to first token measured for the response currently streaming, committed when it ends.
    pending_first_token_ms: Option<u64>,
    /// Saved `last` value before an in-process `AssistantStreamEvent::Done` tentatively updated
    /// it, restored if the subsequent `MessageEnd` reports an untimed authoritative window.
    pre_done_last: Option<Option<f64>>,
    /// The last completed response's time to first token, in milliseconds.
    pub(crate) last_first_token_ms: Option<u64>,
    /// The last timed response's speed.
    pub(crate) last: Option<f64>,
}

impl TokenSpeed {
    /// A new model turn starts waiting for the provider's first token.
    pub(crate) fn begin_request(&mut self, now: Instant) {
        self.request_started_at = Some(now);
        self.stream_started = false;
        self.first_token_at = None;
        self.pending_first_token_ms = None;
        self.pre_done_last = None;
    }

    /// Refines the request start timestamp right as the runtime dispatches the provider request,
    /// after any pre-turn hooks complete and before the response stream opens.
    pub(crate) fn mark_request_dispatched(&mut self, now: Instant) {
        if self.request_started_at.is_some()
            && !self.stream_started
            && self.first_token_at.is_none()
        {
            self.request_started_at = Some(now);
        }
    }

    /// A new response stream begins; its writing clock starts with its first token without
    /// discarding the earlier request-start timestamp used to measure TTFT.
    pub(crate) fn start(&mut self) {
        self.stream_started = true;
        self.first_token_at = None;
        self.pending_first_token_ms = None;
        self.pre_done_last = None;
    }

    /// The stream sent content at `now`; the first time, the writing clock starts and live TTFT is
    /// recorded while the response streams.
    pub(crate) fn first_token(&mut self, now: Instant) {
        if self.first_token_at.is_none() {
            self.first_token_at = Some(now);
            if let Some(started) = self.request_started_at.take() {
                let ms = now
                    .saturating_duration_since(started)
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64;
                self.pending_first_token_ms = Some(ms);
            }
        }
    }

    /// Commits the Core's authoritative `firstTokenMs` (or the live measurement when absent) when
    /// a response completes normally.
    pub(crate) fn commit_first_token_ms(&mut self, reported_ms: Option<u64>) {
        self.request_started_at = None;
        let pending = self.pending_first_token_ms.take();
        if let Some(ms) = reported_ms.or(pending) {
            self.last_first_token_ms = Some(ms);
        }
    }

    /// Discards any in-flight measurement for a failed, retried, or cancelled response while
    /// preserving the last completed response's TTFT and writing speed.
    pub(crate) fn abort(&mut self) {
        self.request_started_at = None;
        self.stream_started = false;
        self.first_token_at = None;
        self.pending_first_token_ms = None;
        self.pre_done_last = None;
    }

    /// The stream ended at `now` with `output_tokens` written: the response is timed when it
    /// streamed long enough and wrote enough tokens to time.
    pub(crate) fn finish(&mut self, output_tokens: u64, now: Instant) {
        self.request_started_at = None;
        self.stream_started = false;
        if let Some(ms) = self.pending_first_token_ms.take() {
            self.last_first_token_ms = Some(ms);
        }
        let Some(first) = self.first_token_at.take() else {
            return;
        };
        let elapsed = now.saturating_duration_since(first);
        if output_tokens < MIN_TIMED_TOKENS || elapsed < MIN_TIMED_STREAM {
            return;
        }
        self.last = Some(output_tokens as f64 / elapsed.as_secs_f64());
    }

    /// Tentatively times an in-process `AssistantStreamEvent::Done`, remembering the prior speed
    /// so a following `MessageEnd` with an authoritative untimed window can restore it.
    pub(crate) fn finish_stream_done(&mut self, output_tokens: u64, now: Instant) {
        let prior = self.last;
        self.finish(output_tokens, now);
        self.pre_done_last = Some(prior);
    }

    /// Commits a completed response's TTFT and speed from the Core's authoritative timing when
    /// present, falling back to the local stream clock only for callers that report no writing
    /// window.
    pub(crate) fn commit_response(
        &mut self,
        reported_first_token_ms: Option<u64>,
        reported_writing: Option<(u64, u64)>,
        fallback_output_tokens: Option<u64>,
        has_usage: bool,
        now: Instant,
    ) {
        self.stream_started = false;
        let prior_last = self.pre_done_last.take();
        if reported_first_token_ms.is_some() || has_usage {
            self.commit_first_token_ms(reported_first_token_ms);
        } else {
            self.request_started_at = None;
            self.pending_first_token_ms = None;
        }
        if let Some((writing_tokens, writing_ms)) = reported_writing {
            self.first_token_at = None;
            if writing_tokens >= MIN_TIMED_TOKENS
                && Duration::from_millis(writing_ms) >= MIN_TIMED_STREAM
            {
                self.last = Some(writing_tokens as f64 / (writing_ms as f64 / 1_000.0));
            } else if let Some(prior) = prior_last {
                self.last = prior;
            }
            return;
        }
        if let Some(output_tokens) = fallback_output_tokens {
            self.finish(output_tokens, now);
        } else {
            self.first_token_at = None;
        }
    }

    /// The TTFT the status band should show: the live response's TTFT as soon as its first token
    /// arrives, otherwise the last completed response's TTFT.
    pub(crate) fn displayed_first_token_ms(&self) -> Option<u64> {
        self.pending_first_token_ms.or(self.last_first_token_ms)
    }

    /// Takes the last speed and TTFT the session saved with its responses, so a resumed session
    /// shows them before its next message. A session with nothing saved leaves the live
    /// measurements alone.
    pub(crate) fn adopt(&mut self, saved: &vanora_core::runtime::SessionTokenSpeed) {
        if let Some(first_token_ms) = saved.last_first_token_ms {
            self.last_first_token_ms = Some(first_token_ms);
        }
        if saved.responses == 0 {
            return;
        }
        self.last = saved.last.or(self.last);
    }
}

/// Time to first token the way the band prints it: `340ms` under a second, `1.2s` under a minute,
/// then `1m 05s`.
pub(crate) fn format_ttft(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let tenths = (ms + 50) / 100;
    if tenths < 600 {
        return format!("{}.{}s", tenths / 10, tenths % 10);
    }
    crate::widgets::status_line::format_elapsed((ms + 500) / 1_000)
}

/// A token speed the way the band prints it: `42 tok/s`, with a decimal below ten.
pub(crate) fn format_token_speed(speed: f64) -> String {
    if speed < 10.0 {
        format!("{speed:.1} tok/s")
    } else {
        format!("{speed:.0} tok/s")
    }
}

/// A cache hit rate the way the band and `/session` print it: `76.4%`. The tenth is cut rather
/// than rounded, so a rate just short of a full hit never reads as `100.0%`; the tiny offset keeps
/// a rate such as 57.3, which a float holds as 57.2999…, from losing its last tenth.
pub(crate) fn format_cache_rate(rate: f64) -> String {
    let tenths = (rate.clamp(0.0, 100.0) * 10.0 + 1e-6).floor() / 10.0;
    format!("{tenths:.1}%")
}

fn retry_status_text(attempt: u32, max_attempts: u32, remaining_secs: u64) -> String {
    format!("Retrying ({attempt}/{max_attempts}) in {remaining_secs}s… · Esc cancel")
}

/// Reasoning or thinking blocks a provider reported as withheld from one reply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DroppedReasoning {
    pub(crate) diagnostic: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) singular: &'static str,
    pub(crate) plural: &'static str,
    pub(crate) count: usize,
    pub(crate) reasons: Vec<String>,
}

pub(crate) fn dropped_reasoning_from_message(message: &Value) -> Option<DroppedReasoning> {
    let diagnostics = message.get("diagnostics")?.as_array()?;
    for diagnostic in diagnostics {
        let (diagnostic_type, provider, dropped_type, singular, plural) =
            match diagnostic.get("type").and_then(Value::as_str) {
                Some("anthropic_input_transformations") => (
                    "anthropic_input_transformations",
                    "Anthropic",
                    "thinking_dropped",
                    "thinking block",
                    "thinking blocks",
                ),
                Some("openai_input_transformations") => (
                    "openai_input_transformations",
                    "OpenAI",
                    "reasoning",
                    "reasoning item",
                    "reasoning items",
                ),
                _ => continue,
            };
        let transformations = diagnostic
            .get("details")
            .and_then(|details| details.get("transformations"))
            .and_then(Value::as_array)?;
        let mut count = 0;
        let mut reasons = Vec::new();
        for transformation in transformations {
            if transformation.get("type").and_then(Value::as_str) != Some(dropped_type) {
                continue;
            }
            count += 1;
            if let Some(reason) = transformation.get("reason").and_then(Value::as_str)
                && !reasons.iter().any(|existing| existing == reason)
            {
                reasons.push(reason.to_owned());
            }
        }
        if count == 0 {
            continue;
        }
        return Some(DroppedReasoning {
            diagnostic: diagnostic_type,
            provider,
            singular,
            plural,
            count,
            reasons,
        });
    }
    None
}

pub(crate) fn dropped_reasoning_notice(dropped: &DroppedReasoning) -> String {
    let noun = if dropped.count == 1 {
        dropped.singular
    } else {
        dropped.plural
    };
    let reasons = if dropped.reasons.is_empty() {
        String::new()
    } else {
        format!(": {}", dropped.reasons.join(", "))
    };
    format!(
        "{} dropped {} {}{} (details in session)",
        dropped.provider, dropped.count, noun, reasons
    )
}

impl App {
    pub(crate) fn completed_status() -> String {
        "Completed · enter another prompt".to_owned()
    }

    pub(crate) fn start_retry_status(&mut self, attempt: u32, max_attempts: u32, delay_ms: u64) {
        let remaining_secs = delay_ms.div_ceil(1000);
        self.retry_status = Some(RetryStatus {
            attempt,
            max_attempts,
            deadline: Instant::now() + Duration::from_millis(delay_ms),
            remaining_secs,
        });
        self.status = retry_status_text(attempt, max_attempts, remaining_secs);
    }

    /// Refreshes the retry countdown once the remaining whole seconds change.
    ///
    /// Returns whether the status row changed, so the event loop can paint it. A
    /// countdown that reached zero is dropped here; the next agent event owns the
    /// status row from then on.
    pub(crate) fn refresh_retry_status(&mut self, now: Instant) -> bool {
        let Some(retry) = self.retry_status else {
            return false;
        };
        let remaining = retry.deadline.saturating_duration_since(now);
        let remaining_secs = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
        if remaining_secs == 0 {
            self.retry_status = None;
            self.status = format!("Retrying ({}/{})…", retry.attempt, retry.max_attempts);
            return true;
        }
        if remaining_secs == retry.remaining_secs {
            return false;
        }
        self.retry_status = Some(RetryStatus {
            remaining_secs,
            ..retry
        });
        self.status = retry_status_text(retry.attempt, retry.max_attempts, remaining_secs);
        true
    }

    pub(crate) fn clear_retry_status(&mut self) {
        self.retry_status = None;
    }

    /// Shows Pi's withheld-reasoning notice when this reply lost more than the previous one.
    fn update_dropped_reasoning(&mut self, message: &Value) {
        let dropped = dropped_reasoning_from_message(message);
        let is_new_loss = dropped.as_ref().is_some_and(|dropped| {
            self.last_dropped_reasoning.as_ref().is_none_or(|previous| {
                previous.diagnostic != dropped.diagnostic || dropped.count > previous.count
            })
        });
        if is_new_loss
            && self.notice_reasoning_drops
            && let Some(dropped) = dropped.as_ref()
        {
            self.finish_assistant_markdown();
            self.transcript.push_str("\n");
            self.transcript
                .push_theme_style("warning", None, &dropped_reasoning_notice(dropped));
            self.transcript.push_str("\n");
            self.follow_stream_output();
        }
        self.last_dropped_reasoning = dropped;
    }

    pub(crate) fn maybe_emit_compaction_cost_notice(
        &mut self,
        tokens_before: u64,
        estimated_tokens_after: u64,
        usage: Option<&vanora_core::runtime::ProviderUsage>,
    ) {
        self.last_turn_cache_read_tokens = None;
        if !self.notice_compaction_costs {
            return;
        }
        let Some(usage) = usage else {
            return;
        };
        let total_tokens = if usage.total_tokens > 0 {
            usage.total_tokens
        } else {
            usage
                .input_tokens
                .saturating_add(usage.output_tokens)
                .saturating_add(usage.cache_read_tokens)
                .saturating_add(usage.cache_write_tokens)
        };
        let cost_suffix = usage
            .cost
            .as_ref()
            .filter(|cost| cost.total > 0.0)
            .map(|cost| format!(" · ${:.4}", cost.total))
            .unwrap_or_default();
        let notice = format!(
            "Compaction cost: {} tokens ({} → {} context){}",
            format_token_count(total_tokens),
            format_token_count(tokens_before),
            format_token_count(estimated_tokens_after),
            cost_suffix
        );
        self.finish_streaming_thinking();
        self.finish_assistant_markdown();
        self.transcript.push_str("\n");
        self.transcript.push_theme_style("warning", None, &notice);
        self.transcript.push_str("\n");
        self.follow_stream_output();
    }

    /// Reports what an automatic compaction left behind. A checkpoint renders as the same card a
    /// resumed session shows for it; one that produced no summary still names the tokens it
    /// replaced. Failures keep the transcript's `[warning]` shape, and an aborted compaction is
    /// left out because the interruption that stopped the turn is reported on its own.
    fn append_automatic_compaction_result(
        &mut self,
        result: Option<&vanora_core::runtime::ManualCompactionResult>,
        error_message: Option<&str>,
    ) {
        self.finish_streaming_thinking();
        self.finish_assistant_markdown();
        match (error_message, result) {
            (Some(error), _) => {
                self.transcript
                    .push_str(&format!("\n[warning] {}\n", sanitize_terminal_text(error)));
            }
            (None, Some(result)) => append_summary_card(
                &mut self.transcript,
                SummaryCardKind::Compaction,
                EntryId::new(),
                result.tokens_before,
                result.summary.as_deref().unwrap_or_default(),
            ),
            // A compaction that changed nothing has no checkpoint to show.
            (None, None) => return,
        }
        self.follow_stream_output();
    }

    /// Leaves the working state of a run that ended without `agent_end`, as a
    /// cancelled run does.
    pub(crate) fn end_unfinished_run(&mut self) {
        self.working_since = None;
        self.turn_open = false;
        self.painted_submitted_prompt = false;
        self.painted_submitted_prompt_text = None;
        self.user_message_open = false;
        self.clear_retry_status();
        self.finish_thinking_response();
        self.finish_assistant_markdown();
        self.closed_streaming_text.clear();
        self.transcript.clear_streaming_tool_calls();
        self.token_speed.abort();
    }

    pub(crate) fn handle_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::AgentStart => {
                self.reasoning_deadline_ms = None;
                self.working_since = Some(Instant::now());
                self.tip_seed = self.tip_seed.wrapping_add(1);
                self.clear_retry_status();
                self.retry_stream_start_offset = None;
                // A run starts outside any compaction; a checkpoint of the previous run that
                // never reported its end must not keep the working row on it.
                self.automatic_compaction_active = false;
                self.notification_assistant_text = None;
                self.notification_stop_reason = None;
                self.notification_error = None;
                self.finish_thinking_response();
                self.finish_assistant_markdown();
                self.closed_streaming_text.clear();
                self.transcript.clear_streaming_tool_calls();
                self.assistant_needs_spacer = true;
                self.state = if self.remote_turn_uncertain {
                    RunState::Uncertain
                } else {
                    RunState::Running
                };
                self.status = if self.remote_turn_uncertain {
                    "Turn state uncertain · Ctrl+C to abort/recover".to_owned()
                } else {
                    "Starting agent…".to_owned()
                };
            }
            AgentEvent::MessageStart { message } => {
                match message.get("role").and_then(Value::as_str) {
                    Some("assistant") => {
                        if let Some(deadline) = message["reasoningDeadlineMs"].as_u64() {
                            self.reasoning_deadline_ms = Some(deadline);
                        }
                        // The Core's event stream has no stream start or end of its
                        // own; the assistant message's start and end bound it.
                        self.token_speed.start();
                        self.transcript.interrupted_notice_shown = false;
                        self.painted_submitted_prompt = false;
                        self.user_message_open = false;
                        self.finish_thinking_response();
                        self.closed_streaming_text.clear();
                        self.retry_stream_start_offset = Some(self.transcript.text.len());
                        self.assistant_needs_spacer = true;
                    }
                    // The reader's message (a prompt, a steer or a follow-up) enters at the start
                    // of the turn that reads it, so the count starts again with that turn. A goal's
                    // continuation is a developer message and leaves the count running.
                    Some("user") => {
                        self.transcript.interrupted_notice_shown = false;
                        self.turns_since_message = usize::from(self.turn_open);
                        self.user_message_open = true;
                    }
                    _ => {}
                }
            }
            AgentEvent::MessageEnd { message } => {
                let user_started = std::mem::take(&mut self.user_message_open);
                if message["role"] == "custom"
                    && message["customType"] == vanora_core::runtime::RUNTIME_NOTIFICATION_TYPE
                    && message["display"] == true
                    && let Some(text) = message["content"].as_str()
                    && !crate::is_internal_runtime_notification(text)
                {
                    self.finish_streaming_thinking();
                    if crate::append_runtime_notification(&mut self.transcript, text) {
                        self.follow_stream_output();
                    }
                }
                match message.get("role").and_then(Value::as_str) {
                    Some("user") => self.handle_user_message_end(&message, user_started),
                    Some("assistant") => {
                        self.finish_thinking_response();
                        if let Some(deadline) = message["reasoningDeadlineMs"].as_u64() {
                            self.reasoning_deadline_ms = Some(deadline);
                        }
                        // A finished response is timed now, before the tools it
                        // calls run; a failed, interrupted, or steered one is not.
                        if matches!(
                            message["stopReason"].as_str(),
                            Some("error" | "aborted" | "steered")
                        ) {
                            self.token_speed.abort();
                        } else {
                            let reported_first_token_ms =
                                message.get("firstTokenMs").and_then(Value::as_u64);
                            let usage = message
                                .get("usage")
                                .and_then(crate::remote_events::pi_usage);
                            let fallback_tokens =
                                usage.as_ref().map_or(0, |usage| usage.output_tokens);
                            let reported_writing =
                                message.get("writingMs").and_then(Value::as_u64).map(|ms| {
                                    let tokens = message
                                        .get("writingTokens")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(fallback_tokens);
                                    (tokens, ms)
                                });
                            let has_usage = usage.as_ref().is_some_and(|usage| {
                                usage.input_tokens > 0
                                    || usage.output_tokens > 0
                                    || usage.cache_read_tokens > 0
                                    || usage.cache_write_tokens > 0
                            });
                            self.token_speed.commit_response(
                                reported_first_token_ms,
                                reported_writing,
                                usage.map(|usage| usage.output_tokens),
                                has_usage,
                                Instant::now(),
                            );
                        }
                        let text = message
                            .get("content")
                            .and_then(Value::as_array)
                            .map(|content| {
                                content
                                    .iter()
                                    .filter(|block| {
                                        block.get("type").and_then(Value::as_str) == Some("text")
                                    })
                                    .filter_map(|block| block.get("text").and_then(Value::as_str))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_default();
                        if message["stopReason"] != "steered" && !text.trim().is_empty() {
                            self.last_assistant_text = Some(text);
                            self.notification_assistant_text = self.last_assistant_text.clone();
                        }
                        let selected_model = message.get("model").and_then(Value::as_str);
                        self.last_routed_model = message
                            .get("responseModel")
                            .and_then(Value::as_str)
                            .filter(|routed| !routed.is_empty() && selected_model != Some(*routed))
                            .map(sanitize_single_line);
                        if message
                            .get("content")
                            .and_then(Value::as_array)
                            .is_some_and(|content| {
                                content.iter().any(|block| {
                                    block.get("type").and_then(Value::as_str) == Some("image")
                                })
                            })
                        {
                            self.finish_assistant_markdown();
                        }
                        self.transcript.record_message_images(&message);
                        self.update_dropped_reasoning(&message);
                    }
                    _ => {
                        self.transcript.record_tool_result_message_images(&message);
                    }
                }
            }
            AgentEvent::Warning { message } => {
                self.finish_streaming_thinking();
                self.transcript.push_str(&format!(
                    "\n[warning] {}\n",
                    sanitize_terminal_text(&message)
                ));
                self.follow_stream_output();
            }
            AgentEvent::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                ..
            } => {
                if let Some(start_offset) = self.retry_stream_start_offset.take() {
                    self.transcript.truncate_text(start_offset);
                    self.streaming_text_content = None;
                    self.closed_streaming_text.clear();
                    self.streaming_thinking.clear();
                    self.transcript.clear_streaming_tool_calls();
                    self.transcript.restore_live_bash_marker();
                    self.assistant_needs_spacer = true;
                }
                self.token_speed.abort();
                self.start_retry_status(attempt, max_attempts, delay_ms);
                self.follow_stream_output();
            }
            AgentEvent::AutoRetryEnd {
                success,
                final_error,
                ..
            } => {
                self.clear_retry_status();
                self.retry_stream_start_offset = None;
                self.status = if success {
                    "Provider request recovered".to_owned()
                } else {
                    final_error
                        .map(|error| format!("Retry failed: {}", sanitize_terminal_text(&error)))
                        .unwrap_or_else(|| "Retry failed".to_owned())
                };
            }
            AgentEvent::TurnStart { .. } => {
                // The working row shows the count with what it counts; the status row is left
                // for what happens within the turn.
                self.turn_open = true;
                self.turns_since_message = self.turns_since_message.saturating_add(1);
                self.token_speed.begin_request(Instant::now());
                self.status.clear();
            }
            AgentEvent::TextDelta { text } => {
                if !text.is_empty() {
                    self.token_speed.first_token(Instant::now());
                }
                self.finish_streaming_thinking();
                self.append_streaming_text(&text);
                self.follow_stream_output();
            }
            AgentEvent::AssistantStream { event } => {
                self.handle_assistant_stream_event(event);
            }
            AgentEvent::ToolCallStart {
                id,
                name,
                input,
                arguments_error,
            } => {
                if name == "workflow"
                    && arguments_error.is_none()
                    && matches!(
                        input.get("action").and_then(Value::as_str),
                        None | Some("start")
                    )
                    && input
                        .get("script")
                        .and_then(Value::as_str)
                        .is_some_and(|script| !script.trim().is_empty())
                {
                    self.sidebar_dismissed = false;
                    self.workflow_launches.insert(id.clone());
                    self.workflows_stale = true;
                }
                // pi puts a Spacer above every tool execution. An assistant text block has
                // paddingY=0, so the spacer is the only blank row between its text and the card.
                self.finish_streaming_thinking();
                self.finish_assistant_markdown();
                self.transcript.record_tool_start(id, name.clone(), input);
                self.assistant_needs_spacer = true;
                self.status = format!("Running tool: {}", sanitize_terminal_text(&name));
                self.follow_stream_output();
            }
            AgentEvent::ToolCallOutput {
                id,
                delta,
                truncated,
            } => {
                if self.transcript.record_tool_output(&id, &delta, truncated) {
                    self.follow_stream_output();
                }
            }
            AgentEvent::ToolCallPreview { id, details } => {
                if self.transcript.record_tool_preview(&id, details) {
                    self.follow_stream_output();
                }
            }
            AgentEvent::ToolCallEnd {
                id,
                name,
                content,
                is_error,
                duration_ms,
                details,
                ..
            } => {
                if name == "workflow" {
                    self.workflow_launches.remove(&id);
                    self.workflows_stale = true;
                } else if matches!(name.as_str(), "bash" | "write_stdin") {
                    self.processes_stale = true;
                } else if name == "send_message" || name.starts_with("team_") {
                    // These join the workspace's team when the session is in none.
                    self.team_stale = true;
                } else if name == "agent"
                    && details
                        .as_ref()
                        .and_then(|value| value.get("taskId"))
                        .and_then(Value::as_str)
                        .is_some()
                {
                    self.sidebar_dismissed = false;
                }
                if !self.transcript.record_tool_end(
                    &id,
                    content.clone(),
                    is_error,
                    duration_ms,
                    details,
                ) {
                    let label = if is_error {
                        "tool error"
                    } else {
                        "tool result"
                    };
                    let duration = duration_ms
                        .map(|duration| format!(" · {duration} ms"))
                        .unwrap_or_default();
                    self.finish_streaming_thinking();
                    self.transcript.push_str(&format!(
                        "\n[{label}: {}{duration}]\n{}\n",
                        sanitize_terminal_text(&name),
                        sanitize_terminal_text(&content)
                    ));
                }
                self.status = if is_error {
                    format!("Tool failed: {}", sanitize_terminal_text(&name))
                } else {
                    format!("Tool completed: {}", sanitize_terminal_text(&name))
                };
                self.follow_stream_output();
            }
            AgentEvent::SessionModelChanged { model } => self.update_model_info(&model),
            AgentEvent::SessionThinkingLevelChanged { level } => {
                if let Some(selection) = parse_thinking_level_name(&level) {
                    self.update_thinking_selection(selection);
                }
            }
            AgentEvent::PlanQuota { quota } => {
                self.plan_quota_fetch = None;
                self.plan_quota = Some(quota);
            }
            // The run reports its context as it works; the session's own figure replaces this
            // estimate when the run ends.
            AgentEvent::ContextUsage {
                tokens,
                context_window,
            } if context_window > 0 => {
                if self.turn_open {
                    self.token_speed.mark_request_dispatched(Instant::now());
                }
                self.context_window = Some(context_window);
                self.context_percent = Some(tokens as f64 / context_window as f64 * 100.0);
            }
            AgentEvent::GoalTodoStateChanged { goal, todos } => {
                self.update_goal_state(goal, false);
                self.todo_state = todos;
            }
            // Automatic compaction happens inside a turn, where nothing else would say the
            // context is being rewritten: the working row names it, and its end reports the
            // checkpoint the resumed session shows as a card.
            AgentEvent::CompactionStart { reason } => {
                self.automatic_compaction_active = reason != CompactionReason::Manual;
            }
            AgentEvent::CompactionEnd {
                reason,
                result,
                aborted,
                error_message,
                ..
            } => {
                self.automatic_compaction_active = false;
                if reason != CompactionReason::Manual && !aborted {
                    self.append_automatic_compaction_result(
                        result.as_ref(),
                        error_message.as_deref(),
                    );
                }
                if let Some(result) = result.as_ref() {
                    self.maybe_emit_compaction_cost_notice(
                        result.tokens_before,
                        result.estimated_tokens_after,
                        result.usage.as_ref(),
                    );
                }
            }
            AgentEvent::TurnEnd {
                turn,
                tool_calls,
                usage,
                stop_reason,
                error_message,
                ..
            } => {
                self.notification_stop_reason = stop_reason.clone();
                self.notification_error = error_message.clone();
                self.turn_open = false;
                if !self.workflow_launches.is_empty() {
                    self.workflow_launches.clear();
                    self.workflows_stale = true;
                }
                self.painted_submitted_prompt = false;
                self.user_message_open = false;
                // The turn as the working row counted it; a tab that joined the run mid-turn has
                // no count, and keeps the runtime's number.
                let turn = if self.turns_since_message > 0 {
                    self.turns_since_message
                } else {
                    turn
                };
                self.finish_thinking_response();
                self.finish_assistant_markdown();
                self.closed_streaming_text.clear();
                self.transcript.clear_streaming_tool_calls();
                // A turn that failed before the provider counted anything reports no usage; the
                // rate of the last request that did stays on the band instead of vanishing.
                if let Some(usage) = usage.as_ref() {
                    let prompt_tokens =
                        usage.input_tokens + usage.cache_read_tokens + usage.cache_write_tokens;
                    if prompt_tokens > 0 && !usage.cache_read_unreported {
                        self.last_cache_hit_rate =
                            Some(usage.cache_read_tokens as f64 / prompt_tokens as f64 * 100.0);
                        if self.notice_cache_misses
                            && let Some(previous) = self.last_turn_cache_read_tokens
                            && previous >= 1024
                            && usage.cache_read_tokens.saturating_mul(2) < previous
                        {
                            let notice = format!(
                                "Prompt cache miss: cached tokens dropped from {} to {}",
                                format_token_count(previous),
                                format_token_count(usage.cache_read_tokens)
                            );
                            self.transcript.push_str("\n");
                            self.transcript.push_theme_style("warning", None, &notice);
                            self.transcript.push_str("\n");
                            self.follow_stream_output();
                        } else if self.notice_cache_warming
                            && self
                                .last_turn_cache_read_tokens
                                .is_none_or(|previous| previous == 0)
                            && usage.cache_read_tokens == 0
                            && usage.cache_write_tokens >= 1024
                        {
                            let notice = format!(
                                "Prompt cache warming: wrote {} cache tokens",
                                format_token_count(usage.cache_write_tokens)
                            );
                            self.transcript.push_str("\n");
                            self.transcript.push_theme_style("dim", None, &notice);
                            self.transcript.push_str("\n");
                            self.follow_stream_output();
                        }
                        self.last_turn_cache_read_tokens = Some(usage.cache_read_tokens);
                    }
                }
                if stop_reason.as_deref() == Some("steered") {
                    self.status = "Updating current task…".to_owned();
                } else if let Some(message) = error_message {
                    if stop_reason.as_deref() == Some("aborted") {
                        crate::append_interrupted_notice(&mut self.transcript, Some(&message));
                        self.status = "Interrupted · enter another prompt".to_owned();
                    } else {
                        self.transcript.separate_message();
                        self.transcript.push_theme_style(
                            "error",
                            None,
                            &format!("✗ Provider error · {}", sanitize_terminal_text(&message)),
                        );
                        self.transcript.push('\n');
                        self.status = format!("Turn {turn} failed");
                    }
                    self.follow_stream_output();
                } else {
                    let status = if tool_calls == 0 {
                        format!("Turn {turn} complete")
                    } else {
                        format!("Turn {turn} complete · {tool_calls} tool call(s)")
                    };
                    self.status = status;
                }
            }
            AgentEvent::AgentError { message } => {
                self.notification_error = Some(message);
                self.turn_open = false;
                self.token_speed.abort();
                self.finish_thinking_response();
                self.finish_assistant_markdown();
                self.closed_streaming_text.clear();
                self.transcript.clear_streaming_tool_calls();
            }
            AgentEvent::AgentEnd => {
                self.working_since = None;
                self.turn_open = false;
                self.painted_submitted_prompt = false;
                self.user_message_open = false;
                self.finish_thinking_response();
                self.finish_assistant_markdown();
                self.closed_streaming_text.clear();
                self.transcript.clear_streaming_tool_calls();
                if !self.transcript.ends_with('\n') {
                    self.transcript.push('\n');
                }
                if !self.status.starts_with("Turn ") || !self.status.ends_with(" failed") {
                    self.status = "Agent pass ended".to_owned();
                }
            }
            AgentEvent::AgentCancelled => {
                self.end_unfinished_run();
                crate::append_interrupted_notice(&mut self.transcript, None);
                self.status = "Interrupted · finishing current turn…".to_owned();
                self.follow_stream_output();
            }
            // Keep this frontend source-compatible as the headless core adds
            // richer structured lifecycle, usage, and reasoning events.
            _ => {}
        }
    }

    /// Appends a user message consumed during an active run (such as a queued steer or follow-up,
    /// or another peer's prompt on a shared session) when this tab has not already painted it.
    fn handle_user_message_end(&mut self, message: &Value, started: bool) {
        if self.show_deferred_answers(message) {
            return;
        }
        if !started {
            return;
        }
        if std::mem::take(&mut self.painted_submitted_prompt) {
            self.painted_submitted_prompt_text = None;
            self.transcript.record_message_images(message);
            return;
        }
        let (text, image_count) = match message.get("content") {
            Some(Value::String(text)) => (Some(text.clone()), 0),
            Some(Value::Array(blocks)) => {
                let text = blocks
                    .iter()
                    .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|block| block.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n");
                let images = blocks
                    .iter()
                    .filter(|block| block.get("type").and_then(Value::as_str) == Some("image"))
                    .count();
                ((!text.is_empty()).then_some(text), images)
            }
            _ => (None, 0),
        };
        if self
            .painted_submitted_prompt_text
            .as_deref()
            .is_some_and(|expected| expected == text.as_deref().unwrap_or_default())
        {
            self.painted_submitted_prompt_text = None;
            self.transcript.record_message_images(message);
            return;
        }
        if text.is_some() || image_count > 0 {
            self.finish_streaming_thinking();
            self.finish_assistant_markdown();
            self.assistant_needs_spacer = true;
            let text = text
                .as_deref()
                .map(sanitize_terminal_text)
                .unwrap_or_default();
            if let Some((name, content)) = crate::session_transcript::parse_skill_message(&text) {
                append_skill_card(&mut self.transcript, EntryId::new(), name, &content);
            } else {
                let attached = if image_count == 0 {
                    String::new()
                } else {
                    format!(" [{image_count} image(s) attached]")
                };
                let author = message
                    .get("author")
                    .and_then(|author| author.get("name"))
                    .and_then(Value::as_str);
                let is_chitchat = message
                    .get("roomClass")
                    .or_else(|| message.get("room_class"))
                    .and_then(Value::as_str)
                    == Some("chitchat");
                append_authored_user_transcript_message(
                    &mut self.transcript,
                    author,
                    is_chitchat,
                    &text,
                    &attached,
                );
            }
            self.transcript.record_message_images(message);
            self.follow_stream_output();
        }
    }

    fn handle_assistant_stream_event(&mut self, event: AssistantStreamEvent) {
        // The stream's own events time the response: its first content starts the clock, and its
        // end stops it with the output tokens the provider counted.
        let now = Instant::now();
        match &event {
            AssistantStreamEvent::ReasoningDeadline { deadline_ms } => {
                self.reasoning_deadline_ms = Some(*deadline_ms);
                return;
            }
            AssistantStreamEvent::Start => {
                self.token_speed.start();
            }
            AssistantStreamEvent::Error { .. } => {
                self.token_speed.abort();
            }
            AssistantStreamEvent::Done { usage, .. } => {
                if let Some(usage) = usage {
                    let reasoning_tokens = usage.reasoning_tokens.unwrap_or(0);
                    let tokens = if self.streaming_thinking.is_empty() && reasoning_tokens > 0 {
                        usage.output_tokens.saturating_sub(reasoning_tokens)
                    } else {
                        usage.output_tokens
                    };
                    self.token_speed.finish_stream_done(tokens, now);
                }
            }
            AssistantStreamEvent::TextDelta { delta, .. } if !delta.is_empty() => {
                self.token_speed.first_token(now);
            }
            AssistantStreamEvent::ThinkingDelta { delta, .. }
                if !delta.trim().is_empty() && delta != "[Reasoning redacted]" =>
            {
                self.token_speed.first_token(now);
            }
            AssistantStreamEvent::ToolCallStart {
                name, arguments, ..
            } if !name.is_empty() || !arguments.is_empty() => {
                self.token_speed.first_token(now);
            }
            AssistantStreamEvent::ToolCallDelta { delta, .. } if !delta.is_empty() => {
                self.token_speed.first_token(now);
            }
            AssistantStreamEvent::TextStart { .. }
            | AssistantStreamEvent::TextDelta { .. }
            | AssistantStreamEvent::TextEnd { .. }
            | AssistantStreamEvent::ThinkingStart { .. }
            | AssistantStreamEvent::ThinkingDelta { .. }
            | AssistantStreamEvent::ThinkingEnd { .. }
            | AssistantStreamEvent::ToolCallStart { .. }
            | AssistantStreamEvent::ToolCallDelta { .. }
            | AssistantStreamEvent::ToolCallEnd { .. } => {}
        }
        match event {
            AssistantStreamEvent::Start => {
                self.finish_thinking_response();
                self.finish_assistant_markdown();
                self.closed_streaming_text.clear();
                self.transcript.clear_streaming_tool_calls();
                self.assistant_needs_spacer = true;
            }
            AssistantStreamEvent::ThinkingStart { .. } => self.finish_assistant_markdown(),
            AssistantStreamEvent::ThinkingDelta {
                content_index,
                delta,
            } => {
                self.append_streaming_thinking(content_index, &delta);
            }
            AssistantStreamEvent::ThinkingEnd {
                content_index,
                content,
            } => {
                self.end_streaming_thinking(content_index, &content);
            }
            AssistantStreamEvent::TextStart { content_index } => {
                self.finish_streaming_thinking();
                self.start_streaming_text_content(content_index);
            }
            AssistantStreamEvent::TextEnd {
                content_index,
                content,
            } => {
                self.finish_streaming_thinking();
                self.finish_streaming_text_content(content_index, &content);
            }
            AssistantStreamEvent::ToolCallStart {
                content_index,
                id,
                name,
                arguments,
            } => {
                self.finish_streaming_thinking();
                self.finish_assistant_markdown();
                self.status = format!("Preparing tool: {}", sanitize_single_line(&name));
                self.transcript
                    .start_streaming_tool_call(content_index, id, name, arguments);
                self.assistant_needs_spacer = true;
            }
            AssistantStreamEvent::ToolCallDelta {
                content_index,
                delta,
            } => {
                self.transcript
                    .append_streaming_tool_arguments(content_index, &delta);
            }
            AssistantStreamEvent::ToolCallEnd {
                content_index,
                id,
                name,
                arguments,
                ..
            } => {
                self.transcript
                    .finish_streaming_tool_call(content_index, id, name, arguments);
            }
            AssistantStreamEvent::Error { .. } => {
                self.finish_thinking_response();
                self.finish_assistant_markdown();
                self.closed_streaming_text.clear();
                self.transcript.clear_streaming_tool_calls();
            }
            _ => {}
        }
        self.follow_stream_output();
    }

    /// A replacement transcript has its own block boundaries and byte offsets.
    pub(super) fn reset_transcript_stream(&mut self) {
        self.streaming_text_content = None;
        self.closed_streaming_text.clear();
        self.streaming_thinking.clear();
        self.retry_stream_start_offset = None;
        self.assistant_needs_spacer = true;
    }

    pub(crate) fn finish_assistant_markdown(&mut self) {
        if let Some(streaming) = self.streaming_text_content.take() {
            let StreamingTextContent {
                content_index,
                start_offset,
                mut body_start,
                streamed,
                display,
                ..
            } = streaming;
            let finished_body_start =
                display.finish(&mut self.transcript, &mut self.assistant_needs_spacer);
            if body_start.is_none() {
                body_start = finished_body_start;
            }
            let end_offset = self.transcript.text.len();
            self.closed_streaming_text.insert(
                content_index.unwrap_or(usize::MAX),
                ClosedStreamingText {
                    streamed,
                    start_offset,
                    body_start,
                    end_offset,
                },
            );
        }
    }

    fn start_streaming_text_content(&mut self, content_index: usize) {
        if let Some(streaming) = self.streaming_text_content.as_mut() {
            if streaming.content_index.is_none() {
                streaming.content_index = Some(content_index);
                return;
            }
            if streaming.content_index == Some(content_index) {
                return;
            }
        }
        self.finish_assistant_markdown();
        self.streaming_text_content = Some(StreamingTextContent {
            content_index: Some(content_index),
            start_offset: self.transcript.text.len(),
            initial_spacer: self.assistant_needs_spacer,
            ..Default::default()
        });
    }

    pub(crate) fn append_streaming_text(&mut self, text: &str) {
        let sanitized = sanitize_terminal_text(text);
        if sanitized.is_empty() {
            return;
        }
        let streaming = self.streaming_text_content.get_or_insert_default();
        if streaming.streamed.is_empty() {
            streaming.start_offset = self.transcript.text.len();
            streaming.initial_spacer = self.assistant_needs_spacer;
        }
        streaming.streamed.push_str(&sanitized);
        streaming.display.append(
            &mut self.transcript,
            &mut self.assistant_needs_spacer,
            &sanitized,
        );
        if streaming.body_start.is_none() {
            streaming.body_start = streaming.display.body_start();
        }
    }

    fn reconcile_closed_streaming_text(
        &mut self,
        closed: ClosedStreamingText,
        final_content: &str,
    ) {
        if final_content.trim().is_empty() || final_content == closed.streamed {
            return;
        }
        let mut replacement = Transcript::default();
        replacement.image_previews_enabled = self.transcript.image_previews_enabled;
        let mut spacer = false;
        let mut display = AssistantText::default();
        display.append(&mut replacement, &mut spacer, final_content);
        let _ = display.finish(&mut replacement, &mut spacer);
        let (start, end) = match closed.body_start {
            Some(body_start) => (body_start, closed.end_offset),
            None => (closed.start_offset, closed.end_offset),
        };
        let replacement_len = replacement.text.len();
        self.transcript
            .replace_text_range(start..end, &replacement.text);
        self.shift_assistant_stream_offsets(end, start + replacement_len);
    }

    fn finish_streaming_text_content(&mut self, content_index: usize, final_content: &str) {
        let final_content = sanitize_terminal_text(final_content);
        let current_matches = self
            .streaming_text_content
            .as_ref()
            .and_then(|streaming| streaming.content_index)
            == Some(content_index);
        let mut closed: Option<ClosedStreamingText> = if current_matches {
            None
        } else {
            self.closed_streaming_text.remove(&content_index)
        };
        if closed.is_none() && !current_matches {
            closed = self.closed_streaming_text.remove(&usize::MAX);
        }
        if let Some(closed) = closed {
            self.reconcile_closed_streaming_text(closed, &final_content);
            return;
        }
        self.start_streaming_text_content(content_index);
        let mut streaming = self.streaming_text_content.take().expect("text block");
        if !final_content.trim().is_empty() {
            // Re-escape reserved markers as a whole if a delta split their spelling.
            let tail = final_content
                .strip_prefix(&streaming.streamed)
                .filter(|_| !streaming.streamed.contains(TRANSCRIPT_MARKER_LEAD));
            let tail = tail.unwrap_or_else(|| {
                // A provider correction can change the boundary between the summary and reply.
                self.transcript.truncate_text(streaming.start_offset);
                self.assistant_needs_spacer = streaming.initial_spacer;
                streaming.display = AssistantText::default();
                &final_content
            });
            streaming
                .display
                .append(&mut self.transcript, &mut self.assistant_needs_spacer, tail);
        }
        let _ = streaming
            .display
            .finish(&mut self.transcript, &mut self.assistant_needs_spacer);
    }

    fn append_streaming_thinking(&mut self, content_index: usize, delta: &str) {
        let delta = sanitize_terminal_text(delta);
        if delta.is_empty() {
            return;
        }
        self.streaming_thinking.entry(content_index).or_default();
        self.append_visible_thinking(content_index, &delta);
    }

    fn append_visible_thinking(&mut self, content_index: usize, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let block = self
            .streaming_thinking
            .get_mut(&content_index)
            .expect("thinking block");
        block.streamed.push_str(delta);
        if block.open {
            self.transcript.push_str(delta);
            let run = block.runs.last_mut().expect("open thinking run");
            run.range.end = self.transcript.text.len();
            run.streamed_end = block.streamed.len();
            return;
        }
        if delta.trim().is_empty() {
            // A paragraph break on its own should not open another foldable thinking run.
            return;
        }
        // A tool or another content block may have appeared since the last delta. Start
        // the next run at the tail and keep the previous run available for final corrections.
        self.finish_streaming_thinking();
        self.finish_assistant_markdown();
        self.transcript
            .start_assistant_block(&mut self.assistant_needs_spacer);
        self.transcript.begin_theme_style("thinkingText", None);
        self.transcript.begin_thinking();
        let start = self.transcript.text.len();
        let block = self
            .streaming_thinking
            .get_mut(&content_index)
            .expect("thinking block");
        let streamed_start = block.runs.last().map_or(0, |run| run.streamed_end);
        self.transcript.push_str(&block.streamed[streamed_start..]);
        block.runs.push(StreamingThinkingRun {
            range: start..self.transcript.text.len(),
            streamed_end: block.streamed.len(),
        });
        block.open = true;
    }

    fn end_streaming_thinking(&mut self, content_index: usize, content: &str) {
        let content = sanitize_terminal_text(content);
        if !content.trim().is_empty() {
            let block = self.streaming_thinking.entry(content_index).or_default();
            if block.runs.is_empty() {
                block.streamed.clear();
                self.append_visible_thinking(content_index, content.trim());
            } else {
                self.reconcile_streaming_thinking(content_index, content.trim());
            }
        }
        if self
            .streaming_thinking
            .get(&content_index)
            .is_some_and(|block| block.open)
        {
            self.finish_streaming_thinking();
        }
    }

    fn reconcile_streaming_thinking(&mut self, content_index: usize, content: &str) {
        let block = &self.streaming_thinking[&content_index];
        let ends = block.final_run_ends(content);
        let open_run = block.open.then_some(ends.len() - 1);
        let mut start = 0;
        for (index, end) in ends.into_iter().enumerate() {
            let text = &content[start..end];
            start = end;
            // Closed runs have their closing newline outside the editable range.
            let text = if Some(index) == open_run {
                text
            } else {
                text.strip_suffix('\n').unwrap_or(text)
            };
            let escaped = Transcript::escape_reserved_markers(text);
            let range = self.streaming_thinking[&content_index].runs[index]
                .range
                .clone();
            if self.transcript.text[range.clone()] != escaped {
                let new_end = range.start + escaped.len();
                self.transcript
                    .replace_escaped_text(range.clone(), &escaped);
                self.shift_assistant_stream_offsets(range.end, new_end);
                self.streaming_thinking
                    .get_mut(&content_index)
                    .expect("thinking block")
                    .runs[index]
                    .range = range.start..new_end;
            }
        }
    }

    pub(crate) fn shift_assistant_stream_offsets(&mut self, old_end: usize, new_end: usize) {
        let shift = |offset: &mut usize| {
            if *offset >= old_end {
                *offset = new_end + (*offset - old_end);
            }
        };
        for block in self.streaming_thinking.values_mut() {
            for run in &mut block.runs {
                if run.range.start >= old_end {
                    shift(&mut run.range.start);
                    shift(&mut run.range.end);
                }
            }
        }
        if let Some(start) = &mut self.retry_stream_start_offset {
            shift(start);
        }
        if let Some(streaming) = &mut self.streaming_text_content {
            shift(&mut streaming.start_offset);
            if let Some(body_start) = &mut streaming.body_start {
                shift(body_start);
            }
        }
        for closed in self.closed_streaming_text.values_mut() {
            shift(&mut closed.start_offset);
            if let Some(body_start) = &mut closed.body_start {
                shift(body_start);
            }
            shift(&mut closed.end_offset);
        }
    }

    /// Once the response is over, later responses can reuse its content indexes. The Core's
    /// event stream closes the response with MessageEnd and can omit the typed stream events.
    fn finish_thinking_response(&mut self) {
        self.finish_streaming_thinking();
        self.streaming_thinking.clear();
    }

    pub(crate) fn finish_streaming_thinking(&mut self) {
        let Some(block) = self
            .streaming_thinking
            .values_mut()
            .find(|block| block.open)
        else {
            return;
        };
        let run = block.runs.last_mut().expect("open thinking run");
        if self.transcript.text[..run.range.end].ends_with('\n') {
            run.range.end -= 1;
        } else {
            self.transcript.push('\n');
        }
        // Keep the closing line break outside the editable text.
        block.open = false;
        self.transcript.end_thinking();
        self.transcript.end_theme_style();
        self.assistant_needs_spacer = true;
    }
}

/// The string value of one field in a JSON object whose text is still streaming, once its closing
/// quote has arrived. Anything after an incomplete string is left out.
fn partial_json_string_field(arguments: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = arguments.find(&needle)? + needle.len();
    let mut rest = arguments[start..].trim_start();
    rest = rest.strip_prefix(':')?.trim_start();
    rest = rest.strip_prefix('"')?;
    let mut value = String::new();
    let mut chars = rest.chars();
    while let Some(character) = chars.next() {
        match character {
            '"' => return Some(value),
            '\\' => {
                let escaped = chars.next()?;
                value.push(match escaped {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    '"' => '"',
                    '\\' => '\\',
                    '/' => '/',
                    other => other,
                });
            }
            character => value.push(character),
        }
    }
    None
}

fn partial_json_number_field(arguments: &str, key: &str) -> Option<f64> {
    let needle = format!("\"{key}\"");
    let start = arguments.find(&needle)? + needle.len();
    let rest = arguments[start..]
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    let digits = rest
        .chars()
        .take_while(|character| {
            character.is_ascii_digit() || matches!(character, '-' | '.' | 'e' | 'E' | '+')
        })
        .collect::<String>();
    digits.parse().ok()
}

/// The arguments a streaming tool call has completed so far. The full JSON is used once it
/// parses; before that, every closed scalar field lets the card paint the call instead of waiting
/// for the whole assistant message.
pub(crate) fn partial_tool_input(arguments: &str) -> Value {
    if let Ok(value) = serde_json::from_str::<Value>(arguments) {
        return value;
    }
    let mut input = serde_json::Map::new();
    for key in [
        "command",
        "path",
        "file_path",
        "pattern",
        "action",
        "sessionId",
        "content",
        "description",
    ] {
        if let Some(value) = partial_json_string_field(arguments, key) {
            input.insert(key.to_owned(), Value::String(value));
        }
    }
    for key in ["offset", "limit", "timeout", "yieldMs"] {
        if let Some(value) = partial_json_number_field(arguments, key) {
            input.insert(key.to_owned(), json!(value));
        }
    }
    Value::Object(input)
}

pub(crate) fn streaming_arguments_preview(arguments: &str) -> String {
    const MAX_PREVIEW_GRAPHEMES: usize = 2_000;
    let mut graphemes = arguments.graphemes(true);
    let preview = graphemes
        .by_ref()
        .take(MAX_PREVIEW_GRAPHEMES)
        .collect::<String>();
    if graphemes.next().is_some() {
        format!("{preview}… [preview truncated]")
    } else {
        preview
    }
}
