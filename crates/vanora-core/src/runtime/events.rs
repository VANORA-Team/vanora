//! Agent lifecycle events, provider usage records, and their plugin
//! notification payloads.

use super::*;

/// Token counts reported by a provider for one model response.
/// `input_tokens` excludes the separately reported cache counts; `total_tokens`
/// includes input, output, cache-read, and cache-write tokens.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct ProviderUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Missing counters are kept distinct from explicitly reported zeroes across replay.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_read_unreported: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_write_unreported: bool,
    /// Estimated cost calculated from the selected model's catalog rates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<ProviderUsageCost>,
    /// One-hour cache writes, which are included in `cache_write_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_tokens: Option<u64>,
    /// Reasoning tokens, which are included in `output_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    pub total_tokens: u64,
}

impl ProviderUsage {
    /// Goal budgets charge input processed or written to cache and generated output.
    pub(crate) fn goal_tokens(&self) -> u64 {
        if self.total_tokens > 0 {
            self.total_tokens.saturating_sub(self.cache_read_tokens)
        } else {
            self.input_tokens
                .saturating_add(self.cache_write_tokens)
                .saturating_add(self.output_tokens)
        }
    }
}

/// Provider-neutral incremental events for one assistant response stream.
/// These delimit a provider response, not an agent turn; `AgentEvent::TurnEnd`
/// remains the lifecycle event after any tool execution and follow-up calls.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantStreamEvent {
    Start,
    /// An absolute UTC cutoff from the hosted clock, available before any text.
    ReasoningDeadline {
        deadline_ms: u64,
    },
    TextStart {
        content_index: usize,
    },
    TextDelta {
        content_index: usize,
        delta: String,
    },
    TextEnd {
        content_index: usize,
        content: String,
    },
    ThinkingStart {
        content_index: usize,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
    },
    ThinkingEnd {
        content_index: usize,
        content: String,
    },
    ToolCallStart {
        content_index: usize,
        id: String,
        name: String,
        arguments: String,
    },
    ToolCallDelta {
        content_index: usize,
        delta: String,
    },
    ToolCallEnd {
        content_index: usize,
        id: String,
        name: String,
        arguments: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments_error: Option<String>,
    },
    Done {
        stop_reason: Option<String>,
        usage: Option<ProviderUsage>,
    },
    Error {
        reason: String,
        message: String,
    },
}

/// Per-response cost in USD, with the same buckets used by Pi's usage model.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderUsageCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_from_provider: Option<bool>,
}

/// Structured lifecycle and output events emitted by the headless agent runtime.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum AgentEvent {
    AgentStart,
    Warning {
        message: String,
    },
    TurnStart {
        turn: usize,
    },
    MessageStart {
        message: Value,
    },
    MessageEnd {
        message: Value,
    },
    TextDelta {
        text: String,
    },
    AssistantStream {
        event: AssistantStreamEvent,
    },
    ToolCallStart {
        id: String,
        name: String,
        input: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments_error: Option<String>,
    },
    /// Read-only edit preview emitted after authorization and before the file write.
    ToolCallPreview {
        id: String,
        details: Value,
    },
    /// A bounded chunk of incremental output from a shell command.
    ToolCallOutput {
        id: String,
        delta: String,
        /// True when older bytes were omitted from this update to enforce limits.
        #[serde(default)]
        truncated: bool,
    },
    ToolCallEnd {
        id: String,
        name: String,
        content: String,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    /// How much of the account's plan quota is left, after a response from a provider that
    /// reports it. Providers billed per token send none; frontends then show the cost.
    PlanQuota {
        quota: crate::runtime::PlanQuota,
    },
    /// How full the context is while a run works: the tokens of the request a turn sends,
    /// estimated the way the session's context usage is, and again at most every few seconds
    /// with the response streamed into it since. The session's own context usage replaces it
    /// once the run ends.
    ContextUsage {
        tokens: u64,
        context_window: u64,
    },
    /// The durable session goal or TODO state changed during tool execution.
    /// Frontends can update state panels before the current agent turn ends.
    GoalTodoStateChanged {
        goal: GoalState,
        todos: TodoState,
    },
    /// The session display name changed.
    SessionInfoChanged {
        name: Option<String>,
    },
    /// A queued model switch was applied at a turn boundary.
    SessionModelChanged {
        model: Value,
    },
    /// A queued thinking selection was applied at a turn boundary.
    SessionThinkingLevelChanged {
        level: String,
    },
    /// Queued automatic settings toggles were applied at a turn boundary.
    SessionSettingsChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_compaction_enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_retry_enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ultracode_enabled: Option<bool>,
    },
    CompactionStart {
        reason: CompactionReason,
    },
    CompactionEnd {
        reason: CompactionReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<ManualCompactionResult>,
        aborted: bool,
        will_retry: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
    },
    TurnEnd {
        turn: usize,
        tool_calls: usize,
        usage: Option<ProviderUsage>,
        stop_reason: Option<String>,
        response_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Value>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_results: Vec<Value>,
    },
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    AutoRetryEnd {
        success: bool,
        attempt: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        final_error: Option<String>,
    },
    AgentError {
        message: String,
    },
    AgentCancelled,
    AgentEnd,
    /// This prompt invocation has no further automatic continuation.
    AgentSettled {
        aborted: bool,
    },
}

