//! What each agent of a subagent run did, kept for frontends that show an agent's work in
//! detail: the messages it received and wrote, its reasoning, every tool call with its input and
//! result, its model turns, and the retries, compactions and errors along the way.
//!
//! A history lives beside its run's snapshot rather than in it. A snapshot is copied to every
//! watcher on each change, while a history is read on demand, and only the entries that changed
//! since the reader's last revision. Each agent's history is bounded in entries and in bytes: the
//! oldest entries go first, and long texts keep their beginning and their end.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtime::{AgentEvent, AssistantStreamEvent};

/// Most entries one agent's history keeps; older ones are dropped first.
pub const MAX_SUBAGENT_HISTORY_ENTRIES: usize = 400;

/// Most bytes one agent's history keeps, roughly as its entries serialize.
const MAX_HISTORY_BYTES: usize = 768 * 1024;

/// Most characters a message, a reply or a block of reasoning keeps.
const MAX_HISTORY_TEXT_CHARS: usize = 16_000;

/// Most characters a tool call's output keeps. A finished call keeps the beginning and the end of
/// its result; a running one keeps the end of what it printed so far.
const MAX_HISTORY_OUTPUT_CHARS: usize = 12_000;

/// Most characters one string inside a tool call's input or details keeps.
const MAX_HISTORY_VALUE_CHARS: usize = 8_000;

/// Most items one array or object inside a tool call's input or details keeps.
const MAX_HISTORY_VALUE_ITEMS: usize = 100;

/// How deep a tool call's input or details are kept before the rest is summarized.
const MAX_HISTORY_VALUE_DEPTH: usize = 12;

/// Most bytes one page of history carries. A reader that gets a page with `more` set asks again
/// from the page's revision.
const MAX_HISTORY_PAGE_BYTES: usize = 256 * 1024;

/// The shortest gap between two run-list updates that report only a running tool's output. The
/// history itself takes every chunk; watchers learn of them at this pace, or with the next event.
const OUTPUT_PUBLISH_INTERVAL_MS: u64 = 250;

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// One thing an agent did, in the order it happened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentHistoryEntry {
    /// The entry's place in the agent's history, from 1. It stays with the entry while older
    /// entries are dropped.
    pub seq: u64,
    /// The history's revision when this entry last changed. A running tool call or turn changes
    /// as it goes; a reader that passes its last revision receives the entries changed since.
    pub revision: u64,
    /// When the entry was recorded, in milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// The model turn the entry belongs to, from 1; 0 before the first turn.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub turn: u32,
    #[serde(flatten)]
    pub event: SubagentHistoryEvent,
}

/// What a history entry records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SubagentHistoryEvent {
    /// A message the agent received: its task first, then any steering or follow-up.
    Prompt { text: String },
    /// A model turn: it starts with the turn and is filled in when the turn ends.
    Turn {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ended_at_ms: Option<u64>,
        #[serde(default)]
        tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Reasoning the model showed before it answered. A provider that hides its reasoning sends
    /// a redacted block with no text.
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        redacted: bool,
    },
    /// What the agent wrote.
    Reply { text: String },
    /// A tool call: it starts with the call, takes the output a command prints as it runs, and is
    /// filled in with the result.
    Tool(SubagentToolCall),
    /// A model request failed and is retried after a delay.
    Retry {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error: String,
    },
    /// Something the runtime reported: a compaction, a warning, an error, a stop.
    Notice {
        level: SubagentNoticeLevel,
        message: String,
    },
}

/// One tool call an agent made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentToolCall {
    pub id: String,
    pub name: String,
    /// The call's arguments. Long strings keep their beginning and end, and long lists their
    /// first items.
    pub input: Value,
    pub status: SubagentToolStatus,
    /// While the call runs, the end of what it printed so far; once it ends, its result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Whether `output` left part of the output out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub output_truncated: bool,
    /// The structured result the tool reported, such as an edit's diff, bounded like `input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// How a tool call stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentToolStatus {
    Running,
    Completed,
    Failed,
}

/// How much a runtime notice matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentNoticeLevel {
    Info,
    Warning,
    Error,
}

/// The entries of one agent's history that changed after a revision.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentHistoryPage {
    pub task_id: String,
    /// The agent's index in its run.
    pub step: usize,
    /// The revision this page brings the reader to. Pass it as `after` to receive only what
    /// changes from here.
    pub revision: u64,
    /// The oldest entry the history still keeps; a reader drops the entries before it.
    pub first_seq: u64,
    /// How many entries were dropped from the front to keep the history bounded.
    #[serde(default)]
    pub dropped: u64,
    /// The entries that are new or changed after the requested revision, oldest change first.
    pub entries: Vec<SubagentHistoryEntry>,
    /// Whether more changes wait than one page carries; ask again from `revision`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
}

impl SubagentHistoryPage {
    /// A page for a run with no history: one restored after a restart, which keeps no record of
    /// what its agents did.
    pub(crate) fn empty(task_id: &str, step: usize) -> Self {
        Self {
            task_id: task_id.to_owned(),
            step,
            ..Self::default()
        }
    }
}

/// What recording an event did to a history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recorded {
    /// The event is not part of the history.
    Nothing,
    /// The history changed; watchers should hear of it now.
    Changed,
    /// The history changed, but only by output that watchers hear of at a slower pace.
    Quiet,
}

/// Which kind of streamed assistant block a content index carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamKind {
    Thinking,
    Reply,
}

/// A thinking or reply entry that the current assistant response is still streaming into.
#[derive(Clone, Copy, Debug)]
struct StreamEntry {
    seq: u64,
    kind: StreamKind,
}

/// One agent's history.
#[derive(Debug, Default)]
pub(crate) struct StepHistory {
    entries: VecDeque<SubagentHistoryEntry>,
    /// Each entry's approximate size, in the same order.
    sizes: VecDeque<usize>,
    bytes: usize,
    next_seq: u64,
    revision: u64,
    dropped: u64,
    turn: u32,
    last_publish_ms: u64,
    /// The revision the run's journal holds the entries up to.
    journaled: u64,
    /// Assistant blocks the current response is streaming into, by content index.
    streams: HashMap<usize, StreamEntry>,
    /// Prompts accepted for delivery whose user message has not reached the history yet.
    pending_prompts: VecDeque<(String, u64)>,
}

impl StepHistory {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// The entries changed since the journal last took them, which it writes next.
    pub(crate) fn take_unjournaled(&mut self) -> Vec<SubagentHistoryEntry> {
        let journaled = self.journaled;
        self.journaled = self.revision;
        self.entries
            .iter()
            .filter(|entry| entry.revision > journaled)
            .cloned()
            .collect()
    }

    /// Every entry the history keeps, in order.
    pub(crate) fn entries(&self) -> Vec<SubagentHistoryEntry> {
        self.entries.iter().cloned().collect()
    }

    /// How many entries were dropped from the front to keep the history bounded.
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped
    }

    /// A history read back from a journal: the last version of each entry, in order. When the
    /// process stopped before the agent finished, what was still running is marked as cut
    /// short, since it will never end.
    pub(crate) fn restore(
        entries: Vec<SubagentHistoryEntry>,
        interrupted_at_ms: Option<u64>,
    ) -> Self {
        let mut latest = std::collections::BTreeMap::new();
        for entry in entries {
            latest.insert(entry.seq, entry);
        }
        let mut history = Self {
            dropped: latest
                .keys()
                .next()
                .map_or(0, |first| first.saturating_sub(1)),
            ..Self::default()
        };
        for (_, mut entry) in latest {
            if let Some(stopped) = interrupted_at_ms {
                interrupt(&mut entry.event, stopped);
            }
            history.turn = entry.turn;
            history.next_seq = entry.seq;
            history.revision += 1;
            entry.revision = history.revision;
            let size = entry_size(&entry);
            history.entries.push_back(entry);
            history.sizes.push_back(size);
            history.bytes += size;
        }
        if let Some(stopped) = interrupted_at_ms
            && !history.entries.is_empty()
        {
            history.notice(
                stopped,
                SubagentNoticeLevel::Warning,
                "The process stopped before this agent finished".to_owned(),
            );
        }
        history.trim();
        history.journaled = history.revision;
        history
    }

    /// Record what `event` says the agent did, at `now_ms`.
    pub(crate) fn record(&mut self, event: &AgentEvent, now_ms: u64) -> Recorded {
        let recorded = self.apply(event, now_ms);
        match recorded {
            Recorded::Changed => self.last_publish_ms = now_ms,
            Recorded::Quiet
                if now_ms.saturating_sub(self.last_publish_ms) >= OUTPUT_PUBLISH_INTERVAL_MS =>
            {
                self.last_publish_ms = now_ms;
                return Recorded::Changed;
            }
            Recorded::Quiet | Recorded::Nothing => {}
        }
        recorded
    }

    fn apply(&mut self, event: &AgentEvent, now_ms: u64) -> Recorded {
        match event {
            AgentEvent::TurnStart { turn } => {
                self.turn = u32::try_from(*turn).unwrap_or(u32::MAX);
                self.push(
                    now_ms,
                    SubagentHistoryEvent::Turn {
                        ended_at_ms: None,
                        tokens: 0,
                        stop_reason: None,
                        error: None,
                    },
                );
            }
            AgentEvent::TurnEnd {
                turn,
                usage,
                stop_reason,
                error_message,
                ..
            } => {
                let turn = u32::try_from(*turn).unwrap_or(u32::MAX);
                let Some(seq) = self.turn_seq(turn) else {
                    return Recorded::Nothing;
                };
                let tokens = usage.as_ref().map_or(0, |usage| {
                    usage.input_tokens.saturating_add(usage.output_tokens)
                });
                self.change(seq, |event| {
                    if let SubagentHistoryEvent::Turn {
                        ended_at_ms,
                        tokens: turn_tokens,
                        stop_reason: turn_stop,
                        error,
                    } = event
                    {
                        *ended_at_ms = Some(now_ms);
                        *turn_tokens = tokens;
                        turn_stop.clone_from(stop_reason);
                        *error = error_message
                            .as_deref()
                            .map(|message| bound_text(message, MAX_HISTORY_TEXT_CHARS).0);
                    }
                });
            }
            AgentEvent::MessageEnd { message } => {
                return self.record_message(message, now_ms);
            }
            AgentEvent::AssistantStream { event } => {
                return self.record_stream(event, now_ms);
            }
            // Text reaches the history through the assistant stream events, which also carry
            // the content block they belong to; this parallel delta would add the text twice.
            AgentEvent::TextDelta { .. } => return Recorded::Nothing,
            AgentEvent::ToolCallStart {
                id, name, input, ..
            } => {
                self.push(
                    now_ms,
                    SubagentHistoryEvent::Tool(SubagentToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        input: bound_value(input, 0),
                        status: SubagentToolStatus::Running,
                        output: None,
                        output_truncated: false,
                        details: None,
                        ended_at_ms: None,
                        duration_ms: None,
                    }),
                );
            }
            AgentEvent::ToolCallPreview { id, details } => {
                let Some(seq) = self.tool_seq(id) else {
                    return Recorded::Nothing;
                };
                self.change(seq, |event| {
                    if let SubagentHistoryEvent::Tool(call) = event
                        && call.details.is_none()
                    {
                        call.details = Some(bound_value(details, 0));
                    }
                });
            }
            AgentEvent::ToolCallOutput {
                id,
                delta,
                truncated,
            } => {
                let Some(seq) = self.tool_seq(id) else {
                    return Recorded::Nothing;
                };
                self.change(seq, |event| {
                    if let SubagentHistoryEvent::Tool(call) = event
                        && call.status == SubagentToolStatus::Running
                    {
                        let output = call.output.get_or_insert_with(String::new);
                        let cut = append_tail(output, delta, MAX_HISTORY_OUTPUT_CHARS);
                        call.output_truncated |= cut || *truncated;
                    }
                });
                return Recorded::Quiet;
            }
            AgentEvent::ToolCallEnd {
                id,
                name,
                content,
                is_error,
                details,
                duration_ms,
            } => {
                let (output, cut) = bound_text(content, MAX_HISTORY_OUTPUT_CHARS);
                let finish = |call: &mut SubagentToolCall| {
                    call.status = if *is_error {
                        SubagentToolStatus::Failed
                    } else {
                        SubagentToolStatus::Completed
                    };
                    call.output = Some(output);
                    call.output_truncated = cut;
                    if let Some(details) = details {
                        call.details = Some(bound_value(details, 0));
                    }
                    call.ended_at_ms = Some(now_ms);
                    call.duration_ms = *duration_ms;
                };
                match self.tool_seq(id) {
                    Some(seq) => {
                        self.change(seq, |event| {
                            if let SubagentHistoryEvent::Tool(call) = event {
                                finish(call);
                            }
                        });
                    }
                    // The call's start was dropped to bound the history; its end still counts.
                    None => {
                        let mut call = SubagentToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            input: Value::Null,
                            status: SubagentToolStatus::Running,
                            output: None,
                            output_truncated: false,
                            details: None,
                            ended_at_ms: None,
                            duration_ms: None,
                        };
                        finish(&mut call);
                        self.push(now_ms, SubagentHistoryEvent::Tool(call));
                    }
                }
            }
            AgentEvent::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => self.push(
                now_ms,
                SubagentHistoryEvent::Retry {
                    attempt: *attempt,
                    max_attempts: *max_attempts,
                    delay_ms: *delay_ms,
                    error: bound_text(error_message, MAX_HISTORY_TEXT_CHARS).0,
                },
            ),
            AgentEvent::AutoRetryEnd {
                success: false,
                final_error,
                ..
            } => self.notice(
                now_ms,
                SubagentNoticeLevel::Error,
                match final_error {
                    Some(error) => format!("Gave up retrying: {error}"),
                    None => "Gave up retrying".to_owned(),
                },
            ),
            AgentEvent::CompactionStart { reason } => self.notice(
                now_ms,
                SubagentNoticeLevel::Info,
                format!("Compacting the context ({})", compaction_reason(*reason)),
            ),
            AgentEvent::CompactionEnd {
                result,
                aborted,
                error_message,
                ..
            } => {
                let (level, message) = match (error_message, result, aborted) {
                    (Some(error), _, _) => (
                        SubagentNoticeLevel::Error,
                        format!("Compaction failed: {error}"),
                    ),
                    (None, _, true) => (
                        SubagentNoticeLevel::Warning,
                        "Compaction was stopped".to_owned(),
                    ),
                    (None, Some(result), false) => (
                        SubagentNoticeLevel::Info,
                        format!(
                            "Compacted the context from about {} to {} tokens",
                            result.tokens_before, result.estimated_tokens_after
                        ),
                    ),
                    (None, None, false) => (
                        SubagentNoticeLevel::Info,
                        "Compacted the context".to_owned(),
                    ),
                };
                self.notice(now_ms, level, message);
            }
            AgentEvent::Warning { message } => {
                self.notice(now_ms, SubagentNoticeLevel::Warning, message.clone());
            }
            AgentEvent::AgentError { message } => {
                self.notice(now_ms, SubagentNoticeLevel::Error, message.clone());
            }
            AgentEvent::AgentCancelled => {
                self.pending_prompts.clear();
                self.notice(now_ms, SubagentNoticeLevel::Warning, "Stopped".to_owned());
            }
            AgentEvent::AgentEnd => {
                self.pending_prompts.clear();
                return Recorded::Nothing;
            }
            _ => return Recorded::Nothing,
        }
        Recorded::Changed
    }

    /// Record a live assistant stream event so thinking and text reach the page while the
    /// response is still being written, instead of only when the whole message ends.
    fn record_stream(&mut self, event: &AssistantStreamEvent, now_ms: u64) -> Recorded {
        match event {
            AssistantStreamEvent::Start => {
                self.streams.clear();
                Recorded::Nothing
            }
            AssistantStreamEvent::ThinkingStart { .. } | AssistantStreamEvent::TextStart { .. } => {
                Recorded::Nothing
            }
            AssistantStreamEvent::ThinkingDelta {
                content_index,
                delta,
            } => self.append_stream_text(*content_index, StreamKind::Thinking, delta, now_ms),
            AssistantStreamEvent::ThinkingEnd {
                content_index,
                content,
            } => self.finish_stream_text(*content_index, StreamKind::Thinking, content, now_ms),
            AssistantStreamEvent::TextDelta {
                content_index,
                delta,
            } => self.append_stream_text(*content_index, StreamKind::Reply, delta, now_ms),
            AssistantStreamEvent::TextEnd {
                content_index,
                content,
            } => self.finish_stream_text(*content_index, StreamKind::Reply, content, now_ms),
            // Tool calls are recorded with their execution events, which carry the parsed input
            // and the result. Streaming arguments have no place in the history's tool call shape.
            AssistantStreamEvent::ReasoningDeadline { .. }
            | AssistantStreamEvent::ToolCallStart { .. }
            | AssistantStreamEvent::ToolCallDelta { .. }
            | AssistantStreamEvent::ToolCallEnd { .. }
            | AssistantStreamEvent::Done { .. }
            | AssistantStreamEvent::Error { .. } => Recorded::Nothing,
        }
    }

    /// Append a streamed delta to the entry that shows the block at `content_index`, opening it
    /// when the first real content arrives. Returns [`Recorded::Quiet`] while text grows so a
    /// streaming response updates the run list at the same pace as a running command's output.
    fn append_stream_text(
        &mut self,
        content_index: usize,
        kind: StreamKind,
        delta: &str,
        now_ms: u64,
    ) -> Recorded {
        if delta.is_empty() {
            return Recorded::Nothing;
        }
        if let Some(stream) = self.streams.get(&content_index).copied()
            && stream.kind == kind
            && self.index(stream.seq).is_some()
        {
            self.change(stream.seq, |event| append_streamed_text(event, kind, delta));
            return Recorded::Quiet;
        }
        // Wait for real content before opening a thinking or reply entry, the way a complete
        // message with only whitespace is left out.
        if delta.trim().is_empty() {
            return Recorded::Nothing;
        }
        let seq = self.push_entry(now_ms, streamed_text_event(kind, delta));
        self.streams
            .insert(content_index, StreamEntry { seq, kind });
        Recorded::Changed
    }

    /// Replace a streamed block with its final content at the end of the stream.
    fn finish_stream_text(
        &mut self,
        content_index: usize,
        kind: StreamKind,
        content: &str,
        now_ms: u64,
    ) -> Recorded {
        let text = content.trim();
        if text.is_empty() {
            return Recorded::Nothing;
        }
        let text = bound_text(text, MAX_HISTORY_TEXT_CHARS).0;
        if let Some(stream) = self.streams.get(&content_index).copied()
            && stream.kind == kind
            && self.index(stream.seq).is_some()
        {
            self.change(stream.seq, |event| set_streamed_text(event, kind, &text));
            return Recorded::Changed;
        }
        let seq = self.push_entry(now_ms, streamed_text_event(kind, &text));
        self.streams
            .insert(content_index, StreamEntry { seq, kind });
        Recorded::Changed
    }

    /// Put a streamed block's final text into the entry that showed it live. Returns whether
    /// the entry existed; the caller pushes a new entry when it did not.
    fn reconcile_stream(
        &mut self,
        content_index: usize,
        kind: StreamKind,
        text: &str,
        redacted: bool,
    ) -> bool {
        let Some(stream) = self.streams.get(&content_index).copied() else {
            return false;
        };
        if stream.kind != kind || self.index(stream.seq).is_none() {
            return false;
        }
        self.change(stream.seq, |event| match (kind, event) {
            (
                StreamKind::Thinking,
                SubagentHistoryEvent::Thinking {
                    text: current,
                    redacted: current_redacted,
                },
            ) => {
                *current = text.to_owned();
                *current_redacted = redacted;
            }
            (StreamKind::Reply, SubagentHistoryEvent::Reply { text: current }) => {
                *current = text.to_owned();
            }
            _ => {}
        });
        true
    }

    /// A message the agent received or wrote. Tool results come with their calls' ends, and the
    /// calls themselves with their starts, so only the text is taken here.
    fn record_message(&mut self, message: &Value, now_ms: u64) -> Recorded {
        let content = message.get("content");
        match message.get("role").and_then(Value::as_str) {
            Some("user") => {
                let text = user_text(content);
                if text.trim().is_empty() {
                    return Recorded::Nothing;
                }
                let text = bound_text(&text, MAX_HISTORY_TEXT_CHARS).0;
                if let Some(index) = self
                    .pending_prompts
                    .iter()
                    .position(|(pending, _)| pending == &text)
                {
                    let (_, seq) = self
                        .pending_prompts
                        .remove(index)
                        .expect("the matching queued prompt exists");
                    if self.index(seq).is_some() {
                        return Recorded::Nothing;
                    }
                }
                self.push(now_ms, SubagentHistoryEvent::Prompt { text });
            }
            Some("assistant") => {
                let blocks = content.and_then(Value::as_array);
                let mut recorded = Recorded::Nothing;
                for (index, block) in blocks.into_iter().flatten().enumerate() {
                    match block.get("type").and_then(Value::as_str) {
                        Some("thinking") => {
                            let text = block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let redacted = block
                                .get("redacted")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            if text.trim().is_empty() && !redacted {
                                continue;
                            }
                            let text = bound_text(text.trim(), MAX_HISTORY_TEXT_CHARS).0;
                            if !self.reconcile_stream(index, StreamKind::Thinking, &text, redacted)
                            {
                                self.push(
                                    now_ms,
                                    SubagentHistoryEvent::Thinking { text, redacted },
                                );
                            }
                            recorded = Recorded::Changed;
                        }
                        Some("text") => {
                            let text = block
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if text.trim().is_empty() {
                                continue;
                            }
                            let text = bound_text(text.trim(), MAX_HISTORY_TEXT_CHARS).0;
                            if !self.reconcile_stream(index, StreamKind::Reply, &text, false) {
                                self.push(now_ms, SubagentHistoryEvent::Reply { text });
                            }
                            recorded = Recorded::Changed;
                        }
                        _ => {}
                    }
                }
                // A provider may answer with a plain string instead of blocks.
                if let Some(text) = content
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                {
                    let text = bound_text(text.trim(), MAX_HISTORY_TEXT_CHARS).0;
                    let streamed = self
                        .streams
                        .iter()
                        .find(|(_, stream)| stream.kind == StreamKind::Reply)
                        .map(|(index, _)| *index);
                    if !streamed.is_some_and(|index| {
                        self.reconcile_stream(index, StreamKind::Reply, &text, false)
                    }) {
                        self.push(now_ms, SubagentHistoryEvent::Reply { text });
                    }
                    recorded = Recorded::Changed;
                }
                // Content indexes start over with the next response.
                self.streams.clear();
                return recorded;
            }
            _ => return Recorded::Nothing,
        }
        Recorded::Changed
    }

    pub(crate) fn record_notice(&mut self, message: impl Into<String>, now_ms: u64) -> u64 {
        self.notice(now_ms, SubagentNoticeLevel::Info, message.into());
        self.revision
    }

    /// Record a message accepted for delivery before the child reaches a turn boundary, so the
    /// conversation shows it as soon as it is queued. The user message that delivers it later
    /// takes the place of this entry instead of adding a second copy.
    pub(crate) fn record_queued_prompt(&mut self, text: &str, now_ms: u64) -> u64 {
        if text.trim().is_empty() {
            return self.revision;
        }
        let text = bound_text(text, MAX_HISTORY_TEXT_CHARS).0;
        let seq = self.push_entry(now_ms, SubagentHistoryEvent::Prompt { text: text.clone() });
        self.pending_prompts.push_back((text, seq));
        self.revision
    }

    fn notice(&mut self, now_ms: u64, level: SubagentNoticeLevel, message: String) {
        self.push(
            now_ms,
            SubagentHistoryEvent::Notice {
                level,
                message: bound_text(&message, MAX_HISTORY_TEXT_CHARS).0,
            },
        );
    }

    fn push(&mut self, at_ms: u64, event: SubagentHistoryEvent) {
        let _ = self.push_entry(at_ms, event);
    }

    fn push_entry(&mut self, at_ms: u64, event: SubagentHistoryEvent) -> u64 {
        self.next_seq += 1;
        self.revision += 1;
        let seq = self.next_seq;
        let entry = SubagentHistoryEntry {
            seq,
            revision: self.revision,
            at_ms,
            turn: self.turn,
            event,
        };
        let size = entry_size(&entry);
        self.entries.push_back(entry);
        self.sizes.push_back(size);
        self.bytes += size;
        self.trim();
        seq
    }

    /// Change the entry `seq` in place, which moves it to the history's new revision.
    fn change(&mut self, seq: u64, change: impl FnOnce(&mut SubagentHistoryEvent)) {
        let Some(index) = self.index(seq) else {
            return;
        };
        self.revision += 1;
        let entry = &mut self.entries[index];
        change(&mut entry.event);
        entry.revision = self.revision;
        let size = entry_size(entry);
        self.bytes = self.bytes - self.sizes[index] + size;
        self.sizes[index] = size;
        self.trim();
    }

    fn index(&self, seq: u64) -> Option<usize> {
        let first = self.entries.front()?.seq;
        let index = usize::try_from(seq.checked_sub(first)?).ok()?;
        (index < self.entries.len()).then_some(index)
    }

    /// Drop the oldest entries until the history is within its bounds. The newest entry stays
    /// whatever its size, so the latest event is never lost.
    fn trim(&mut self) {
        while self.entries.len() > 1
            && (self.entries.len() > MAX_SUBAGENT_HISTORY_ENTRIES || self.bytes > MAX_HISTORY_BYTES)
        {
            self.entries.pop_front();
            self.bytes -= self.sizes.pop_front().unwrap_or_default();
            self.dropped += 1;
        }
    }

    /// The newest entry for the tool call `id`.
    fn tool_seq(&self, id: &str) -> Option<u64> {
        self.entries
            .iter()
            .rev()
            .find(|entry| matches!(&entry.event, SubagentHistoryEvent::Tool(call) if call.id == id))
            .map(|entry| entry.seq)
    }

    /// The newest entry that started the model turn `turn`.
    fn turn_seq(&self, turn: u32) -> Option<u64> {
        self.entries
            .iter()
            .rev()
            .find(|entry| {
                entry.turn == turn && matches!(entry.event, SubagentHistoryEvent::Turn { .. })
            })
            .map(|entry| entry.seq)
    }

    /// The entries that changed after revision `after`, or every entry without one, at most one
    /// page of them.
    pub(crate) fn page(
        &self,
        task_id: &str,
        step: usize,
        after: Option<u64>,
    ) -> SubagentHistoryPage {
        let after = after.unwrap_or(0);
        let mut changed = self
            .entries
            .iter()
            .zip(self.sizes.iter())
            .filter(|(entry, _)| entry.revision > after)
            .collect::<Vec<_>>();
        changed.sort_by_key(|(entry, _)| entry.revision);
        let mut entries = Vec::new();
        let mut bytes = 0;
        let mut more = false;
        for (entry, size) in changed {
            if !entries.is_empty() && bytes + size > MAX_HISTORY_PAGE_BYTES {
                more = true;
                break;
            }
            bytes += size;
            entries.push(entry.clone());
        }
        let revision = if more {
            entries.last().map_or(after, |entry| entry.revision)
        } else {
            self.revision
        };
        SubagentHistoryPage {
            task_id: task_id.to_owned(),
            step,
            revision,
            first_seq: self
                .entries
                .front()
                .map_or(self.next_seq + 1, |entry| entry.seq),
            dropped: self.dropped,
            entries,
            more,
        }
    }
}