/// Why the agent is compacting its current conversation context.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    Manual,
    Threshold,
    Overflow,
}

/// Result returned after a manual headless context compaction.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualCompactionResult {
    /// Text summary for local compaction. Provider-native opaque checkpoints
    /// do not expose a textual summary and return `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Estimated context size immediately before compaction.
    pub tokens_before: u64,
    /// Estimated projected context size after the checkpoint is stored.
    pub estimated_tokens_after: u64,
    /// First retained session entry, when the compaction keeps a message tail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_kept_entry_id: Option<String>,
    /// Number of prior conversation messages retained outside the summary.
    pub retained_messages: usize,
    /// Usage reported by the summary or provider-native compaction call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProviderUsage>,
}

pub(crate) fn plugin_event_name(event: &AgentEvent) -> Option<plugins::PluginEventName> {
    use plugins::PluginEventName as Event;
    Some(match event {
        AgentEvent::AgentStart => Event::AgentStart,
        AgentEvent::AgentEnd => Event::AgentEnd,
        AgentEvent::AgentSettled { .. } => Event::AgentSettled,
        AgentEvent::TurnStart { .. } => Event::TurnStart,
        AgentEvent::TurnEnd { .. } => Event::TurnEnd,
        AgentEvent::MessageStart { .. } => Event::MessageStart,
        AgentEvent::TextDelta { .. } => Event::MessageUpdate,
        AgentEvent::MessageEnd { .. } => Event::MessageEnd,
        AgentEvent::ToolCallStart { .. } => Event::ToolExecutionStart,
        AgentEvent::ToolCallOutput { .. } => Event::ToolExecutionUpdate,
        AgentEvent::ToolCallEnd { .. } => Event::ToolExecutionEnd,
        _ => return None,
    })
}

/// Build the notification only when a plugin subscribed to its event.
pub(crate) fn subscribed_plugin_notification(
    plugins: &plugins::PluginManager,
    event: &AgentEvent,
) -> Option<(plugins::PluginEventName, Value)> {
    if !plugins.subscribes(plugin_event_name(event)?) {
        return None;
    }
    plugin_notification(event)
}