/// Mark what a stopped process left running as cut short: a tool call that never ended failed,
/// and a turn that never ended says so.
fn interrupt(event: &mut SubagentHistoryEvent, stopped_at_ms: u64) {
    match event {
        SubagentHistoryEvent::Tool(call) if call.status == SubagentToolStatus::Running => {
            call.status = SubagentToolStatus::Failed;
            call.ended_at_ms = Some(stopped_at_ms);
            let output = call.output.get_or_insert_with(String::new);
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str("[interrupted: the process stopped before this call ended]");
        }
        SubagentHistoryEvent::Turn {
            ended_at_ms: ended @ None,
            error,
            ..
        } => {
            *ended = Some(stopped_at_ms);
            error.get_or_insert_with(|| "interrupted when the process stopped".to_owned());
        }
        _ => {}
    }
}

/// A saved conversation read as a history: each assistant message is a model turn with the
/// reasoning, text and tool calls it holds, each tool result ends its call, and every other
/// message is one the session received.
pub(crate) fn history_from_messages(messages: &[Value]) -> StepHistory {
    let mut history = StepHistory::default();
    let mut turn = 0usize;
    for message in messages {
        let at = message
            .get("timestamp")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        match message.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                turn += 1;
                history.record(&AgentEvent::TurnStart { turn }, at);
                history.record(
                    &AgentEvent::MessageEnd {
                        message: message.clone(),
                    },
                    at,
                );
                let calls = message
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
                    .collect::<Vec<_>>();
                for call in &calls {
                    history.record(
                        &AgentEvent::ToolCallStart {
                            id: string_field(call, "id"),
                            name: string_field(call, "name"),
                            input: call.get("arguments").cloned().unwrap_or(Value::Null),
                            arguments_error: None,
                        },
                        at,
                    );
                }
                let usage = message.get("usage");
                let tokens = |key: &str| {
                    usage
                        .and_then(|usage| usage.get(key))
                        .and_then(Value::as_u64)
                        .unwrap_or_default()
                };
                let duration = message
                    .get("durationMs")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                history.record(
                    &AgentEvent::TurnEnd {
                        turn,
                        tool_calls: calls.len(),
                        usage: usage.map(|_| crate::runtime::ProviderUsage {
                            input_tokens: tokens("input"),
                            output_tokens: tokens("output"),
                            ..Default::default()
                        }),
                        stop_reason: message
                            .get("stopReason")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        response_id: None,
                        error_message: message
                            .get("errorMessage")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        message: None,
                        tool_results: Vec::new(),
                    },
                    at.saturating_add(duration),
                );
            }
            Some("toolResult") => {
                history.record(
                    &AgentEvent::ToolCallEnd {
                        id: string_field(message, "toolCallId"),
                        name: string_field(message, "toolName"),
                        content: user_text(message.get("content")),
                        is_error: message
                            .get("isError")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        details: message.get("details").cloned(),
                        duration_ms: message.get("durationMs").and_then(Value::as_u64),
                    },
                    at,
                );
            }
            _ => {
                history.record(
                    &AgentEvent::MessageEnd {
                        message: message.clone(),
                    },
                    at,
                );
            }
        }
    }
    history
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// A streamed assistant block as a history entry.
fn streamed_text_event(kind: StreamKind, text: &str) -> SubagentHistoryEvent {
    match kind {
        StreamKind::Thinking => SubagentHistoryEvent::Thinking {
            text: bound_text(text, MAX_HISTORY_TEXT_CHARS).0,
            redacted: false,
        },
        StreamKind::Reply => SubagentHistoryEvent::Reply {
            text: bound_text(text, MAX_HISTORY_TEXT_CHARS).0,
        },
    }
}

fn append_streamed_text(event: &mut SubagentHistoryEvent, kind: StreamKind, delta: &str) {
    let text = match (kind, event) {
        (StreamKind::Thinking, SubagentHistoryEvent::Thinking { text, .. }) => text,
        (StreamKind::Reply, SubagentHistoryEvent::Reply { text }) => text,
        _ => return,
    };
    text.push_str(delta);
    if text.len() > MAX_HISTORY_TEXT_CHARS {
        *text = bound_text(text, MAX_HISTORY_TEXT_CHARS).0;
    }
}

fn set_streamed_text(event: &mut SubagentHistoryEvent, kind: StreamKind, text: &str) {
    match (kind, event) {
        (StreamKind::Thinking, SubagentHistoryEvent::Thinking { text: current, .. }) => {
            *current = text.to_owned();
        }
        (StreamKind::Reply, SubagentHistoryEvent::Reply { text: current }) => {
            *current = text.to_owned();
        }
        _ => {}
    }
}

fn compaction_reason(reason: crate::runtime::CompactionReason) -> &'static str {
    match reason {
        crate::runtime::CompactionReason::Manual => "requested",
        crate::runtime::CompactionReason::Threshold => "the context grew past its threshold",
        crate::runtime::CompactionReason::Overflow => "the context overflowed",
    }
}