pub(crate) fn plugin_notification(event: &AgentEvent) -> Option<(plugins::PluginEventName, Value)> {
    use plugins::PluginEventName as Event;
    Some(match event {
        AgentEvent::AgentStart => (Event::AgentStart, serde_json::json!({})),
        AgentEvent::AgentEnd => (Event::AgentEnd, serde_json::json!({})),
        AgentEvent::AgentSettled { aborted } => (
            Event::AgentSettled,
            serde_json::json!({ "aborted": aborted }),
        ),
        AgentEvent::TurnStart { turn } => (Event::TurnStart, serde_json::json!({ "turn": turn })),
        AgentEvent::TurnEnd {
            turn,
            tool_calls,
            stop_reason,
            usage,
            ..
        } => (
            Event::TurnEnd,
            serde_json::json!({
                "turn": turn,
                "toolCalls": tool_calls,
                "stopReason": stop_reason,
                "usage": usage,
            }),
        ),
        AgentEvent::MessageStart { message } => (
            Event::MessageStart,
            serde_json::json!({ "message": message }),
        ),
        AgentEvent::TextDelta { text } => {
            (Event::MessageUpdate, serde_json::json!({ "delta": text }))
        }
        AgentEvent::MessageEnd { message } => {
            (Event::MessageEnd, serde_json::json!({ "message": message }))
        }
        AgentEvent::ToolCallStart {
            id, name, input, ..
        } => (
            Event::ToolExecutionStart,
            serde_json::json!({
                "toolCallId": id,
                "toolName": name,
                "input": input,
            }),
        ),
        AgentEvent::ToolCallOutput {
            id,
            delta,
            truncated,
        } => (
            Event::ToolExecutionUpdate,
            serde_json::json!({
                "toolCallId": id,
                "delta": delta,
                "truncated": truncated,
            }),
        ),
        AgentEvent::ToolCallEnd {
            id,
            name,
            content,
            is_error,
            details,
            duration_ms,
        } => (
            Event::ToolExecutionEnd,
            serde_json::json!({
                "toolCallId": id,
                "toolName": name,
                "content": content,
                "isError": is_error,
                "details": details,
                "durationMs": duration_ms,
            }),
        ),
        _ => return None,
    })
}

#[cfg(test)]
mod plugin_notification_tests {
    use super::*;

    #[test]
    fn maps_message_and_tool_execution_events() {
        let (name, payload) = plugin_notification(&AgentEvent::MessageStart {
            message: serde_json::json!({"role": "assistant"}),
        })
        .unwrap();
        assert_eq!(name, plugins::PluginEventName::MessageStart);
        assert_eq!(payload["message"]["role"], "assistant");

        let (name, payload) = plugin_notification(&AgentEvent::TextDelta {
            text: "hi".to_owned(),
        })
        .unwrap();
        assert_eq!(name, plugins::PluginEventName::MessageUpdate);
        assert_eq!(payload["delta"], "hi");

        let (name, payload) = plugin_notification(&AgentEvent::MessageEnd {
            message: serde_json::json!({"role": "assistant", "content": "done"}),
        })
        .unwrap();
        assert_eq!(name, plugins::PluginEventName::MessageEnd);
        assert_eq!(payload["message"]["content"], "done");

        let (name, payload) = plugin_notification(&AgentEvent::ToolCallStart {
            id: "call-1".to_owned(),
            name: "read".to_owned(),
            input: serde_json::json!({"path": "a"}),
            arguments_error: None,
        })
        .unwrap();
        assert_eq!(name, plugins::PluginEventName::ToolExecutionStart);
        assert_eq!(payload["toolCallId"], "call-1");
        assert_eq!(payload["toolName"], "read");

        let (name, payload) = plugin_notification(&AgentEvent::ToolCallOutput {
            id: "call-1".to_owned(),
            delta: "out".to_owned(),
            truncated: false,
        })
        .unwrap();
        assert_eq!(name, plugins::PluginEventName::ToolExecutionUpdate);
        assert_eq!(payload["delta"], "out");

        let (name, payload) = plugin_notification(&AgentEvent::ToolCallEnd {
            id: "call-1".to_owned(),
            name: "read".to_owned(),
            content: "done".to_owned(),
            is_error: false,
            details: None,
            duration_ms: Some(3),
        })
        .unwrap();
        assert_eq!(name, plugins::PluginEventName::ToolExecutionEnd);
        assert_eq!(payload["content"], "done");
        assert_eq!(payload["durationMs"], 3);
    }
}