/// The text of a user message: a plain string, or its text blocks with a mark for each image.
fn user_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| match block.get("type").and_then(Value::as_str) {
                Some("text") => block.get("text").and_then(Value::as_str).map(str::to_owned),
                Some("image") => Some("[image]".to_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// `text` within `limit` characters: its beginning and its end with a note of what was left out
/// between them, and whether anything was.
pub(crate) fn bound_text(text: &str, limit: usize) -> (String, bool) {
    let count = text.chars().count();
    if count <= limit {
        return (text.to_owned(), false);
    }
    let head = limit * 2 / 3;
    let tail = limit - head;
    let start = text.chars().take(head).collect::<String>();
    let end = text.chars().skip(count - tail).collect::<String>();
    (
        format!(
            "{start}\n… {} characters left out …\n{end}",
            count - head - tail
        ),
        true,
    )
}

/// Append `delta` to a running output and keep its last `limit` characters, starting at a line
/// where one is near. Returns whether anything was cut.
fn append_tail(output: &mut String, delta: &str, limit: usize) -> bool {
    output.push_str(delta);
    let count = output.chars().count();
    if count <= limit {
        return false;
    }
    let mut cut = output
        .char_indices()
        .nth(count - limit)
        .map_or(output.len(), |(index, _)| index);
    // Start at the next line when it is close, so the kept output does not open mid-line.
    if let Some(newline) = output[cut..].find('\n').filter(|offset| *offset < 200) {
        cut += newline + 1;
    }
    output.drain(..cut);
    true
}

/// A tool call's input or details within the history's bounds.
fn bound_value(value: &Value, depth: usize) -> Value {
    if depth >= MAX_HISTORY_VALUE_DEPTH {
        return Value::String("…".to_owned());
    }
    match value {
        Value::String(text) => Value::String(bound_text(text, MAX_HISTORY_VALUE_CHARS).0),
        Value::Array(items) => {
            let mut kept = items
                .iter()
                .take(MAX_HISTORY_VALUE_ITEMS)
                .map(|item| bound_value(item, depth + 1))
                .collect::<Vec<_>>();
            if items.len() > MAX_HISTORY_VALUE_ITEMS {
                kept.push(Value::String(format!(
                    "… {} more items",
                    items.len() - MAX_HISTORY_VALUE_ITEMS
                )));
            }
            Value::Array(kept)
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .take(MAX_HISTORY_VALUE_ITEMS)
                .map(|(key, item)| (key.clone(), bound_value(item, depth + 1)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// About how many bytes an entry takes, as it serializes. It counts the text it carries, which is
/// nearly all of an entry, so bounding it bounds the history without serializing each change.
fn entry_size(entry: &SubagentHistoryEntry) -> usize {
    const OVERHEAD: usize = 64;
    OVERHEAD
        + match &entry.event {
            SubagentHistoryEvent::Prompt { text }
            | SubagentHistoryEvent::Thinking { text, .. }
            | SubagentHistoryEvent::Reply { text } => text.len(),
            SubagentHistoryEvent::Turn {
                stop_reason, error, ..
            } => stop_reason.as_deref().map_or(0, str::len) + error.as_deref().map_or(0, str::len),
            SubagentHistoryEvent::Tool(call) => {
                call.id.len()
                    + call.name.len()
                    + value_size(&call.input)
                    + call.output.as_deref().map_or(0, str::len)
                    + call.details.as_ref().map_or(0, value_size)
            }
            SubagentHistoryEvent::Retry { error, .. } => error.len(),
            SubagentHistoryEvent::Notice { message, .. } => message.len(),
        }
}

fn value_size(value: &Value) -> usize {
    match value {
        Value::String(text) => text.len() + 2,
        Value::Array(items) => 2 + items.iter().map(value_size).sum::<usize>() + items.len(),
        Value::Object(map) => {
            2 + map
                .iter()
                .map(|(key, item)| key.len() + 4 + value_size(item))
                .sum::<usize>()
        }
        _ => 8,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tool_start(id: &str, name: &str, input: Value) -> AgentEvent {
        AgentEvent::ToolCallStart {
            id: id.to_owned(),
            name: name.to_owned(),
            input,
            arguments_error: None,
        }
    }

    fn tool_end(id: &str, content: &str, is_error: bool) -> AgentEvent {
        AgentEvent::ToolCallEnd {
            id: id.to_owned(),
            name: "bash".to_owned(),
            content: content.to_owned(),
            is_error,
            details: None,
            duration_ms: Some(42),
        }
    }

    #[test]
    fn records_turns_messages_and_tool_calls_in_order() {
        let mut history = StepHistory::default();
        history.record(
            &AgentEvent::MessageEnd {
                message: json!({ "role": "user", "content": "Find the bug" }),
            },
            1,
        );
        history.record(&AgentEvent::TurnStart { turn: 1 }, 2);
        history.record(
            &AgentEvent::MessageEnd {
                message: json!({
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "Read the file first." },
                        { "type": "text", "text": "Let me look." },
                        { "type": "toolCall", "id": "call-1", "name": "bash", "arguments": {} },
                    ],
                }),
            },
            3,
        );
        history.record(&tool_start("call-1", "bash", json!({ "command": "ls" })), 4);
        history.record(&tool_end("call-1", "src\nCargo.toml", false), 5);
        history.record(
            &AgentEvent::TurnEnd {
                turn: 1,
                tool_calls: 1,
                usage: None,
                stop_reason: Some("toolUse".to_owned()),
                response_id: None,
                error_message: None,
                message: None,
                tool_results: Vec::new(),
            },
            6,
        );

        let page = history.page("run", 0, None);
        let entries = page
            .entries
            .iter()
            .map(|entry| &entry.event)
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 5);
        assert!(
            matches!(entries[0], SubagentHistoryEvent::Prompt { text } if text == "Find the bug")
        );
        // The turn entry changed when the turn ended, so it comes last by revision.
        assert!(
            matches!(entries[1], SubagentHistoryEvent::Thinking { text, .. } if text == "Read the file first.")
        );
        assert!(matches!(
            entries[2],
            SubagentHistoryEvent::Reply { text } if text == "Let me look."
        ));
        let SubagentHistoryEvent::Tool(call) = entries[3] else {
            panic!("expected the tool call, got {:?}", entries[3]);
        };
        assert_eq!(call.status, SubagentToolStatus::Completed);
        assert_eq!(call.output.as_deref(), Some("src\nCargo.toml"));
        assert_eq!(call.duration_ms, Some(42));
        assert!(matches!(
            entries[4],
            SubagentHistoryEvent::Turn { ended_at_ms: Some(6), stop_reason: Some(reason), .. }
                if reason == "toolUse"
        ));
        assert_eq!(page.first_seq, 1);
        assert!(!page.more);
    }

    #[test]
    fn streamed_thinking_and_replies_update_their_entries_in_place() {
        let mut history = StepHistory::default();
        history.record(&AgentEvent::TurnStart { turn: 1 }, 10);
        history.record(
            &AgentEvent::AssistantStream {
                event: AssistantStreamEvent::Start,
            },
            11,
        );
        assert_eq!(
            history.record(
                &AgentEvent::AssistantStream {
                    event: AssistantStreamEvent::ThinkingDelta {
                        content_index: 0,
                        delta: "Check the ".to_owned(),
                    },
                },
                12,
            ),
            Recorded::Changed,
            "the first delta opens the thinking entry"
        );
        assert_eq!(
            history.record(
                &AgentEvent::AssistantStream {
                    event: AssistantStreamEvent::ThinkingDelta {
                        content_index: 0,
                        delta: "logs.".to_owned(),
                    },
                },
                13,
            ),
            Recorded::Quiet,
            "later deltas update at the slower publish pace"
        );
        history.record(
            &AgentEvent::AssistantStream {
                event: AssistantStreamEvent::ThinkingEnd {
                    content_index: 0,
                    content: "Check the logs.".to_owned(),
                },
            },
            14,
        );
        history.record(
            &AgentEvent::AssistantStream {
                event: AssistantStreamEvent::TextDelta {
                    content_index: 1,
                    delta: "Running it.".to_owned(),
                },
            },
            15,
        );

        // The page already has the reasoning and the reply while the message is still open.
        let live = history.page("run", 0, None);
        let events = live
            .entries
            .iter()
            .map(|entry| &entry.event)
            .collect::<Vec<_>>();
        assert!(matches!(
            events.iter().find(|event| matches!(event, SubagentHistoryEvent::Thinking { .. })),
            Some(SubagentHistoryEvent::Thinking { text, .. }) if text == "Check the logs."
        ));
        assert!(matches!(
            events.iter().find(|event| matches!(event, SubagentHistoryEvent::Reply { .. })),
            Some(SubagentHistoryEvent::Reply { text }) if text == "Running it."
        ));
        let seqs = live
            .entries
            .iter()
            .map(|entry| entry.seq)
            .collect::<Vec<_>>();

        // The finished message fills in the same entries instead of duplicating them.
        history.record(
            &AgentEvent::MessageEnd {
                message: json!({
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "Check the logs." },
                        { "type": "text", "text": "Running it." },
                        { "type": "toolCall", "id": "call-1", "name": "bash", "arguments": {} },
                    ],
                }),
            },
            16,
        );
        let page = history.page("run", 0, None);
        assert_eq!(
            page.entries
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            seqs,
            "the final message reuses the streamed entries"
        );
        assert!(page.entries.iter().any(|entry| {
            matches!(&entry.event, SubagentHistoryEvent::Thinking { text, .. } if text == "Check the logs.")
        }));
        assert!(page.entries.iter().any(|entry| {
            matches!(&entry.event, SubagentHistoryEvent::Reply { text } if text == "Running it.")
        }));

        // A plain-string final message also reuses a streamed reply.
        history.record(
            &AgentEvent::AssistantStream {
                event: AssistantStreamEvent::Start,
            },
            20,
        );
        history.record(
            &AgentEvent::AssistantStream {
                event: AssistantStreamEvent::TextDelta {
                    content_index: 0,
                    delta: "Hi".to_owned(),
                },
            },
            21,
        );
        history.record(
            &AgentEvent::MessageEnd {
                message: json!({ "role": "assistant", "content": "Hi" }),
            },
            22,
        );
        let replies = history
            .page("run", 0, None)
            .entries
            .iter()
            .filter(|entry| matches!(&entry.event, SubagentHistoryEvent::Reply { text } if text == "Hi"))
            .count();
        assert_eq!(
            replies, 1,
            "the plain final message did not duplicate the reply"
        );
    }

    #[test]
    fn a_queued_prompt_shows_immediately_and_is_not_duplicated_when_delivered() {
        let mut history = StepHistory::default();
        history.record_queued_prompt("also check the lexer", 10);
        let page = history.page("run", 0, None);
        assert_eq!(page.entries.len(), 1);
        assert!(matches!(
            &page.entries[0].event,
            SubagentHistoryEvent::Prompt { text } if text == "also check the lexer"
        ));

        history.record(
            &AgentEvent::MessageEnd {
                message: json!({ "role": "user", "content": "also check the lexer" }),
            },
            20,
        );
        let page = history.page("run", 0, None);
        assert_eq!(
            page.entries.len(),
            1,
            "the delivered message replaced the queued one"
        );
        assert!(matches!(
            &page.entries[0].event,
            SubagentHistoryEvent::Prompt { text } if text == "also check the lexer"
        ));
    }

    #[test]
    fn the_oldest_entries_go_first_and_the_page_says_where_the_history_starts() {
        let mut history = StepHistory::default();
        for index in 0..MAX_SUBAGENT_HISTORY_ENTRIES + 5 {
            history.record(
                &AgentEvent::Warning {
                    message: format!("note {index}"),
                },
                index as u64,
            );
        }
        let page = history.page("run", 0, None);
        assert_eq!(page.dropped, 5);
        assert_eq!(page.first_seq, 6);
        let total = page.entries.len()
            + if page.more {
                // The rest arrives with the next page.
                history.page("run", 0, Some(page.revision)).entries.len()
            } else {
                0
            };
        assert_eq!(total, MAX_SUBAGENT_HISTORY_ENTRIES);
    }

    #[test]
    fn a_large_history_comes_in_pages_that_continue_from_each_other() {
        let mut history = StepHistory::default();
        let big = "y".repeat(MAX_HISTORY_TEXT_CHARS);
        for _ in 0..40 {
            history.record(
                &AgentEvent::MessageEnd {
                    message: json!({ "role": "assistant", "content": [{ "type": "text", "text": big }] }),
                },
                1,
            );
        }
        let mut seen = Vec::new();
        let mut after = None;
        loop {
            let page = history.page("run", 0, after);
            assert!(!page.entries.is_empty() || !page.more);
            seen.extend(page.entries.iter().map(|entry| entry.seq));
            after = Some(page.revision);
            if !page.more {
                break;
            }
        }
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 40);
    }

    #[test]
    fn long_texts_keep_their_beginning_and_end() {
        let text = format!("{}{}", "a".repeat(20_000), "end");
        let mut history = StepHistory::default();
        history.record(
            &AgentEvent::MessageEnd {
                message: json!({ "role": "user", "content": text }),
            },
            1,
        );
        let page = history.page("run", 0, None);
        let SubagentHistoryEvent::Prompt { text } = &page.entries[0].event else {
            panic!("expected the prompt");
        };
        assert!(text.starts_with("aaa"));
        assert!(text.ends_with("end"));
        assert!(text.len() < 20_003);

        let mut history = StepHistory::default();
        history.record(&tool_start("a", "bash", json!({})), 1);
        history.record(
            &AgentEvent::ToolCallOutput {
                id: "a".to_owned(),
                delta: format!("{}\nlast line", "z".repeat(20_000)),
                truncated: false,
            },
            2,
        );
        let page = history.page("run", 0, None);
        let SubagentHistoryEvent::Tool(call) = &page.entries[0].event else {
            panic!("expected the tool call");
        };
        let output = call.output.as_deref().expect("the running output");
        assert!(output.ends_with("last line"));
        assert!(call.output_truncated);
        assert!(output.len() < 20_010);
    }

    #[test]
    fn a_tool_input_keeps_its_shape_within_bounds() {
        let content = "c".repeat(20_000);
        let input = json!({
            "path": "src/main.rs",
            "edits": (0..150).map(|index| json!({ "old": index })).collect::<Vec<_>>(),
            "content": content,
        });
        let mut history = StepHistory::default();
        history.record(&tool_start("call", "write", input), 1);
        let page = history.page("run", 0, None);
        let SubagentHistoryEvent::Tool(call) = &page.entries[0].event else {
            panic!("expected the tool call");
        };
        assert_eq!(call.input["path"], "src/main.rs");
        let edits = call.input["edits"]
            .as_array()
            .expect("the edits keep their shape");
        assert!(edits.len() < 150, "the list is bounded");
        assert_eq!(edits.first(), Some(&json!({ "old": 0 })));
        let bounded_content = call.input["content"]
            .as_str()
            .expect("the content keeps its shape");
        assert!(bounded_content.len() < 20_000, "the text is bounded");
    }

    #[test]
    fn a_saved_conversation_reads_as_a_history() {
        let messages = [
            json!({"role": "user", "content": "Fix the build", "timestamp": 10}),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "Check the logs."},
                    {"type": "text", "text": "Running it."},
                    {"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "make"}},
                ],
                "usage": {"input": 100, "output": 20},
                "stopReason": "toolUse",
                "timestamp": 20,
                "durationMs": 3_000,
            }),
            json!({
                "role": "toolResult",
                "toolCallId": "c1",
                "toolName": "bash",
                "content": [{"type": "text", "text": "ok"}],
                "isError": false,
                "timestamp": 3_100,
                "durationMs": 80,
            }),
            json!({
                "role": "assistant",
                "content": [{"type": "text", "text": "Fixed."}],
                "usage": {"input": 130, "output": 5},
                "stopReason": "stop",
                "timestamp": 3_200,
            }),
        ];
        let history = history_from_messages(&messages);
        let page = history.page("run", 0, None);
        let events = page
            .entries
            .iter()
            .map(|entry| &entry.event)
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 7);
        assert!(
            matches!(events[0], SubagentHistoryEvent::Prompt { text } if text == "Fix the build")
        );
        assert!(
            matches!(events[1], SubagentHistoryEvent::Thinking { text, .. } if text == "Check the logs.")
        );
        assert!(matches!(events[2], SubagentHistoryEvent::Reply { text } if text == "Running it."));
        // The turn entry moved to the revision where the turn ended.
        assert!(matches!(
            events[3],
            SubagentHistoryEvent::Turn {
                tokens: 120,
                ended_at_ms: Some(3020),
                stop_reason: Some(reason),
                ..
            } if reason == "toolUse"
        ));
        let SubagentHistoryEvent::Tool(call) = events[4] else {
            panic!("expected the tool call");
        };
        assert_eq!(call.name, "bash");
        assert_eq!(call.status, SubagentToolStatus::Completed);
        assert_eq!(call.output.as_deref(), Some("ok"));
        assert!(matches!(events[5], SubagentHistoryEvent::Reply { text } if text == "Fixed."));
        assert!(matches!(
            events[6],
            SubagentHistoryEvent::Turn {
                tokens: 135,
                ended_at_ms: Some(3200),
                ..
            }
        ));
    }

    #[test]
    fn a_restored_history_marks_what_was_left_running() {
        let mut live = StepHistory::default();
        live.record(&AgentEvent::TurnStart { turn: 1 }, 1);
        live.record(&tool_start("a", "bash", json!({})), 2);
        let restored = StepHistory::restore(live.entries(), Some(50));
        let entries = restored.entries();
        assert_eq!(entries.len(), 3);
        assert!(matches!(
            &entries[0].event,
            SubagentHistoryEvent::Turn {
                ended_at_ms: Some(50),
                error: Some(_),
                ..
            }
        ));
        let SubagentHistoryEvent::Tool(call) = &entries[1].event else {
            panic!("expected the call");
        };
        assert_eq!(call.status, SubagentToolStatus::Failed);
        assert!(matches!(
            &entries[2].event,
            SubagentHistoryEvent::Notice {
                level: SubagentNoticeLevel::Warning,
                ..
            }
        ));
        // A history restored whole keeps its places and starts over in revisions.
        assert_eq!(
            entries.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(restored.revision(), 3);
        let finished = StepHistory::restore(live.entries(), None);
        assert_eq!(
            finished.entries().len(),
            2,
            "a finished run gains no notice"
        );
    }

    #[test]
    fn entries_serialize_with_their_kind() {
        let entry = SubagentHistoryEntry {
            seq: 3,
            revision: 7,
            at_ms: 9,
            turn: 2,
            event: SubagentHistoryEvent::Tool(SubagentToolCall {
                id: "c".to_owned(),
                name: "read".to_owned(),
                input: json!({ "path": "a" }),
                status: SubagentToolStatus::Failed,
                output: Some("missing".to_owned()),
                output_truncated: false,
                details: None,
                ended_at_ms: Some(10),
                duration_ms: Some(1),
            }),
        };
        let value = serde_json::to_value(&entry).unwrap();
        assert_eq!(value["kind"], "tool");
        assert_eq!(value["status"], "failed");
        assert_eq!(value["atMs"], 9);
        assert_eq!(value["endedAtMs"], 10);

        let turn = SubagentHistoryEntry {
            seq: 1,
            revision: 1,
            at_ms: 1,
            turn: 1,
            event: SubagentHistoryEvent::Turn {
                ended_at_ms: None,
                tokens: 5,
                stop_reason: None,
                error: None,
            },
        };
        let value = serde_json::to_value(&turn).unwrap();
        assert_eq!(value["kind"], "turn");
    }
}
