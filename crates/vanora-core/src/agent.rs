//! Headless agent loop shared by every frontend.

pub(crate) mod branch_summary;
mod compaction;
#[cfg(all(test, unix))]
mod computer_use_context_tests;

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use std::{
    path::Path,
    sync::{OnceLock, atomic::Ordering},
};

use regex::Regex;

use anyhow::{Context, Result};
use futures_util::{StreamExt, stream::FuturesUnordered};
use serde_json::Value;

use crate::codemode::{CodeModeStore, StoreWrites};
use crate::workflow::WorkflowRegistry;
use crate::{
    AgentEvent, AgentQueueHandle, AssistantStreamEvent, CancellationToken, CodeModeMode, GoalState,
    InteractionClient, PendingSwitchHandle, ProviderRequestOptions, ProviderResponse,
    ProviderUsage, RetryControlHandle, SubagentConfig, TodoState, ToolCommandExecutor,
    ToolExecutionMode, ToolWorkspace,
    mcp::McpClientManager,
    model::{
        Completion, Message, PiAssistantContent, PiInputContent, PiTextContent,
        PiToolResultMessage, ToolCall, ToolSpec, UserInput, pending_pi_assistant_event_value,
    },
    permissions::{AutoReviewer, SessionPermissions},
    plugins::{PluginActions, PluginManager},
    provider::{MidConvoUpdate, ProviderClient, pi_tool_definition},
    subagent_runtime::BackgroundSubagentManager,
    tools,
};

/// The default system prompt before its sentence about the shell.
const SYSTEM_PROMPT_BEFORE_SHELL: &str = concat!(
    "You are Vanora, a coding agent. Inspect the working tree, make targeted changes, ",
    "and run focused checks before reporting the result. Relative paths resolve from the working directory.",
);

/// The default system prompt after its sentence about the shell.
const SYSTEM_PROMPT_AFTER_SHELL: &str = concat!(
    "Track the user's outstanding requests across turns. Respect permission decisions ",
    "and do not retry a denied side effect through another tool.",
);

pub(crate) fn model_system_prompt(base: &str, visible_tools: &[ToolSpec]) -> String {
    let has = |name| visible_tools.iter().any(|tool| tool.name == name);
    let delegation = has("agent") || has("workflow") || has("list_agents");
    let mut prompt = if delegation {
        base.to_owned()
    } else {
        crate::subagents::strip_subagent_catalog(base)
    };
    if base.starts_with(default_system_prompt()) {
        for (show, instruction) in [
            (
                has("tool_search"),
                "Call tools directly when they are in the current tool list. If a capability you need is missing, use tool_search by exact name or action before using a generic workaround.",
            ),
            (
                has("write_stdin"),
                "Use write_stdin with the bash session ID to collect output, send input, or stop the command.",
            ),
            (
                has("bash") || has("agent") || has("workflow"),
                tools::BACKGROUND_COMPLETION_GUIDANCE,
            ),
            (
                has("ask"),
                "If part of the task needs a decision or clarification from the user, call ask before ending the turn to wait for a reply. Keep working on independent steps while waiting. Set blocking to true only when all meaningful work needs the answer.",
            ),
            (
                has("goal"),
                "Create a goal only when the user explicitly requests one. Track its objective and verification until it is complete.",
            ),
            (
                has("todo"),
                "Use todo when a checklist helps track concrete steps. Submit the full updated checklist and keep at most one item in progress.",
            ),
            (
                has("agent") || has("workflow"),
                "For substantial work, match each delegated task to its role: explorer for read-only investigation, worker for bounded edits once target files and interfaces are known, and reviewer for read-only verification. Explore unknown code paths before dispatching workers instead of bundling open-ended investigation into a worker task. Start ready independent assignments together early, with disjoint write scopes in isolated Git worktrees for edits, advance the critical path while they run, and verify their results.",
            ),
            (
                has("workflow"),
                concat!(
                    "Use workflow when earlier results guide later stages, such as parallel explorer investigation feeding scoped worker edits and reviewer checks. ",
                    "In a Git repository, workflow worker steps isolate in independent Git worktrees by default and deliver branches/diffs without modifying the parent checkout. ",
                    "Keep that isolation for parallel or staged edits and use isolation: 'direct' for intentional in-place changes. ",
                    "Assign worker agents bounded code changes with a clear deliverable, file scope, and checks. Leave assigned files to their workers. ",
                    "When a reviewer stage inspects a worker's isolated output, pass the worker's delivered worktree path as cwd with isolation: 'direct' (or pass the delivered diff). ",
                    "When review findings require changes, have the script repair and re-review the affected worktree before returning. Keep repair rounds bounded and report unresolved findings. ",
                    "While the workflow runs, advance independent work. Collect the workflow result before dispatching dependent work from the parent. ",
                    "As the main agent, coordinate dependencies, review and integrate worker branches/patches, and run final checks. ",
                    "Keep direct edits for integration and tightly coupled work that cannot be handed off safely. Start independent agent calls together with parallel and await dependent steps in order.",
                ),
            ),
            (
                has("team_session_list"),
                "Use Team tools when independent sessions need a shared mailbox or task board. Check team_session_list to see each teammate's workspace; keep parallel editing teammates on separate Git worktrees and branches (linked worktrees of the same repository share the default repository team automatically), avoid concurrent edits in the same checkout, and record the branch, worktree path, and owned files in team task details and handoff messages.",
            ),
            (
                has("codemode"),
                "Use CodeMode to combine tools or filter their output in a JavaScript sandbox.",
            ),
        ] {
            if show {
                prompt.push_str("\n\n");
                prompt.push_str(instruction);
            }
        }
    }
    if has(crate::html_preview::TOOL_NAME) {
        prompt.push_str("\n\n");
        prompt.push_str(crate::html_preview::VISUALIZE_SKILL);
    }
    prompt
}

/// The system prompt used when no custom prompt replaces it. It names the
/// shell that runs commands on this machine, as the tool descriptions do.
pub(crate) fn default_system_prompt() -> &'static str {
    static PROMPT: OnceLock<String> = OnceLock::new();
    PROMPT.get_or_init(|| system_prompt_for_shell(crate::tool_shell::tool_shell()))
}

fn system_prompt_for_shell(shell: &crate::tool_shell::ToolShell) -> String {
    format!(
        "{SYSTEM_PROMPT_BEFORE_SHELL} {} {SYSTEM_PROMPT_AFTER_SHELL}",
        shell.system_prompt_sentence()
    )
}

pub(crate) fn build_system_prompt(
    custom_prompt: Option<&str>,
    append_system_prompt: &[String],
    context_files: &[crate::context_files::ContextFile],
) -> String {
    let mut prompt = custom_prompt
        .filter(|prompt| !prompt.is_empty())
        .unwrap_or(default_system_prompt())
        .to_owned();
    for addition in append_system_prompt.iter().filter(|text| !text.is_empty()) {
        prompt.push_str("\n\n");
        prompt.push_str(addition);
    }
    if context_files.is_empty() {
        return prompt;
    }

    prompt.push_str("\n\n<project_context>\nProject-specific instructions and guidelines:");
    for file in context_files {
        prompt.push_str("\n\n<project_instructions path=\"");
        prompt.push_str(&escape_xml_attribute(&file.path.to_string_lossy()));
        prompt.push_str("\">\n");
        prompt.push_str(&file.content);
        prompt.push_str("\n</project_instructions>");
    }
    prompt.push_str("\n</project_context>");
    prompt
}

#[cfg(test)]
mod permissions_prompt_tests {
    use super::*;

    #[test]
    fn static_prompts_do_not_embed_the_permissions_block() {
        // The block reflects per-turn sandbox state; baking it into the static
        // prompt would ship a stale answer after the sandbox changes.
        let built = build_system_prompt(None, &[], &[]);
        for prompt in [default_system_prompt(), built.as_str()] {
            assert!(
                !prompt.contains("<permissions instructions>"),
                "static prompt must not embed the per-turn permissions block"
            );
            assert!(!prompt.contains("<permission_profile"), "{prompt}");
        }
    }
}

fn escape_xml_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('\"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Agent-level automatic retry policy resolved from session settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_agent_delay_ms: u64,
}

/// Context-compaction thresholds resolved from session settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CompactionSettings {
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
}

#[derive(Default)]
struct RetryResponseObservation {
    response: Option<ProviderResponse>,
    response_hook_failed: bool,
}

#[derive(Clone, Default)]
struct RetryResponseObserver(Arc<Mutex<RetryResponseObservation>>);

impl RetryResponseObserver {
    fn take(&self) -> RetryResponseObservation {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn record(&self, response: &ProviderResponse) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .response = Some(response.clone());
    }

    fn mark_response_hook_failed(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .response_hook_failed = true;
    }
}

fn request_options_with_response_observer(
    options: &ProviderRequestOptions,
    observer: RetryResponseObserver,
) -> ProviderRequestOptions {
    let mut options = options.clone();
    let previous_hook = options.on_response.take();
    options.on_response = Some(Arc::new(move |response, context| {
        observer.record(response);
        let observer = observer.clone();
        let previous_hook = previous_hook.clone();
        Box::pin(async move {
            if let Some(previous_hook) = previous_hook
                && let Err(error) = previous_hook(response, context).await
            {
                observer.mark_response_hook_failed();
                return Err(error);
            }
            Ok(())
        })
    }));
    options
}

fn retry_delay_ms(
    error_message: &str,
    source_error: Option<&anyhow::Error>,
    observation: &RetryResponseObservation,
    retry_number: u32,
    policy: RetryPolicy,
) -> Option<u64> {
    let mut error_text = error_message.to_ascii_lowercase();
    if let Some(source_error) = source_error {
        for cause in source_error.chain() {
            let cause = cause.to_string().to_ascii_lowercase();
            if !error_text.contains(&cause) {
                error_text.push(' ');
                error_text.push_str(&cause);
            }
        }
    }
    if observation.response_hook_failed
        || is_context_overflow_error(&error_text, observation.response.as_ref())
        || is_permanent_provider_limit_error(&error_text)
    {
        return None;
    }
    let response = observation.response.as_ref();
    let response_override = response
        .and_then(|response| {
            response
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("x-should-retry"))
        })
        .and_then(
            |(_, value)| match value.trim().to_ascii_lowercase().as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
        );
    let retryable_status = response.is_some_and(|response| is_retryable_status(response.status));
    let retryable_transport_error = source_error.is_some_and(|source_error| {
        source_error.chain().any(|cause| {
            cause
                .downcast_ref::<reqwest::Error>()
                .is_some_and(|error| error.is_timeout() || error.is_connect())
        })
    });
    let retryable = match response_override {
        Some(false) => false,
        Some(true) => true,
        None => {
            retryable_status || retryable_transport_error || is_retryable_error_text(&error_text)
        }
    };
    if !retryable || retry_number == 0 || retry_number > policy.max_retries {
        return None;
    }

    let exponent = retry_number.saturating_sub(1).min(63);
    let backoff = policy
        .base_delay_ms
        .saturating_mul(1_u64 << exponent)
        .min(policy.max_agent_delay_ms);
    Some(backoff)
}

fn emit_retry_start<F>(
    sink: &mut F,
    attempt: u32,
    max_attempts: u32,
    delay_ms: u64,
    error_message: String,
) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    // Pi ends the failed pass before scheduling the retry delay.
    sink(AgentEvent::AgentEnd)?;
    sink(AgentEvent::AutoRetryStart {
        attempt,
        max_attempts,
        delay_ms,
        error_message,
    })
}

fn emit_retry_exhausted<F>(sink: &mut F, attempt: u32, final_error: Option<String>) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    // Pi emits the final failed pass before its post-run retry failure.
    sink(AgentEvent::AgentEnd)?;
    sink(AgentEvent::AutoRetryEnd {
        success: false,
        attempt,
        final_error,
    })
}

fn emit_retry_aborted<F>(sink: &mut F, attempt: u32, final_error: &str) -> Result<()>
where
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    sink(AgentEvent::AutoRetryEnd {
        success: false,
        attempt,
        final_error: Some(final_error.to_owned()),
    })
}

pub(crate) fn is_permanent_provider_limit_error(error_text: &str) -> bool {
    // Mirrors pi-ai's NON_RETRYABLE_PROVIDER_LIMIT_ERROR_PATTERN: subscription,
    // quota, and billing limits reset over hours, so retrying them is pointless.
    // A bare 429 is retryable backoff, not a usage limit; only quota or billing
    // wording marks a goal usage-limited.
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)gousagelimiterror|freeusagelimiterror",
            r"|monthly usage limit reached|available balance",
            r"|insufficient_quota|out of budget|quota exceeded|billing",
            r"|subscription_sharing_usage_limit_exceeded",
            r"|subscription_sharing_workplace_individual_usage_limit_exceeded",
        ))
        .expect("valid permanent provider limit pattern")
    });
    pattern.is_match(error_text) || contains_numeric_provider_error_code(error_text, 1308)
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 520 | 524)
}

fn is_retryable_error_text(error_text: &str) -> bool {
    // Mirrors pi-ai's RETRYABLE_PROVIDER_ERROR_PATTERN. Status codes and bare socket
    // codes need word boundaries, which the regex crate cannot express as lookaround,
    // so they are matched separately.
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(concat!(
            r"overloaded|server_busy|servers are currently busy",
            r"|currently experiencing high demand|model is at capacity",
            r"|rate.?limit|too many requests",
            r"|service.?(?:is.?)?(?:temporarily.?)?unavailable",
            r"|server.?error|internal.?error",
            r"|provider.?returned.?(?:an.?)?error",
            r"|exceeded request buffer limit while retrying upstream",
            r"|unable to forward upstream|upstream.?request.?failed",
            r"|upstream_stream_read_error|stream was interrupted|http/?2 stream failed",
            r"|network.?error|connection.?error|connection.?refused|connection.?lost",
            r"|connection.?closed|other side closed|fetch failed",
            r"|request to \S+ failed, reason:|getaddrinfo",
            r"|connection reset by peer|enotfound|eai_again",
            r"|upstream.?connect|reset before headers|socket hang up",
            r"|socket connection was closed|timed? out|timeout|terminated",
            r"|websocket.?closed|websocket.?error",
            r"|websocket.?connection.?limit.?reached",
            r"|ended without|stream ended before message_stop",
            r"|stream ended before a terminal response event",
            r"|http2 request did not get a response",
            r"|stream disconnected before completion",
            r"|cut short after the reply had begun|pending stream has been canceled",
            r"|retry delay|you can retry your request|try your request again",
            r"|please retry your request|resourceexhausted",
            r"|subscription_sharing_usage_unavailable|subscription_sharing_user_unavailable",
        ))
        .expect("valid retryable provider error pattern")
    });
    pattern.is_match(error_text)
        || [429, 500, 502, 503, 504, 520, 524]
            .into_iter()
            .any(|status| contains_bounded_status(error_text, status))
        || [
            "econnreset",
            "econnaborted",
            "econnrefused",
            "etimedout",
            "epipe",
        ]
        .into_iter()
        .any(|code| contains_bounded_token(error_text, code))
}

/// Whether `token` appears in `text` without adjoining alphanumerics or underscores,
/// standing in for the lookaround boundaries pi-ai's patterns use.
fn contains_bounded_token(text: &str, token: &str) -> bool {
    text.match_indices(token).any(|(start, matched)| {
        let before_is_boundary = text[..start]
            .chars()
            .next_back()
            .is_none_or(|character| !character.is_ascii_alphanumeric() && character != '_');
        let end = start + matched.len();
        let after_is_boundary = text[end..]
            .chars()
            .next()
            .is_none_or(|character| !character.is_ascii_alphanumeric() && character != '_');
        before_is_boundary && after_is_boundary
    })
}

fn contains_bounded_status(error_text: &str, status: u16) -> bool {
    let status = status.to_string();
    error_text.match_indices(&status).any(|(start, matched)| {
        let before_is_boundary = error_text[..start]
            .chars()
            .next_back()
            .is_none_or(|character| !character.is_ascii_alphanumeric());
        let end = start + matched.len();
        let after_is_boundary = error_text[end..]
            .chars()
            .next()
            .is_none_or(|character| !character.is_ascii_alphanumeric());
        before_is_boundary && after_is_boundary
    })
}

fn contains_numeric_provider_error_code(error_text: &str, expected: u32) -> bool {
    let Some(object_start) = error_text.find('{') else {
        return false;
    };
    serde_json::from_str::<Value>(&error_text[object_start..])
        .ok()
        .is_some_and(|details| contains_numeric_code(&details, expected))
}

fn contains_numeric_code(value: &Value, expected: u32) -> bool {
    match value {
        Value::Object(object) => object.iter().any(|(key, value)| {
            (key == "code" && value.as_u64() == Some(u64::from(expected)))
                || contains_numeric_code(value, expected)
        }),
        Value::Array(items) => items
            .iter()
            .any(|item| contains_numeric_code(item, expected)),
        _ => false,
    }
}

fn is_context_overflow_error(error_text: &str, response: Option<&ProviderResponse>) -> bool {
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

fn is_recoverable_length(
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

fn reported_context_usage_exceeds_window(provider: &ProviderClient, usage: &ProviderUsage) -> bool {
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
struct LiveContextUsage {
    context_window: u64,
    request_tokens: u64,
    streamed_length: u64,
    reported_at: Instant,
}

impl LiveContextUsage {
    /// The usage of a request of `request_tokens` to a model with `context_window`, reported at
    /// `now`.
    fn new(context_window: u64, request_tokens: u64, now: Instant) -> Self {
        Self {
            context_window,
            request_tokens,
            streamed_length: 0,
            reported_at: now,
        }
    }

    fn event(&self) -> AgentEvent {
        AgentEvent::ContextUsage {
            tokens: self.request_tokens.saturating_add(
                crate::provider::estimate::estimate_tokens_for_length(self.streamed_length),
            ),
            context_window: self.context_window,
        }
    }

    /// Count `length` more of the streaming response (see
    /// [`crate::provider::estimate::text_length`]), and return the usage to report when the last
    /// report is [`CONTEXT_USAGE_REFRESH`] old at `now`.
    fn streamed(&mut self, length: u64, now: Instant) -> Option<AgentEvent> {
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

enum OverflowRecoveryOutcome {
    Retry,
    Cancelled,
    NotCompacted,
}

/// Allow user goal commands while the provider builds a compaction summary.
struct CompactionGoalEvents<'a, F: ?Sized> {
    sink: Mutex<&'a mut F>,
    entry_ids: Option<&'a Mutex<Vec<crate::EntryId>>>,
}

impl<'a, F: FnMut(AgentEvent) -> Result<()> + ?Sized> CompactionGoalEvents<'a, F> {
    fn new(sink: &'a mut F, entry_ids: Option<&'a Mutex<Vec<crate::EntryId>>>) -> Self {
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

    fn compact_event(&self, event: compaction::CompactionLifecycleEvent) -> Result<()> {
        self.emit(compaction_lifecycle_event_to_agent_event(
            event,
            self.entry_ids,
        ))
    }

    async fn wait(
        &self,
        work: futures_util::future::BoxFuture<'_, Result<compaction::CompactionOutcome>>,
        control: Option<&crate::SessionGoalControl>,
        goal: &mut GoalState,
        goal_id: Option<u64>,
        todos: &TodoState,
        persist_goal: &mut (dyn FnMut(&GoalState) -> Result<()> + Send),
    ) -> Result<compaction::CompactionOutcome> {
        let mut clock = GoalWorkClock::new(goal_id, Instant::now());
        let outcome = crate::SessionGoalControl::while_running(control, work, |ctrl| {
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
async fn compact_and_retry_overflow<P, R, F>(
    provider: &ProviderClient,
    messages: &mut Vec<Message>,
    system_prompt: &str,
    tool_specs: &[crate::model::ToolSpec],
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
    live_goals: Option<&crate::SessionGoalControl>,
    todos: &TodoState,
    persist_goal: &mut (dyn FnMut(&GoalState) -> Result<()> + Send),
    persist: &mut P,
    persist_retry_exclusion: &mut R,
    recovery_attempted: &mut bool,
    message_entry_ids: Option<&Mutex<Vec<crate::EntryId>>>,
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

fn compaction_lifecycle_event_to_agent_event(
    event: compaction::CompactionLifecycleEvent,
    message_entry_ids: Option<&Mutex<Vec<crate::EntryId>>>,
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
                crate::ManualCompactionResult {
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
pub(super) async fn compact_manually(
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
    message_entry_ids: &[crate::EntryId],
    persist: &mut impl FnMut(&Message) -> Result<()>,
) -> Result<crate::ManualCompactionResult> {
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
    Ok(crate::ManualCompactionResult {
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

/// Prompt and tool loadout declared to the provider on the previous turn.
///
/// pi-ai derives this from the transcript's system messages; Vanora keeps it on the
/// session instead, so a resumed session starts without a previous declaration and
/// emits no update on its first turn.
#[derive(Default)]
pub(crate) struct MidConvoState {
    pub(crate) system_prompt: Option<String>,
    pub(crate) tools: Vec<Value>,
}

/// Compare the current prompt and tool loadout with the previous declaration and
/// return the update to send at this point in the conversation, if anything changed.
fn mid_convo_updates(
    state: &mut MidConvoState,
    system_prompt: &str,
    tools: &[ToolSpec],
) -> Option<Vec<MidConvoUpdate>> {
    let declarations = tools.iter().map(pi_tool_definition).collect::<Vec<_>>();
    let prompt_changed = state
        .system_prompt
        .as_ref()
        .is_some_and(|previous| previous != system_prompt);
    let previous_tools = std::mem::replace(&mut state.tools, declarations.clone());
    let previous_prompt = state.system_prompt.replace(system_prompt.to_owned());

    // Nothing was declared before this turn: the first turn carries the full prompt and
    // tool list in the request itself, so there is nothing to update.
    previous_prompt.as_ref()?;
    if !prompt_changed && previous_tools == declarations {
        return None;
    }

    let mut update = MidConvoUpdate::default();
    if prompt_changed {
        update.text = system_prompt.to_owned();
    }
    let name_of = |declaration: &Value| {
        declaration
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let previous_names = previous_tools
        .iter()
        .filter_map(name_of)
        .collect::<Vec<_>>();
    let current_names = declarations.iter().filter_map(name_of).collect::<Vec<_>>();
    for declaration in &declarations {
        let Some(name) = name_of(declaration) else {
            continue;
        };
        let unchanged = previous_tools.iter().any(|previous| {
            name_of(previous).as_deref() == Some(name.as_str()) && previous == declaration
        });
        if !unchanged {
            update.tools_added.push(declaration.clone());
        }
    }
    for name in previous_names {
        let still_current = current_names.contains(&name);
        let redefined = update
            .tools_added
            .iter()
            .any(|added| name_of(added).as_deref() == Some(name.as_str()));
        if !still_current || redefined {
            update.tools_removed.push(name);
        }
    }
    if update.text.is_empty() && update.tools_added.is_empty() && update.tools_removed.is_empty() {
        return None;
    }
    Some(vec![update])
}

/// Result of one queued agent pass. `PendingSwitch` returns control to the
/// session so it can apply a queued model/thinking switch and resume at the
/// same turn number before the next provider request.
pub(crate) enum RunPromptOutcome {
    Completed(bool),
    /// Multi-user room turn settled silently without persisting an assistant
    /// reply (for example when the Super Agent emitted `[[NO_REPLY]]`).
    Silent,
    PendingSwitch {
        next_turn: usize,
        allow_follow_up: bool,
    },
}

fn is_private_tool(name: &str) -> bool {
    matches!(
        name,
        crate::computer_use::TOOL_NAME | vanora_protocol::browser::TOOL_NAME
    )
}

fn redact_assistant_message_secrets(
    message: &mut Message,
    redactor: &crate::privacy::SecretRedactor,
) {
    if let Message::Assistant { text, replay, .. } = message {
        *text = redactor.redact_text(text);
        if let Some(replay) = replay {
            for block in &mut replay.content {
                match block {
                    PiAssistantContent::Text(content) => {
                        content.text = redactor.redact_text(&content.text);
                    }
                    PiAssistantContent::Thinking(thinking) => {
                        thinking.thinking = redactor.redact_text(&thinking.thinking);
                    }
                    PiAssistantContent::ToolCall(call) => {
                        for value in call.arguments.values_mut() {
                            redactor.redact_json_value(value);
                        }
                    }
                }
            }
            if let Some(error) = replay.error_message.as_mut() {
                *error = redactor.redact_text(error);
            }
        }
    }
}

fn redact_tool_result_secrets(
    result: &mut tools::ToolResult,
    redactor: &crate::privacy::SecretRedactor,
) {
    result.content = redactor.redact_text(&result.content);
    if let Some(details) = result.details.as_mut() {
        redactor.redact_json_value(details);
    }
    for block in &mut result.content_blocks {
        if let PiInputContent::Text(content) = block {
            content.text = redactor.redact_text(&content.text);
        }
    }
    if let Some(blocks) = result.ordered_content.as_mut() {
        for block in blocks {
            if let PiInputContent::Text(content) = block {
                content.text = redactor.redact_text(&content.text);
            }
        }
    }
}

async fn wait_for_revocation(signal: Option<&CancellationToken>) {
    match signal {
        Some(signal) => signal.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

/// Session state, services, and settings that one agent pass reads and
/// updates, and where the pass starts.
pub(crate) struct PromptRunContext<'a> {
    pub(crate) provider: &'a ProviderClient,
    pub(crate) messages: &'a mut Vec<Message>,
    pub(crate) tool_dir: &'a Path,
    pub(crate) tool_workspace: &'a ToolWorkspace,
    pub(crate) command_executor: &'a mut Arc<dyn ToolCommandExecutor>,
    pub(crate) permissions: &'a mut SessionPermissions,
    pub(crate) session_permissions: Option<SessionRunPermissions<'a>>,
    pub(crate) computer_use: Option<&'a crate::ComputerUseControl>,
    pub(crate) browser: Option<&'a crate::BrowserControl>,
    pub(crate) host_task_desktop_workspace: Option<&'a Path>,
    pub(crate) reviewer: Option<&'a dyn AutoReviewer>,
    pub(crate) tool_execution_mode: ToolExecutionMode,
    pub(crate) interaction: Option<&'a InteractionClient>,
    pub(crate) session_allowed_tools: &'a mut HashSet<String>,
    pub(crate) mcp: &'a mut McpClientManager,
    pub(crate) plugins: Option<&'a PluginManager>,
    pub(crate) session_id: &'a str,
    pub(crate) session_search: Option<(&'a crate::SessionStore, crate::SessionId)>,
    pub(crate) plugin_actions: Option<&'a Arc<PluginActions>>,
    pub(crate) goal: &'a mut GoalState,
    pub(crate) live_goals: Option<&'a crate::SessionGoalControl>,
    pub(crate) automatic_goal: bool,
    pub(crate) todos: &'a mut TodoState,
    pub(crate) subagent_config: &'a SubagentConfig,
    pub(crate) background_subagents: Option<&'a BackgroundSubagentManager>,
    pub(crate) mid_convo_state: &'a mut MidConvoState,
    /// Input that opens the pass; `None` starts from queued input.
    pub(crate) prompt: Option<UserInput>,
    pub(crate) cancellation: &'a CancellationToken,
    pub(crate) system_prompt: &'a str,
    pub(crate) allowed_tools: Option<&'a HashSet<String>>,
    pub(crate) compact_tool_catalog: bool,
    pub(crate) codemode_store: &'a mut CodeModeStore,
    pub(crate) workflows: &'a mut WorkflowRegistry,
    pub(crate) queue: Option<&'a AgentQueueHandle>,
    pub(crate) request_options: &'a ProviderRequestOptions,
    /// `None` keeps the pre-existing subagent image behavior.
    pub(crate) auto_resize_images: Option<&'a AtomicBool>,
    pub(crate) auto_compaction_enabled: bool,
    pub(crate) compaction_settings: CompactionSettings,
    pub(crate) compaction_trigger_percent: Option<u8>,
    pub(crate) compaction_active: &'a AtomicBool,
    pub(crate) auto_retry_enabled: bool,
    pub(crate) retry_policy: RetryPolicy,
    pub(crate) retry_control: &'a RetryControlHandle,
    pub(crate) retry_excluded_messages: &'a mut HashSet<usize>,
    pub(crate) message_entry_ids: Option<&'a Mutex<Vec<crate::EntryId>>>,
    pub(crate) start_turn: usize,
    pub(crate) start_with_follow_up: bool,
    pub(crate) pending_switch: Option<&'a PendingSwitchHandle>,
    pub(crate) multi_user_mode: crate::multi_user::SuperAgentTurnMode,
    pub(crate) multi_user: Option<&'a crate::multi_user::MultiUserContext>,
    pub(crate) redactor: Option<&'a crate::privacy::SecretRedactor>,
    pub(crate) initial_room_class: Option<vanora_protocol::RoomMessageClass>,
}

pub(crate) struct SessionRunPermissions<'a> {
    pub(crate) control: Option<&'a crate::SessionPermissionControl>,
    pub(crate) executor_mode: &'a mut crate::permissions::SandboxMode,
}

impl SessionRunPermissions<'_> {
    fn refresh(
        &mut self,
        permissions: &mut SessionPermissions,
        grants: &mut HashSet<String>,
        tool_dir: &Path,
        workspace: &ToolWorkspace,
        executor: &mut Arc<dyn ToolCommandExecutor>,
    ) {
        if let Some(control) = self.control
            && control.refresh(permissions, grants)
        {
            if *self.executor_mode != permissions.effective_sandbox_mode() {
                *self.executor_mode = crate::session::rebuild_command_executor_for_session(
                    tool_dir,
                    permissions.host_task_checkout.clone().as_deref(),
                    workspace.workspace_trusted,
                    executor,
                    permissions,
                );
            }
            let access = permissions.tool_file_access();
            workspace.set_file_access(access.read_outside, access.write_outside);
        }
    }
}

type PersistReviewUsage<'a> = dyn FnMut(&str, &str, &ProviderUsage) -> Result<()> + Send + 'a;

/// Callbacks through which an agent pass persists durable state and reports
/// events.
///
/// They are trait objects so the agent loop compiles once rather than once per
/// frontend sink. `Send` keeps the pass future `Send` for sessions that run it
/// on a spawned task.
pub(crate) struct PromptRunCallbacks<'a> {
    pub(crate) persist: &'a mut (dyn FnMut(&Message) -> Result<()> + Send),
    pub(crate) persist_goal: &'a mut (dyn FnMut(&GoalState) -> Result<()> + Send),
    pub(crate) persist_todos: &'a mut (dyn FnMut(&TodoState) -> Result<()> + Send),
    pub(crate) publish_preview: Option<&'a mut crate::html_preview::PreviewPublisher<'a>>,
    pub(crate) persist_plan:
        &'a mut (dyn FnMut(&crate::permissions::PlanState) -> Result<()> + Send),
    pub(crate) persist_codemode_store: &'a mut (dyn FnMut(&StoreWrites) -> Result<()> + Send),
    pub(crate) persist_retry_exclusion: &'a mut (dyn FnMut(usize, &str) -> Result<()> + Send),
    pub(crate) persist_review_usage: &'a mut PersistReviewUsage<'a>,
    pub(crate) sink: &'a mut (dyn FnMut(AgentEvent) -> Result<()> + Send),
}

/// Run one prompt as a self-contained pass: no pending model switch, no
/// session entry IDs, and default compaction and retry settings. Subagents use
/// this; sessions call [`run_prompt_with_queue`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_prompt(
    provider: &ProviderClient,
    messages: &mut Vec<Message>,
    tool_dir: &Path,
    tool_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permissions: &mut SessionPermissions,
    reviewer: Option<&dyn AutoReviewer>,
    tool_execution_mode: ToolExecutionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    mcp: &mut McpClientManager,
    plugins: Option<&PluginManager>,
    session_id: &str,
    plugin_actions: Option<&Arc<PluginActions>>,
    goal: &mut GoalState,
    todos: &mut TodoState,
    subagent_config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    mid_convo_state: &mut MidConvoState,
    prompt: String,
    cancellation: &CancellationToken,
    queue: Option<&AgentQueueHandle>,
    system_prompt: &str,
    allowed_tools: Option<&HashSet<String>>,
    persist: &mut (dyn FnMut(&Message) -> Result<()> + Send),
    persist_goal: &mut (dyn FnMut(&GoalState) -> Result<()> + Send),
    persist_todos: &mut (dyn FnMut(&TodoState) -> Result<()> + Send),
    request_options: &ProviderRequestOptions,
    sink: &mut (dyn FnMut(AgentEvent) -> Result<()> + Send),
) -> Result<bool> {
    let mut codemode_store = CodeModeStore::default();
    let mut workflows = WorkflowRegistry::default();
    let mut retry_excluded_messages = HashSet::new();
    let retry_control = RetryControlHandle::default();
    let compaction_active = AtomicBool::new(false);
    let mut persist_codemode_store = |_writes: &StoreWrites| -> Result<()> { Ok(()) };
    let mut persist_plan = |_plan: &crate::permissions::PlanState| -> Result<()> { Ok(()) };
    let mut persist_retry_exclusion =
        |_message_index: usize, _reason: &str| -> Result<()> { Ok(()) };
    let mut command_executor = Arc::clone(command_executor);
    let child_privacy = permissions.multi_user_privacy;
    let context = PromptRunContext {
        computer_use: None,
        browser: None,
        host_task_desktop_workspace: None,
        provider,
        messages,
        tool_dir,
        tool_workspace,
        command_executor: &mut command_executor,
        permissions,
        session_permissions: None,
        reviewer,
        tool_execution_mode,
        interaction,
        session_allowed_tools,
        mcp,
        plugins,
        session_id,
        session_search: None,
        plugin_actions,
        goal,
        live_goals: None,
        automatic_goal: false,
        todos,
        subagent_config,
        background_subagents,
        mid_convo_state,
        prompt: Some(UserInput::text(prompt)),
        cancellation,
        system_prompt,
        allowed_tools,
        compact_tool_catalog: false,
        codemode_store: &mut codemode_store,
        workflows: &mut workflows,
        queue,
        request_options,
        auto_resize_images: None,
        auto_compaction_enabled: true,
        compaction_settings: CompactionSettings {
            reserve_tokens: crate::DEFAULT_COMPACTION_RESERVE_TOKENS,
            keep_recent_tokens: crate::DEFAULT_COMPACTION_KEEP_RECENT_TOKENS,
        },
        compaction_trigger_percent: None,
        compaction_active: &compaction_active,
        auto_retry_enabled: true,
        retry_policy: RetryPolicy {
            max_retries: crate::DEFAULT_RETRY_MAX_RETRIES,
            base_delay_ms: crate::DEFAULT_RETRY_BASE_DELAY_MS,
            max_agent_delay_ms: crate::DEFAULT_RETRY_MAX_AGENT_DELAY_MS,
        },
        retry_control: &retry_control,
        retry_excluded_messages: &mut retry_excluded_messages,
        message_entry_ids: None,
        start_turn: 1,
        start_with_follow_up: false,
        pending_switch: None,
        multi_user_mode: crate::multi_user::SuperAgentTurnMode::SingleUser,
        multi_user: None,
        redactor: child_privacy
            .then(|| interaction.and_then(|client| client.redactor()))
            .flatten(),
        initial_room_class: None,
    };
    let callbacks = PromptRunCallbacks {
        persist,
        persist_goal,
        persist_todos,
        publish_preview: None,
        persist_plan: &mut persist_plan,
        persist_codemode_store: &mut persist_codemode_store,
        persist_retry_exclusion: &mut persist_retry_exclusion,
        persist_review_usage: &mut |_, _, _| Ok(()),
        sink,
    };
    match run_prompt_inner(context, callbacks, None).await? {
        RunPromptOutcome::Completed(cancelled) => Ok(cancelled),
        RunPromptOutcome::Silent => Ok(false),
        RunPromptOutcome::PendingSwitch { .. } => {
            unreachable!("run_prompt does not install a pending-switch handle")
        }
    }
}

pub(crate) fn subagent_requests_fork(input: &Value) -> bool {
    fn is_fork(value: &Value) -> bool {
        value.get("context").and_then(Value::as_str) == Some("fork")
    }
    is_fork(input)
        || input
            .get("tasks")
            .and_then(Value::as_array)
            .is_some_and(|tasks| tasks.iter().any(is_fork))
        || input
            .get("chain")
            .and_then(Value::as_array)
            .is_some_and(|chain| chain.iter().any(is_fork))
}

pub(crate) fn tool_call_requests_subagent_fork(call: &ToolCall) -> bool {
    matches!(call.name.as_str(), "agent" | "subagent") && subagent_requests_fork(&call.input)
}

/// Run one agent pass for a session, draining its prompt queue between turns.
pub(crate) async fn run_prompt_with_queue(
    context: PromptRunContext<'_>,
    callbacks: PromptRunCallbacks<'_>,
    mut workspace_undo: Option<&mut crate::session_undo::WorkspaceRecorder>,
) -> Result<RunPromptOutcome> {
    let outcome = run_prompt_inner(context, callbacks, workspace_undo.as_deref_mut()).await;
    if let Some(workspace_undo) = workspace_undo {
        workspace_undo.finish().await?;
    }
    outcome
}

/// Bill only the portions of in-flight work owned by its original goal.
struct GoalWorkClock {
    goal_id: Option<u64>,
    checkpoint: Instant,
}

impl GoalWorkClock {
    fn new(goal_id: Option<u64>, start: Instant) -> Self {
        Self {
            goal_id,
            checkpoint: start,
        }
    }

    fn account(&mut self, goal: &mut GoalState, end: Instant, tokens: u64) {
        if goal.active().map(|goal| goal.id) == self.goal_id {
            goal.record_usage_duration(tokens, end.saturating_duration_since(self.checkpoint));
        }
        self.checkpoint = end;
    }

    fn apply_commands(
        &mut self,
        control: &crate::SessionGoalControl,
        goal: &mut GoalState,
        todos: &TodoState,
        persist: &mut dyn FnMut(&GoalState) -> Result<()>,
        sink: &mut dyn FnMut(AgentEvent) -> Result<()>,
    ) -> Result<()> {
        self.account(goal, Instant::now(), 0);
        control.apply_pending(goal, todos, persist, sink)
    }
}

// Subagent tools re-enter the prompt loop. Keep its future off both the caller's
// stack and the recursive tool future's concrete type.
fn run_prompt_inner<'run, 'ctx: 'run, 'cb: 'run>(
    context: PromptRunContext<'ctx>,
    callbacks: PromptRunCallbacks<'cb>,
    workspace_undo: Option<&'run mut crate::session_undo::WorkspaceRecorder>,
) -> futures_util::future::BoxFuture<'run, Result<RunPromptOutcome>> {
    Box::pin(run_prompt_body(context, callbacks, workspace_undo))
}

async fn run_prompt_body(
    context: PromptRunContext<'_>,
    callbacks: PromptRunCallbacks<'_>,
    mut workspace_undo: Option<&mut crate::session_undo::WorkspaceRecorder>,
) -> Result<RunPromptOutcome> {
    let PromptRunContext {
        computer_use,
        browser,
        host_task_desktop_workspace,
        provider,
        messages,
        tool_dir,
        tool_workspace,
        command_executor,
        permissions,
        mut session_permissions,
        reviewer,
        tool_execution_mode,
        interaction,
        session_allowed_tools,
        mcp,
        plugins,
        session_id,
        session_search,
        plugin_actions,
        goal,
        live_goals,
        automatic_goal,
        todos,
        subagent_config,
        background_subagents,
        mid_convo_state,
        prompt,
        cancellation,
        system_prompt: base_system_prompt,
        allowed_tools,
        compact_tool_catalog,
        codemode_store,
        workflows,
        queue,
        request_options,
        auto_resize_images,
        auto_compaction_enabled,
        compaction_settings,
        compaction_trigger_percent,
        compaction_active,
        auto_retry_enabled,
        retry_policy,
        retry_control,
        retry_excluded_messages,
        message_entry_ids,
        start_turn,
        start_with_follow_up,
        pending_switch,
        multi_user_mode,
        multi_user,
        redactor,
        initial_room_class,
    } = context;
    // `tools::execute` takes its callbacks as sized generic references, so it
    // borrows these trait-object references through mutable bindings.
    let PromptRunCallbacks {
        persist,
        persist_goal,
        mut persist_todos,
        mut publish_preview,
        mut persist_plan,
        mut persist_codemode_store,
        persist_retry_exclusion,
        persist_review_usage,
        sink,
    } = callbacks;
    let plugin_reviewer = plugins
        .filter(|p| p.has_seam("permission_reviewer"))
        .map(|p| {
            crate::plugins::PluginAutoReviewer::new(
                p,
                reviewer,
                tool_dir.to_path_buf(),
                session_id.to_owned(),
            )
            .with_actions(plugin_actions.cloned())
        });
    let reviewer: Option<&dyn AutoReviewer> = match &plugin_reviewer {
        Some(pr) => Some(pr as &dyn AutoReviewer),
        None => reviewer,
    };
    let before_compact_ctx = compaction::BeforeCompactContext {
        plugins,
        cwd: tool_dir,
        session_id,
        actions: plugin_actions.cloned(),
    };
    // A session in a team reads as working to its teammates for the length of the run, and takes
    // the mail they sent at each turn. A session that joined no team registers nowhere.
    let _team_run = (!session_id.is_empty()).then(|| {
        let first_message = messages
            .iter()
            .find_map(|message| match message {
                Message::User(text)
                | Message::UserAt { text, .. }
                | Message::UserWithImages { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .or(prompt.as_ref().map(|prompt| prompt.text.as_str()));
        subagent_config.team.begin_run(
            session_id,
            first_message.and_then(crate::team::title_from_message),
        )
    });
    let _team_run = _team_run.flatten();
    let mut catalog = ModelToolCatalog::new(
        mcp,
        plugins,
        allowed_tools,
        subagent_config.codemode_mode,
        session_search.is_some(),
        compact_tool_catalog,
    )?;
    catalog.restrict_to_workspace(tool_workspace);
    if !permissions.action_review.enabled() {
        catalog.remove(crate::action_review::TOOL_NAME);
    }
    if !permissions.web_search.enabled() {
        catalog.disable_web_search();
    }
    let host_task = permissions.host_task_checkout.is_some();
    let mut desktop = if allowed_tools
        .is_none_or(|tools| tools.contains(crate::computer_use::TOOL_NAME))
        && !permissions.plan.is_active()
    {
        computer_use
            .and_then(|control| {
                use crate::computer_use::DesktopTool;

                if host_task {
                    let workspace = host_task_desktop_workspace?;
                    DesktopTool::for_host_task(workspace, control.clone())
                } else {
                    DesktopTool::for_workspace(tool_dir, control.clone())
                }
                .ok()
                .flatten()
            })
            .filter(|_| {
                let (provider_id, _, model_id) = provider.history_identity();
                crate::model_selection::model_record_for_identity(provider_id, model_id)
                    .ok()
                    .flatten()
                    .is_some_and(|model| {
                        model
                            .capabilities
                            .input_modalities
                            .iter()
                            .any(|input| input == "image")
                    })
            })
    } else {
        None
    };
    let desktop_export = interaction.is_some()
        && !permissions.plan.is_active()
        && permissions.effective_sandbox_mode() != crate::permissions::SandboxMode::ReadOnly
        && allowed_tools.is_none_or(|tools| tools.contains("write"));
    if host_task || desktop.is_some() {
        catalog.remove(crate::computer_use::TOOL_NAME);
    }
    if let Some(desktop) = &desktop {
        catalog.add_optional(desktop.definition(desktop_export));
    }
    let browser = browser.filter(|_| {
        !host_task
            && !permissions.plan.is_active()
            && permissions.effective_sandbox_mode() != crate::permissions::SandboxMode::ReadOnly
            && allowed_tools.is_none_or(|tools| tools.contains(vanora_protocol::browser::TOOL_NAME))
    });
    if browser.is_some() {
        catalog.add_optional(crate::browser::definition());
    }
    let mut browser_observations: Vec<(String, crate::browser::Observation, CancellationToken)> =
        Vec::new();
    let mut desktop_frame: Option<(String, PiInputContent)> = None;
    let mut desktop_accessibility: Option<(String, PiInputContent)> = None;
    let mut desktop_context_generation = None;
    if host_task && let Some(ask) = catalog.direct.iter_mut().find(|tool| tool.name == "ask") {
        ask.description = "Use this tool before ending a turn that requires a user decision or clarification. It asks the user on the originating Host and waits for the answer before resuming the task.".to_owned();
        ask.input_schema["properties"]["blocking"]["default"] = serde_json::json!(true);
    }
    if allowed_tools.is_none()
        && interaction.is_some_and(|client| client.host_coordination_available())
    {
        catalog.remove(tools::host_coordination::TOOL_NAME);
        catalog.add_optional(tools::host_coordination::definition());
    }
    if publish_preview.is_some()
        && allowed_tools.is_none_or(|allowed| allowed.contains(crate::html_preview::TOOL_NAME))
    {
        catalog.add_optional(crate::html_preview::tool_spec());
    }
    let has_subagent_tool = !permissions.plan.is_active()
        && (catalog.direct.iter().any(|tool| tool.name == "agent")
            || catalog.deferred.iter().any(|tool| tool.name == "agent"));
    if let Some(super_agent_tools) =
        crate::multi_user::super_agent_turn_allowlist(multi_user_mode, has_subagent_tool)
    {
        catalog.retain_super_agent_tools(&super_agent_tools);
    }
    let starting_from_queue = prompt.is_none();
    let continuing_assistant_tail = starting_from_queue
        && messages.last().is_some_and(|message| {
            matches!(message, Message::Assistant { .. })
                && !compaction::is_checkpoint_message(message)
        });
    let mut pending_wire_messages = Vec::new();
    let mut queued_for_turn = Vec::new();
    let mut retry_attempt = 0_u32;
    let mut overflow_recovery_attempted = false;
    if let Some(prompt) = prompt {
        let message = prompt.into_message_with_class(initial_room_class);
        append_message(messages, message.clone(), persist)?;
        pending_wire_messages.push(message);
    }
    // Computed once per turn so a retried request resends the same update instead of
    // losing it, and cleared when the turn advances.
    let mut pending_mid_convo: Option<Vec<MidConvoUpdate>>;
    let mut turn = start_turn;
    let mut working_on_goal_alone = automatic_goal;
    loop {
        if let Some(workspace_undo) = workspace_undo.as_deref_mut() {
            workspace_undo.finish().await?;
        }
        if let Some(control) = live_goals {
            control.apply_pending(goal, todos, persist_goal, sink)?;
            if let Some(update) = control.take_objective_update(goal) {
                let message = UserInput::developer(update).into_message_with_class(None);
                append_message(messages, message, persist)?;
            }
            if working_on_goal_alone
                && control.stopped_automatic()
                && goal.active().is_none()
                && queued_for_turn.is_empty()
            {
                return Ok(RunPromptOutcome::Completed(false));
            }
        }
        if let Some(settings) = session_permissions.as_mut() {
            settings.refresh(
                permissions,
                session_allowed_tools,
                tool_dir,
                tool_workspace,
                command_executor,
            );
        }
        let request_goal_id = goal.active().map(|goal| goal.id);
        let request_goal_revision = live_goals.map_or(0, crate::SessionGoalControl::revision);
        if let Some(control) = live_goals {
            control.begin_request(goal);
        }
        let mut tool_specs = catalog.visible(
            messages,
            mcp,
            subagent_config.codemode_inline_budget,
            permissions.plan.is_active(),
            goal.active().is_some(),
            |id| command_executor.session_available(id),
        );
        let mut turn_tool_mask = None;
        // The team is read at every turn: the agent may have joined one during the run.
        if let Some(queue) = queue
            && !session_id.is_empty()
            && let Some((_, root)) = subagent_config.team.current(session_id)
        {
            for message in crate::team::drain(&root, session_id).unwrap_or_default() {
                if message.restricted_desktop {
                    subagent_config.team.disable_desktop_if_restricted();
                }
                match message.mode.as_str() {
                    "steer" => {
                        queue.steer(crate::team::format_message(&message));
                    }
                    "stop" => cancellation.cancel(),
                    _ => {
                        queue.follow_up(crate::team::format_message(&message));
                    }
                }
            }
        }
        if let Some(pending) = pending_switch
            && pending.has_pending()
            && queued_for_turn.is_empty()
            && pending_wire_messages.is_empty()
        {
            return Ok(RunPromptOutcome::PendingSwitch {
                next_turn: turn,
                allow_follow_up: false,
            });
        }
        pending_mid_convo = None;
        // Pi drains steering at the initial request boundary and after every
        // completed assistant/tool turn, but never aborts the in-flight model
        // request merely because new steering arrived.
        if let Some(queue) = queue {
            if queued_for_turn.is_empty() {
                let allow_follow_up = (turn == 1 && continuing_assistant_tail)
                    || (turn == start_turn && start_with_follow_up);
                queued_for_turn = queue
                    .take_inputs_for_turn(
                        allow_follow_up,
                        image_resize_options(provider, auto_resize_images),
                        cancellation,
                    )
                    .await?;
            }
            if turn == 1
                && starting_from_queue
                && queued_for_turn.is_empty()
                && pending_wire_messages.is_empty()
            {
                if cancellation.is_cancelled() {
                    sink(AgentEvent::AgentCancelled)?;
                    return Ok(RunPromptOutcome::Completed(true));
                }
                return Ok(RunPromptOutcome::Completed(false));
            }
            if !queued_for_turn.is_empty() {
                working_on_goal_alone = false;
            }
            for message in queued_for_turn.drain(..) {
                let room_class = (message.intent == vanora_protocol::MessageIntent::ChatOnly)
                    .then_some(vanora_protocol::RoomMessageClass::Chitchat);
                let message = message.into_message_with_class(room_class);
                append_message(messages, message.clone(), persist)?;
                pending_wire_messages.push(message);
            }
        }

        if let Some(workspace_undo) = workspace_undo.as_deref_mut() {
            workspace_undo.begin(cancellation);
        }
        sink(AgentEvent::TurnStart { turn })?;
        for message in pending_wire_messages.drain(..) {
            emit_message_start_end(&message, sink)?;
        }
        if let Some(plugins) = plugins
            && plugins.subscribes(crate::plugins::PluginEventName::BeforeTurn)
        {
            let available_names: Vec<String> =
                tool_specs.iter().map(|spec| spec.name.clone()).collect();
            let mask = plugins
                .bus_with_actions(plugin_actions.cloned())
                .before_turn(turn, &available_names, tool_dir, session_id)
                .await;
            if !mask.is_noop() {
                mask.apply(&mut tool_specs);
                turn_tool_mask = Some(mask);
            }
        }
        let make_system_prompt = |tools: &[ToolSpec], goal: &GoalState| {
            let mut prompt = model_system_prompt(base_system_prompt, tools);
            if session_permissions.is_some() {
                prompt = crate::session::active_system_prompt(&prompt, permissions);
                if let Some(current) = goal.active() {
                    prompt.push_str("\n\n");
                    prompt.push_str(&crate::goal::goal_context(current));
                }
            }
            if multi_user_mode != crate::multi_user::SuperAgentTurnMode::SingleUser {
                let participants = multi_user
                    .map(crate::multi_user::MultiUserContext::participants)
                    .unwrap_or_default();
                let active_runs = background_subagents
                    .map(BackgroundSubagentManager::runs)
                    .unwrap_or_default();
                prompt.push_str("\n\n");
                prompt.push_str(&crate::multi_user::super_agent_system_prompt(
                    multi_user_mode,
                    &participants,
                    &active_runs,
                    tools.iter().any(|tool| tool.name == "agent"),
                ));
            }
            prompt
        };
        let mut system_prompt_buf = make_system_prompt(&tool_specs, goal);
        let system_prompt = system_prompt_buf.as_str();
        if cancellation.is_cancelled() {
            return finish_cancelled(
                messages,
                String::new(),
                turn,
                false,
                None,
                provider,
                Vec::new(),
                persist,
                sink,
            )
            .map(|()| RunPromptOutcome::Completed(true));
        }

        let events = CompactionGoalEvents::new(sink, message_entry_ids);

        let mut compaction_events = |event| events.compact_event(event);
        let mut request_view = None;
        let work = compaction::compact_if_needed(
            auto_compaction_enabled,
            provider,
            messages,
            system_prompt,
            &tool_specs,
            cancellation,
            request_options,
            auto_retry_enabled,
            retry_policy,
            compaction_settings,
            compaction_trigger_percent,
            compaction_active,
            retry_excluded_messages,
            Some(before_compact_ctx.clone()),
            persist,
            &mut compaction_events,
            &mut request_view,
        );
        let compaction = events
            .wait(
                Box::pin(work),
                live_goals,
                goal,
                request_goal_id,
                todos,
                persist_goal,
            )
            .await?;
        if matches!(compaction, compaction::CompactionOutcome::Cancelled) {
            return finish_cancelled(
                messages,
                String::new(),
                turn,
                false,
                None,
                provider,
                Vec::new(),
                persist,
                sink,
            )
            .map(|()| RunPromptOutcome::Completed(true));
        }
        if let Some(control) = live_goals
            && control.revision() != request_goal_revision
        {
            if let Some(update) = control.take_objective_update(goal) {
                append_message(
                    messages,
                    UserInput::developer(update).into_message_with_class(None),
                    persist,
                )?;
                request_view = None;
            }
            if working_on_goal_alone && control.stopped_automatic() && goal.active().is_none() {
                return Ok(RunPromptOutcome::Completed(false));
            }
            tool_specs = catalog.visible(
                messages,
                mcp,
                subagent_config.codemode_inline_budget,
                permissions.plan.is_active(),
                goal.active().is_some(),
                |id| command_executor.session_available(id),
            );
            if let Some(mask) = &turn_tool_mask {
                mask.apply(&mut tool_specs);
            }
            system_prompt_buf = make_system_prompt(&tool_specs, goal);
            control.begin_request(goal);
        }
        let system_prompt = system_prompt_buf.as_str();
        let request_goal_id = goal.active().map(|goal| goal.id);
        let request_goal_changed = || live_goals.is_some_and(|control| !control.current_request());
        // The threshold check usually projected this same transcript already;
        // reuse that view instead of parsing checkpoints and projecting again.
        let request_view = request_view.unwrap_or_else(|| {
            compaction::ContextView::new(
                messages,
                provider.history_identity(),
                retry_excluded_messages,
            )
        });
        let mut context_messages = request_view.request_messages(messages);
        let mut effective_system_prompt: std::borrow::Cow<'_, str> =
            std::borrow::Cow::Borrowed(system_prompt);
        let context_projection_patch = if let Some(plugins) = plugins
            && plugins.subscribes(crate::plugins::PluginEventName::ContextBuild)
        {
            let metas = request_view.context_item_metas(messages);
            let patch = plugins
                .bus_with_actions(plugin_actions.cloned())
                .context_build(&metas, tool_dir, session_id)
                .await;
            request_view.apply_projection_patch(
                messages,
                &mut context_messages,
                &mut effective_system_prompt,
                &patch,
            );
            Some(patch)
        } else {
            None
        };
        let mut desktop_request_cancellation = None;
        if let Some(permit) = desktop
            .as_ref()
            .and_then(crate::computer_use::DesktopTool::observation_permit)
            .filter(|permit| Some(permit.generation) == desktop_context_generation)
        {
            // A failed capture can clear the frame while keeping the desktop grant open.
            if desktop_frame.is_some()
                && !desktop
                    .as_ref()
                    .is_some_and(crate::computer_use::DesktopTool::has_live_frame)
            {
                desktop_frame = None;
            }
            for (id, observation) in [&desktop_frame, &desktop_accessibility]
                .into_iter()
                .flatten()
            {
                if let Some(index) = context_messages.iter().rposition(|message| {
                    matches!(message, Message::ToolResult { id: result_id, replay: Some(_), .. } if result_id == id)
                }) && let Message::ToolResult { replay: Some(result), .. } = &mut context_messages.to_mut()[index]
                {
                    result.content.push(observation.clone());
                    desktop_request_cancellation = Some(permit.cancellation.clone());
                }
            }
        } else {
            desktop_frame = None;
            desktop_accessibility = None;
            desktop_context_generation = None;
        }

        let mut browser_request_cancellation = None;
        let browser_lifetime = browser.map(crate::BrowserControl::current_lifetime);
        if !browser_observations.is_empty()
            && let Some(browser) = browser
            && browser.status().await.running
        {
            for (id, observation, lifetime) in browser_observations.drain(..) {
                if !lifetime.is_cancelled()
                    && let Some(index) = context_messages.iter().rposition(|message| {
                        matches!(message, Message::ToolResult { id: result_id, replay: Some(_), .. } if *result_id == id)
                    })
                    && let Message::ToolResult { replay: Some(result), .. } =
                        &mut context_messages.to_mut()[index]
                {
                    result.content.push(observation.content);
                    browser_request_cancellation = Some(lifetime);
                }
            }
        }
        browser_observations.clear();

        // Freeze the schema set for this model response. A `tool_search` call
        // can load tools for the next request, not the current call batch.
        let multi_user_active = multi_user_mode
            != crate::multi_user::SuperAgentTurnMode::SingleUser
            || multi_user.is_some_and(|ctx| ctx.is_active(messages));
        if multi_user_active {
            context_messages = std::borrow::Cow::Owned(
                crate::multi_user::project_room_context_messages(&context_messages, true)
                    .into_owned(),
            );
        }
        let request_tool_names = tool_specs
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<HashSet<_>>();
        // The request's context is complete here: the frontends show it before the response
        // starts, and the response streams onto it.
        let context_window = provider.context_window();
        let request_tokens = (context_window > 0).then(|| {
            crate::provider::estimate::estimate_context_tokens(
                &context_messages,
                effective_system_prompt.as_ref(),
                &tool_specs,
            )
        });
        let live_usage = request_tokens
            .map(|tokens| LiveContextUsage::new(context_window, tokens, Instant::now()));
        if let Some(usage) = &live_usage {
            sink(usage.event())?;
        }
        let live_usage = Mutex::new(live_usage);
        let (provider_id, api, model_id) = provider.history_identity();
        let assistant_timestamp = unix_timestamp_ms();
        // A plan quota read from the provider's own endpoint is fetched while the response
        // streams, so it is in by the time the turn ends.
        provider.refresh_plan_quota();
        let provider_thinking_level = provider.provider_thinking_level(request_options);
        // Pi emits the assistant start when the provider stream starts, not
        // before the request, so the snapshot carries the provider's effort.
        let pending_assistant_start = pending_pi_assistant_event_value(
            provider_id,
            api,
            model_id,
            provider_thinking_level,
            assistant_timestamp,
        )?;
        let mut streamed_text = String::new();
        let sink_ref = Mutex::new(&mut *sink);
        let sink_error = Mutex::new(None::<String>);
        let stream_started = AtomicBool::new(false);
        let stream_terminal = AtomicBool::new(false);
        // In multi-user turns, buffer only the tiny prefix that could still be
        // `[[NO_REPLY]]` so silent decisions never leak sentinel tokens to UIs.
        let sentinel_buffer = Mutex::new(
            (multi_user_mode != crate::multi_user::SuperAgentTurnMode::SingleUser && turn == 1)
                .then(String::new),
        );
        // When the first token arrived: the saved response keeps it, so the time the model spent
        // writing (and its token speed) can be read back from the session.
        let first_token_at = Mutex::new(None::<Instant>);
        let request_started = Instant::now();
        let mut request_clock = GoalWorkClock::new(request_goal_id, request_started);
        let retry_response = RetryResponseObserver::default();
        let mut private_tool_stream_blocks = HashSet::new();
        if pending_mid_convo.is_none() {
            pending_mid_convo = mid_convo_updates(
                mid_convo_state,
                effective_system_prompt.as_ref(),
                &tool_specs,
            );
        }
        let mut observed_request_options =
            request_options_with_response_observer(request_options, retry_response.clone());
        observed_request_options.mid_convo = pending_mid_convo.clone();
        let inline_compaction_threshold = auto_compaction_enabled
            .then(|| {
                compaction::inline_threshold(
                    provider,
                    compaction_settings,
                    compaction_trigger_percent,
                )
            })
            .flatten();
        observed_request_options.responses_compaction = inline_compaction_threshold
            .map(|threshold| crate::ResponsesCompactionMode::Inline { threshold });
        let completion = {
            // What the response streams adds to the request's context; a long response reports
            // the sum now and then instead of only once it ends.
            let report_streamed = |length: u64| -> Result<()> {
                if length == 0 {
                    return Ok(());
                }
                let event = live_usage
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                    .and_then(|usage| usage.streamed(length, Instant::now()));
                let Some(event) = event else {
                    return Ok(());
                };
                let result = (sink_ref
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner))(
                    event
                );
                if let Err(error) = result {
                    *sink_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(format!("{error:#}"));
                    return Err(error);
                }
                Ok(())
            };
            let ensure_message_started = || -> Result<()> {
                if !stream_started.swap(true, Ordering::Relaxed) {
                    if sink_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .is_some()
                    {
                        return Err(anyhow::anyhow!("agent event sink already failed"));
                    }
                    let result = (sink_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner))(
                        AgentEvent::MessageStart {
                            message: pending_assistant_start.clone(),
                        },
                    );
                    if let Err(error) = result {
                        *sink_error
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(format!("{error:#}"));
                        return Err(error);
                    }
                }
                Ok(())
            };
            let flush_sentinel_buffer = || -> Result<()> {
                let buffered = sentinel_buffer
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                let Some(buffered) = buffered else {
                    return Ok(());
                };
                if !buffered.is_empty() {
                    ensure_message_started()?;
                    let emitted = redactor
                        .map(|r| r.redact_text(&buffered))
                        .unwrap_or(buffered);
                    let result = (sink_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner))(
                        AgentEvent::TextDelta {
                            text: emitted.clone(),
                        },
                    );
                    if let Err(error) = result {
                        *sink_error
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(format!("{error:#}"));
                        return Err(error);
                    }
                    report_streamed(crate::provider::estimate::text_length(&emitted))?;
                }
                Ok(())
            };
            let mut on_text = |text: &str| {
                first_token_at
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_or_insert_with(Instant::now);
                streamed_text.push_str(text);
                if sink_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_some()
                {
                    return Err(anyhow::anyhow!("agent event sink already failed"));
                }
                let maybe_emit = {
                    let mut guard = sentinel_buffer
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(buffer) = guard.as_mut() {
                        buffer.push_str(text);
                        let trimmed = buffer.trim_start();
                        let still_possible_sentinel = trimmed.is_empty()
                            || crate::multi_user::NO_REPLY_SENTINEL.starts_with(trimmed);
                        if still_possible_sentinel {
                            None
                        } else {
                            guard.take()
                        }
                    } else {
                        Some(text.to_owned())
                    }
                };
                let Some(chunk) = maybe_emit else {
                    return Ok(());
                };
                ensure_message_started()?;
                let emitted = redactor.map(|r| r.redact_text(&chunk)).unwrap_or(chunk);
                let result = (sink_ref
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner))(
                    AgentEvent::TextDelta {
                        text: emitted.clone(),
                    },
                );
                if let Err(error) = result {
                    *sink_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(format!("{error:#}"));
                    return Err(error);
                }
                report_streamed(crate::provider::estimate::text_length(&emitted))
            };
            let mut on_stream_event = |event| {
                let deferring_sentinel = sentinel_buffer
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_some();
                if matches!(&event, AssistantStreamEvent::Start) && !deferring_sentinel {
                    ensure_message_started()?;
                }
                if deferring_sentinel
                    && matches!(
                        &event,
                        AssistantStreamEvent::ToolCallStart { .. }
                            | AssistantStreamEvent::ToolCallDelta { .. }
                            | AssistantStreamEvent::ToolCallEnd { .. }
                    )
                {
                    flush_sentinel_buffer()?;
                    ensure_message_started()?;
                }
                match &event {
                    AssistantStreamEvent::Start => {}
                    AssistantStreamEvent::Done { .. } | AssistantStreamEvent::Error { .. } => {
                        stream_terminal.store(true, Ordering::Relaxed)
                    }
                    _ => {
                        first_token_at
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .get_or_insert_with(Instant::now);
                    }
                }
                if deferring_sentinel
                    && matches!(
                        &event,
                        AssistantStreamEvent::Start
                            | AssistantStreamEvent::TextStart { .. }
                            | AssistantStreamEvent::TextDelta { .. }
                            | AssistantStreamEvent::TextEnd { .. }
                            | AssistantStreamEvent::Done { .. }
                    )
                {
                    return Ok(());
                }
                if sink_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_some()
                {
                    return Err(anyhow::anyhow!("agent event sink already failed"));
                }
                let event = match event {
                    AssistantStreamEvent::TextDelta {
                        content_index,
                        delta,
                    } if redactor.is_some() => AssistantStreamEvent::TextDelta {
                        content_index,
                        delta: redactor.expect("checked").redact_text(&delta),
                    },
                    AssistantStreamEvent::ThinkingDelta {
                        content_index,
                        delta,
                    } if redactor.is_some() => AssistantStreamEvent::ThinkingDelta {
                        content_index,
                        delta: redactor.expect("checked").redact_text(&delta),
                    },
                    AssistantStreamEvent::ToolCallStart {
                        content_index,
                        id,
                        name,
                        ..
                    } if is_private_tool(&name) => {
                        private_tool_stream_blocks.insert(content_index);
                        AssistantStreamEvent::ToolCallStart {
                            content_index,
                            id,
                            name,
                            arguments: String::new(),
                        }
                    }
                    AssistantStreamEvent::ToolCallDelta { content_index, .. }
                        if private_tool_stream_blocks.contains(&content_index) =>
                    {
                        return Ok(());
                    }
                    AssistantStreamEvent::ToolCallEnd {
                        content_index,
                        id,
                        name,
                        arguments,
                        ..
                    } if is_private_tool(&name) => {
                        let arguments = if name == vanora_protocol::browser::TOOL_NAME {
                            crate::browser::redact_input(&arguments)
                        } else {
                            crate::computer_use::redact_input(&arguments)
                        };
                        AssistantStreamEvent::ToolCallEnd {
                            content_index,
                            id,
                            name,
                            arguments,
                            arguments_error: None,
                        }
                    }
                    event => event,
                };
                // Text reaches the context count through `on_text`; the reasoning and the
                // arguments a tool call is written with stream only here.
                let streamed_length = match &event {
                    AssistantStreamEvent::ThinkingDelta { delta, .. }
                    | AssistantStreamEvent::ToolCallDelta { delta, .. } => {
                        crate::provider::estimate::text_length(delta)
                    }
                    _ => 0,
                };
                let result = (sink_ref
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner))(
                    AgentEvent::AssistantStream { event },
                );
                if let Err(error) = result {
                    *sink_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(format!("{error:#}"));
                    return Err(error);
                }
                report_streamed(streamed_length)
            };
            loop {
                {
                    let live_request_options = (desktop_request_cancellation.is_some()
                        || browser_request_cancellation.is_some())
                    .then(|| {
                        let mut options = provider
                            .request_options_without_continuation(&observed_request_options);
                        // Live observations are scoped to this request and must not
                        // become part of an opaque checkpoint saved in the session.
                        options.responses_compaction = None;
                        options
                    });
                    let completion_future = provider.complete_with_stream_events(
                        &context_messages,
                        effective_system_prompt.as_ref(),
                        &tool_specs,
                        live_request_options
                            .as_ref()
                            .unwrap_or(&observed_request_options),
                        &mut on_text,
                        &mut on_stream_event,
                    );
                    let observation_revoked = async {
                        tokio::select! {
                            () = wait_for_revocation(desktop_request_cancellation.as_ref()) => (),
                            () = wait_for_revocation(browser_request_cancellation.as_ref()) => (),
                        }
                        // HTTP adapters finish request retries before starting a response stream.
                        if stream_started.load(Ordering::Relaxed) {
                            std::future::pending::<()>().await;
                        }
                    };
                    let response = crate::SessionGoalControl::while_running(live_goals, Box::pin(async {
                        tokio::select! {
                            biased;
                            () = observation_revoked => None,
                            result = completion_future => Some(Some((result, request_started.elapsed()))),
                            _ = cancellation.cancelled() => Some(None),
                        }
                    }), |control| {
                        let mut emit = sink_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        request_clock.apply_commands(control, goal, todos, persist_goal, &mut **emit)
                    }).await?;
                    if let Some(response) = response {
                        break response;
                    }
                }
                // The adapter can retry its serialized payload before the stream starts.
                // Rebuild this request from the transcript after its observation grant ends.
                context_messages = request_view.request_messages(messages);
                if let Some(patch) = &context_projection_patch {
                    request_view.apply_projection_messages(messages, &mut context_messages, patch);
                }

                if multi_user_active {
                    context_messages = std::borrow::Cow::Owned(
                        crate::multi_user::project_room_context_messages(&context_messages, true)
                            .into_owned(),
                    );
                }
                desktop_request_cancellation = None;
                browser_request_cancellation = None;
                desktop_frame = None;
                desktop_accessibility = None;
                desktop_context_generation = None;
                retry_response.take();
            }
        };
        // The request may borrow the transcript; release it before the
        // response is appended.
        drop(context_messages);
        if let Some(error) = sink_error
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return Err(anyhow::anyhow!("agent event sink failed: {error}"));
        }
        let Some((completion, duration)) = completion else {
            if stream_started.load(Ordering::Relaxed) && !stream_terminal.load(Ordering::Relaxed) {
                sink(AgentEvent::AssistantStream {
                    event: AssistantStreamEvent::Error {
                        reason: "aborted".to_owned(),
                        message: "Request was aborted".to_owned(),
                    },
                })?;
            }
            return finish_cancelled(
                messages,
                streamed_text,
                turn,
                stream_started.load(Ordering::Relaxed),
                Some(assistant_timestamp),
                provider,
                Vec::new(),
                persist,
                sink,
            )
            .map(|()| RunPromptOutcome::Completed(true));
        };
        let (retry_error_message, source_error) = match &completion {
            Err(error) => (Some(format!("{error:#}")), Some(error)),
            Ok(completion) if completion.stop_reason.as_deref() == Some("error") => {
                (completion.error_message.clone(), None)
            }
            _ => (None, None),
        };
        let retry_observation = retry_response.take();
        let retry_delay = auto_retry_enabled
            .then(|| {
                retry_error_message.as_deref().and_then(|message| {
                    retry_delay_ms(
                        message,
                        source_error,
                        &retry_observation,
                        retry_attempt.saturating_add(1),
                        retry_policy,
                    )
                })
            })
            .flatten();
        let mut completion = match completion {
            Ok(completion) => completion,
            Err(error) => {
                let aborted = cancellation.is_cancelled();
                Completion {
                    text: streamed_text.clone(),
                    stop_reason: Some(if aborted { "aborted" } else { "error" }.to_owned()),
                    error_message: Some(if aborted {
                        "Request was aborted".to_owned()
                    } else {
                        format!("{error:#}")
                    }),
                    content: if streamed_text.is_empty() {
                        Vec::new()
                    } else {
                        vec![PiAssistantContent::Text(PiTextContent {
                            text: streamed_text.clone(),
                            text_signature: None,
                        })]
                    },
                    ..Completion::default()
                }
            }
        };

        // Preserve a successful provider response if cancellation arrives just
        // after it won the select. The tool-batch boundary records cancellation
        // results for any calls that were consequently skipped.

        let usage = completion.usage.clone();
        let stop_reason = completion.stop_reason.clone();
        let response_id = completion.response_id.clone();
        let error_message = completion.error_message.clone();
        let (provider_id, api, model_id) = provider.history_identity();
        let thinking_level = request_options
            .reasoning
            .map(|level| format!("{level:?}").to_ascii_lowercase());
        let (mut assistant_message, tool_calls) = assistant_message_from_completion(
            &completion,
            provider_id,
            api,
            model_id,
            thinking_level,
            &streamed_text,
            assistant_timestamp,
            Some(duration.as_millis().min(u128::from(u64::MAX)) as u64),
        );
        crate::computer_use::redact_assistant_message(&mut assistant_message);
        crate::browser::redact_assistant_message(&mut assistant_message);
        if let Some(redactor) = redactor {
            redact_assistant_message_secrets(&mut assistant_message, redactor);
        }
        if let (
            Message::Assistant {
                replay: Some(replay),
                ..
            },
            Some(first_token),
        ) = (
            &mut assistant_message,
            first_token_at
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        ) {
            let first_token_ms = first_token
                .saturating_duration_since(request_started)
                .as_millis();
            replay.first_token_ms = Some(first_token_ms.min(u128::from(u64::MAX)) as u64);
        }
        let call_count = tool_calls.len();
        if multi_user_mode != crate::multi_user::SuperAgentTurnMode::SingleUser
            && call_count == 0
            && !matches!(stop_reason.as_deref(), Some("error" | "aborted"))
            && crate::multi_user::is_no_reply_sentinel(&completion.text)
        {
            sink(AgentEvent::TurnEnd {
                turn,
                tool_calls: 0,
                usage,
                stop_reason: Some("silent".to_owned()),
                response_id: None,
                error_message: None,
                message: None,
                tool_results: Vec::new(),
            })?;
            return Ok(RunPromptOutcome::Silent);
        }
        let remaining_sentinel_text = sentinel_buffer
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let recoverable_length = is_recoverable_length(
            provider,
            request_options,
            stop_reason.as_deref(),
            usage.as_ref(),
        );
        let inline_compacted = if inline_compaction_threshold.is_some()
            && desktop_request_cancellation.is_none()
            && browser_request_cancellation.is_none()
            && let Some(compacted) = completion.responses_compaction.take()
            && let Some(response_id) = response_id.as_deref()
        {
            let reason = crate::CompactionReason::Threshold;
            sink(AgentEvent::CompactionStart { reason })?;
            let result = compaction::persist_inline_checkpoint(
                provider,
                messages,
                compacted,
                response_id,
                request_tokens.unwrap_or_default(),
                compaction::estimate_message_tokens(&assistant_message),
                persist,
            );
            let settled = match &result {
                Ok(details) => compaction::CompactionLifecycleEvent::End {
                    reason,
                    details: Some(Box::new(details.clone())),
                    aborted: false,
                    will_retry: false,
                    error_message: None,
                },
                Err(error) => compaction::CompactionLifecycleEvent::End {
                    reason,
                    details: None,
                    aborted: false,
                    will_retry: false,
                    error_message: Some(format!("{error:#}")),
                },
            };
            sink(compaction_lifecycle_event_to_agent_event(
                settled,
                message_entry_ids,
            ))?;
            result?;
            true
        } else {
            false
        };
        let assistant_message_index = messages.len();
        let assistant_event_value = assistant_message.pi_event_value(unix_timestamp_ms())?;
        if !stream_started.swap(true, Ordering::Relaxed) {
            sink(AgentEvent::MessageStart {
                message: pending_assistant_start.clone(),
            })?;
        }
        if let Some(buffered) = remaining_sentinel_text
            && !buffered.is_empty()
        {
            let emitted = redactor
                .map(|r| r.redact_text(&buffered))
                .unwrap_or(buffered);
            sink(AgentEvent::TextDelta { text: emitted })?;
        }
        if let Err(error) = append_message(messages, assistant_message, persist) {
            // The streamed response is complete, but it is not part of the
            // durable transcript. Keep it out of the active context so the next
            // run cannot send content whose session entry ID has no record.
            sink(AgentEvent::MessageEnd {
                message: assistant_event_value.clone(),
            })?;
            sink(AgentEvent::TurnEnd {
                turn,
                tool_calls: 0,
                usage,
                stop_reason: Some("error".to_owned()),
                response_id,
                error_message: Some(format!("Could not persist assistant response: {error:#}")),
                message: Some(assistant_event_value),
                tool_results: Vec::new(),
            })?;
            return Err(error);
        }
        sink(AgentEvent::MessageEnd {
            message: assistant_event_value.clone(),
        })?;
        // What the account's plan has left: the headers this response came with, or what the
        // provider last read from its own endpoint.
        if let Some(quota) = retry_observation
            .response
            .as_ref()
            .and_then(|response| crate::plan_quota_from_headers(&response.headers))
            .or_else(|| provider.plan_quota())
        {
            sink(AgentEvent::PlanQuota { quota })?;
        }
        let response_tokens = usage.as_ref().map_or(0, ProviderUsage::goal_tokens);
        request_clock.account(goal, request_started + duration, response_tokens);
        if matches!(stop_reason.as_deref(), Some("error" | "aborted")) {
            let context_overflow = stop_reason.as_deref() == Some("error")
                && !cancellation.is_cancelled()
                && (retry_observation
                    .response
                    .as_ref()
                    .is_some_and(|response| response.status == 413)
                    || error_message.as_deref().is_some_and(|message| {
                        is_context_overflow_error(message, retry_observation.response.as_ref())
                    }));
            if context_overflow && auto_compaction_enabled && !overflow_recovery_attempted {
                sink(AgentEvent::TurnEnd {
                    turn,
                    tool_calls: 0,
                    usage: usage.clone(),
                    stop_reason: stop_reason.clone(),
                    response_id: response_id.clone(),
                    error_message: error_message.clone(),
                    message: Some(assistant_event_value.clone()),
                    tool_results: Vec::new(),
                })?;
                let outcome = compact_and_retry_overflow(
                    provider,
                    messages,
                    system_prompt,
                    &tool_specs,
                    cancellation,
                    request_options,
                    auto_retry_enabled,
                    retry_policy,
                    compaction_settings,
                    compaction_active,
                    retry_excluded_messages,
                    Some(before_compact_ctx.clone()),
                    &[assistant_message_index],
                    goal,
                    request_goal_id,
                    live_goals,
                    todos,
                    persist_goal,
                    persist,
                    persist_retry_exclusion,
                    &mut overflow_recovery_attempted,
                    message_entry_ids,
                    sink,
                )
                .await?;
                match outcome {
                    OverflowRecoveryOutcome::Retry => {
                        turn = turn.saturating_add(1);
                        continue;
                    }
                    OverflowRecoveryOutcome::Cancelled => {
                        return Ok(RunPromptOutcome::Completed(true));
                    }
                    OverflowRecoveryOutcome::NotCompacted => {
                        return Ok(RunPromptOutcome::Completed(false));
                    }
                }
            }
            if stop_reason.as_deref() == Some("error")
                && !cancellation.is_cancelled()
                && let Some(delay_ms) = retry_delay
            {
                let failed_message_index = messages.len().saturating_sub(1);
                persist_retry_exclusion(failed_message_index, "auto_retry")?;
                retry_excluded_messages.insert(failed_message_index);
                sink(AgentEvent::TurnEnd {
                    turn,
                    tool_calls: 0,
                    usage: usage.clone(),
                    stop_reason: stop_reason.clone(),
                    response_id: response_id.clone(),
                    error_message: error_message.clone(),
                    message: Some(assistant_event_value),
                    tool_results: Vec::new(),
                })?;
                retry_attempt = retry_attempt.saturating_add(1);
                let retry_cancellation = retry_control.begin_retry_delay();
                if let Err(error) = emit_retry_start(
                    sink,
                    retry_attempt,
                    retry_policy.max_retries,
                    delay_ms,
                    error_message
                        .clone()
                        .unwrap_or_else(|| "provider request failed".to_owned()),
                ) {
                    retry_control.clear_retry_delay();
                    return Err(error);
                }
                let delay = async {
                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => 0,
                        _ = retry_cancellation.cancelled() => 1,
                        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => 2,
                    }
                };
                let delay_result = crate::SessionGoalControl::while_running(
                    live_goals,
                    Box::pin(delay),
                    |control| control.apply_pending(goal, todos, persist_goal, sink),
                )
                .await?;
                retry_control.clear_retry_delay();
                match delay_result {
                    0 => {
                        emit_retry_aborted(sink, retry_attempt, "Request was aborted")?;
                        sink(AgentEvent::AgentCancelled)?;
                        return Ok(RunPromptOutcome::Completed(true));
                    }
                    1 => {
                        emit_retry_aborted(sink, retry_attempt, "Retry was aborted")?;
                        return Ok(RunPromptOutcome::Completed(false));
                    }
                    _ => {}
                }
                turn = turn.saturating_add(1);
                sink(AgentEvent::AgentStart)?;
                continue;
            }
            let retry_exhausted = retry_attempt > 0;
            let final_error = retry_exhausted.then(|| error_message.clone()).flatten();
            sink(AgentEvent::TurnEnd {
                turn,
                tool_calls: 0,
                usage,
                stop_reason,
                response_id,
                error_message,
                message: Some(assistant_event_value),
                tool_results: Vec::new(),
            })?;
            if retry_exhausted {
                emit_retry_exhausted(sink, retry_attempt, final_error)?;
            }
            return Ok(RunPromptOutcome::Completed(false));
        }
        if retry_attempt > 0 {
            sink(AgentEvent::AutoRetryEnd {
                success: true,
                attempt: retry_attempt,
                final_error: None,
            })?;
            retry_attempt = 0;
        }
        if call_count == 0 {
            let sync_turn_end_message = plugins
                .is_some_and(|p| p.subscribes(crate::plugins::PluginEventName::TurnEnd))
                .then(|| assistant_event_value.clone());
            sink(AgentEvent::TurnEnd {
                turn,
                tool_calls: 0,
                usage: usage.clone(),
                stop_reason: stop_reason.clone(),
                response_id: response_id.clone(),
                error_message: error_message.clone(),
                message: Some(assistant_event_value),
                tool_results: Vec::new(),
            })?;
            if recoverable_length
                && auto_compaction_enabled
                && !overflow_recovery_attempted
                && !cancellation.is_cancelled()
            {
                let outcome = compact_and_retry_overflow(
                    provider,
                    messages,
                    system_prompt,
                    &tool_specs,
                    cancellation,
                    request_options,
                    auto_retry_enabled,
                    retry_policy,
                    compaction_settings,
                    compaction_active,
                    retry_excluded_messages,
                    Some(before_compact_ctx.clone()),
                    &[assistant_message_index],
                    goal,
                    request_goal_id,
                    live_goals,
                    todos,
                    persist_goal,
                    persist,
                    persist_retry_exclusion,
                    &mut overflow_recovery_attempted,
                    message_entry_ids,
                    sink,
                )
                .await?;
                match outcome {
                    OverflowRecoveryOutcome::Retry => {
                        turn = turn.saturating_add(1);
                        continue;
                    }
                    OverflowRecoveryOutcome::Cancelled => {
                        return Ok(RunPromptOutcome::Completed(true));
                    }
                    OverflowRecoveryOutcome::NotCompacted => {
                        return Ok(RunPromptOutcome::Completed(false));
                    }
                }
            }
            let reported_context_overflow = !inline_compacted
                && stop_reason.as_deref() == Some("stop")
                && usage
                    .as_ref()
                    .is_some_and(|usage| reported_context_usage_exceeds_window(provider, usage));
            let mut compacted_after_reported_overflow = false;
            if reported_context_overflow
                && auto_compaction_enabled
                && !overflow_recovery_attempted
                && !cancellation.is_cancelled()
            {
                overflow_recovery_attempted = true;
                sink(AgentEvent::Warning {
                    message: "The response reported usage above the model context window; compacting the conversation before it continues.".to_owned(),
                })?;
                let events = CompactionGoalEvents::new(sink, message_entry_ids);
                let mut compaction_events = |event| events.compact_event(event);
                let work = compaction::compact_after_overflow(
                    provider,
                    messages,
                    system_prompt,
                    &tool_specs,
                    cancellation,
                    request_options,
                    auto_retry_enabled,
                    retry_policy,
                    compaction_settings,
                    compaction_active,
                    retry_excluded_messages,
                    Some(before_compact_ctx.clone()),
                    persist,
                    false,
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
                        compacted_after_reported_overflow = true;
                    }
                    compaction::CompactionOutcome::Cancelled => {
                        sink(AgentEvent::AgentCancelled)?;
                        return Ok(RunPromptOutcome::Completed(true));
                    }
                    compaction::CompactionOutcome::Unchanged => sink(AgentEvent::Warning {
                        message: "The context usage exceeded the model window, but there was no conversation context to compact.".to_owned(),
                    })?,
                }
            }
            // Pi checks the automatic-compaction threshold after a completed
            // agent run as well as before the next provider request. This
            // persists a checkpoint immediately when the final response
            // crosses the threshold and no queued prompt starts another run.
            if !compacted_after_reported_overflow {
                let events = CompactionGoalEvents::new(sink, message_entry_ids);
                let mut compaction_events = |event| events.compact_event(event);
                let mut unused_view = None;
                let work = compaction::compact_if_needed(
                    auto_compaction_enabled,
                    provider,
                    messages,
                    system_prompt,
                    &tool_specs,
                    cancellation,
                    request_options,
                    auto_retry_enabled,
                    retry_policy,
                    compaction_settings,
                    compaction_trigger_percent,
                    compaction_active,
                    retry_excluded_messages,
                    Some(before_compact_ctx.clone()),
                    persist,
                    &mut compaction_events,
                    &mut unused_view,
                );
                let compaction = events
                    .wait(
                        Box::pin(work),
                        live_goals,
                        goal,
                        request_goal_id,
                        todos,
                        persist_goal,
                    )
                    .await?;
                match compaction {
                    compaction::CompactionOutcome::Unchanged
                    | compaction::CompactionOutcome::Compacted(_) => {}
                    compaction::CompactionOutcome::Cancelled => {
                        sink(AgentEvent::AgentCancelled)?;
                        return Ok(RunPromptOutcome::Completed(true));
                    }
                }
            }
            enforce_goal_budget(goal, todos, messages, persist, persist_goal, sink)?;
            if let Some((plugins, turn_end_msg)) = plugins.zip(sync_turn_end_message) {
                plugins
                    .bus_with_actions(plugin_actions.cloned())
                    .session_event(
                        crate::plugins::PluginEventName::TurnEnd,
                        serde_json::json!({
                            "turnIndex": turn.saturating_sub(1),
                            "message": turn_end_msg,
                            "toolResults": [],
                        }),
                        tool_dir,
                        session_id,
                    )
                    .await;
            }
            if let Some(pending) = pending_switch
                && pending.has_pending()
                && queued_for_turn.is_empty()
                && pending_wire_messages.is_empty()
                && queue.is_some_and(AgentQueueHandle::has_pending)
            {
                return Ok(RunPromptOutcome::PendingSwitch {
                    next_turn: turn.saturating_add(1),
                    allow_follow_up: true,
                });
            }
            if let Some(queue) = queue {
                // Select once for this turn, including in OneAtATime mode.
                loop {
                    queued_for_turn = queue
                        .take_inputs_for_turn(
                            true,
                            image_resize_options(provider, auto_resize_images),
                            cancellation,
                        )
                        .await?;
                    if queued_for_turn.is_empty() {
                        break;
                    }
                    if queued_for_turn
                        .iter()
                        .all(|input| input.intent == vanora_protocol::MessageIntent::ChatOnly)
                    {
                        for input in queued_for_turn.drain(..) {
                            let message = input.into_message_with_class(Some(
                                vanora_protocol::RoomMessageClass::Chitchat,
                            ));
                            append_message(messages, message.clone(), persist)?;
                            emit_message_start_end(&message, sink)?;
                        }
                        continue;
                    }
                    turn = turn.saturating_add(1);
                    break;
                }
                if !queued_for_turn.is_empty() {
                    continue;
                }
                if cancellation.is_cancelled() {
                    sink(AgentEvent::AgentCancelled)?;
                    return Ok(RunPromptOutcome::Completed(true));
                }
            }
            return Ok(RunPromptOutcome::Completed(false));
        }

        if let Some(workspace_undo) = workspace_undo.as_deref_mut() {
            workspace_undo.wait_for_start().await?;
        }
        *subagent_config
            .fork_messages
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            if tool_calls.iter().any(tool_call_requests_subagent_fork) {
                Some(messages.clone())
            } else {
                None
            };
        let mut tool_result_values = Vec::new();
        let mut overflow_recovery_indices = if recoverable_length {
            vec![assistant_message_index]
        } else {
            Vec::new()
        };
        let has_sequential_tool = tool_calls.iter().any(|call| {
            tool_specs.iter().any(|tool| {
                tool.name == call.name && tool.execution_mode == Some(ToolExecutionMode::Sequential)
            })
        });
        let parallel_tool_batch = tool_execution_mode == ToolExecutionMode::Parallel
            && !has_sequential_tool
            && tool_calls.iter().all(|call| {
                matches!(
                    call.name.as_str(),
                    "read"
                        | "grep"
                        | "find"
                        | "ls"
                        | "write"
                        | "edit"
                        | "bash"
                        | "write_stdin"
                        | "ask"
                        | "web_fetch"
                        | "web_search"
                ) && (call.name != "bash"
                    || tools::bash_desktop_session_id(&call.input).is_ok_and(|id| id.is_none()))
                    || call.name.starts_with("mcp__")
            });
        // The budget is checked before each tool execution, but the wrap-up
        // developer message waits until the turn's tool results exist.
        let mut limited_goal = None;
        if stop_reason.as_deref() == Some("length") {
            // Reject the entire truncated call batch before dispatch selection.
            // Streaming parsers can salvage a complete-looking call from a
            // length-stopped response, but Pi never executes those calls.
            for (index, call) in tool_calls.iter().enumerate() {
                if cancellation.is_cancelled() {
                    finish_cancelled_tool_batch(
                        messages,
                        &tool_calls,
                        index,
                        false,
                        None,
                        turn,
                        provider,
                        call_count,
                        usage.clone(),
                        stop_reason.clone(),
                        response_id.clone(),
                        error_message.clone(),
                        assistant_event_value.clone(),
                        &mut tool_result_values,
                        persist,
                        sink,
                    )?;
                    return Ok(RunPromptOutcome::Completed(true));
                }

                let (input, arguments_error) = crate::browser::recorded_call(call);
                sink(AgentEvent::ToolCallStart {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input,
                    arguments_error,
                })?;
                let content = format!(
                    "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
                    call.name
                );
                sink(AgentEvent::ToolCallEnd {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    content: content.clone(),
                    is_error: true,
                    details: None,
                    duration_ms: None,
                })?;
                let value = append_tool_result_message(
                    messages,
                    tool_result_message(call, content, true, None),
                    persist,
                    sink,
                )?;
                tool_result_values.push(value);
                if recoverable_length {
                    overflow_recovery_indices.push(messages.len().saturating_sub(1));
                }
            }
        } else if parallel_tool_batch {
            if let Some(settings) = session_permissions.as_mut() {
                settings.refresh(
                    permissions,
                    session_allowed_tools,
                    tool_dir,
                    tool_workspace,
                    command_executor,
                );
            }
            if limit_goal_at_budget(goal, todos, persist_goal, sink)? {
                limited_goal = goal.current().map(|goal| goal.id);
            }
            let mut tool_clock = GoalWorkClock::new(request_goal_id, Instant::now());
            let sink_ref = Mutex::new(&mut *sink);
            let emit = |event| {
                (sink_ref
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner))(event)
            };
            let mut batch_emit = emit;
            let batch = execute_parallel_tool_batch(
                &tool_calls,
                &request_tool_names,
                tool_dir,
                tool_workspace,
                command_executor,
                mcp,
                permissions,
                reviewer,
                interaction,
                queue,
                session_allowed_tools,
                cancellation,
                image_resize_options(provider, auto_resize_images),
                plugins,
                session_id,
                plugin_actions,
                redactor,
                messages,
                &mut tool_result_values,
                persist,
                &mut batch_emit,
            );
            let batch_outcome =
                crate::SessionGoalControl::while_running(live_goals, Box::pin(batch), |control| {
                    tool_clock.apply_commands(control, goal, todos, persist_goal, &mut { emit })
                })
                .await?;
            record_review_usage(
                reviewer,
                provider,
                goal,
                request_goal_id,
                persist_review_usage,
            )?;
            let (cancelled, batch_tool_tokens) = batch_outcome?;
            tool_clock.account(goal, Instant::now(), batch_tool_tokens);
            if cancelled {
                finish_cancelled_after_tool_turn(
                    messages,
                    turn,
                    call_count,
                    provider,
                    usage,
                    stop_reason,
                    response_id,
                    error_message,
                    assistant_event_value,
                    tool_result_values,
                    persist,
                    sink,
                )?;
                return Ok(RunPromptOutcome::Completed(true));
            }
        } else {
            for (index, call) in tool_calls.iter().enumerate() {
                if let Some(settings) = session_permissions.as_mut() {
                    settings.refresh(
                        permissions,
                        session_allowed_tools,
                        tool_dir,
                        tool_workspace,
                        command_executor,
                    );
                }
                if cancellation.is_cancelled() {
                    finish_cancelled_tool_batch(
                        messages,
                        &tool_calls,
                        index,
                        false,
                        None,
                        turn,
                        provider,
                        call_count,
                        usage.clone(),
                        stop_reason.clone(),
                        response_id.clone(),
                        error_message.clone(),
                        assistant_event_value.clone(),
                        &mut tool_result_values,
                        persist,
                        sink,
                    )?;
                    return Ok(RunPromptOutcome::Completed(true));
                }

                let (input, arguments_error) = crate::browser::recorded_call(call);
                sink(AgentEvent::ToolCallStart {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input,
                    arguments_error,
                })?;

                if call.name == "goal" && call.input["action"] != "get" && request_goal_changed() {
                    let content = "The user changed the goal during this request. Read the current goal before updating it.".to_owned();
                    sink(AgentEvent::ToolCallEnd {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        content: content.clone(),
                        is_error: true,
                        details: None,
                        duration_ms: None,
                    })?;
                    let value = append_tool_result_message(
                        messages,
                        tool_result_message(call, content, true, None),
                        persist,
                        sink,
                    )?;
                    tool_result_values.push(value);
                    continue;
                }
                if !request_tool_names.contains(&call.name) {
                    let content = format!("Tool \"{}\" not found", call.name);
                    sink(AgentEvent::ToolCallEnd {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        content: content.clone(),
                        is_error: true,
                        details: None,
                        duration_ms: None,
                    })?;
                    let value = append_tool_result_message(
                        messages,
                        tool_result_message(call, content, true, None),
                        persist,
                        sink,
                    )?;
                    tool_result_values.push(value);
                    continue;
                }

                if let Some(content) = call.arguments_error_message() {
                    let content = if is_private_tool(&call.name) {
                        format!("Invalid arguments for {}.", call.name)
                    } else {
                        content
                    };
                    sink(AgentEvent::ToolCallEnd {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        content: content.clone(),
                        is_error: true,
                        details: None,
                        duration_ms: None,
                    })?;
                    let value = append_tool_result_message(
                        messages,
                        tool_result_message(call, content, true, None),
                        persist,
                        sink,
                    )?;
                    tool_result_values.push(value);
                    continue;
                }

                if call.name == vanora_protocol::browser::TOOL_NAME
                    && let (Some(browser), Some(lifetime)) = (browser, browser_lifetime.as_ref())
                {
                    use vanora_protocol::browser::{ErrorCode, Failure, Request};

                    let started_at = Instant::now();
                    let mut tool_clock = GoalWorkClock::new(request_goal_id, started_at);
                    let cancelled =
                        || Failure::new(ErrorCode::Cancelled, "The browser action was cancelled.");
                    let work = async {
                        let authorization = tokio::select! {
                            biased;
                            () = lifetime.cancelled() => Err(cancelled()),
                            () = cancellation.cancelled() => Err(cancelled()),
                            authorized = tools::authorize(
                                call,
                                tool_dir,
                                permissions,
                                interaction,
                                session_allowed_tools,
                                cancellation,
                                reviewer,
                            ) => authorized.map_err(|_| Failure::new(
                                ErrorCode::PermissionDenied,
                                "The current session policy denied the browser action.",
                            )),
                        };
                        match authorization {
                            Ok(authorized) => {
                                authorized.observe_action(cancellation).await;
                                match serde_json::from_value::<Request>(
                                    authorized.call().input.clone(),
                                ) {
                                    Ok(request) => {
                                        if request.is_mutating() {
                                            let target = crate::browser::request_tab(&request);
                                            browser_observations.retain(|(_, observation, _)| {
                                                observation
                                                    .tab_id
                                                    .as_deref()
                                                    .is_some_and(|id| Some(id) != target)
                                            });
                                        }
                                        Box::pin(browser.execute(request, lifetime, cancellation))
                                            .await
                                    }
                                    Err(_) => Err(Failure::new(
                                        ErrorCode::InvalidRequest,
                                        "Invalid browser action parameters.",
                                    )),
                                }
                            }
                            Err(error) => Err(error),
                        }
                    };
                    let result = crate::SessionGoalControl::while_running(
                        live_goals,
                        Box::pin(work),
                        |control| {
                            tool_clock.apply_commands(control, goal, todos, persist_goal, sink)
                        },
                    )
                    .await?;
                    record_review_usage(
                        reviewer,
                        provider,
                        goal,
                        request_goal_id,
                        persist_review_usage,
                    )?;
                    let (details, is_error) = match result {
                        Ok((reply, lifetime)) => {
                            let (details, observation) = crate::browser::split_reply(reply);
                            if let Some(observation) = observation {
                                // Keep a bounded set of observations for this batch only.
                                if browser_observations.len() == 4 {
                                    browser_observations.remove(0);
                                }
                                browser_observations.push((call.id.clone(), observation, lifetime));
                            }
                            (details, false)
                        }
                        Err(error) => (crate::browser::failure_details(error), true),
                    };
                    let duration_ms =
                        Some(started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
                    tool_clock.account(goal, Instant::now(), 0);
                    let content = details.to_string();
                    sink(AgentEvent::ToolCallEnd {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        content: content.clone(),
                        is_error,
                        details: Some(details.clone()),
                        duration_ms,
                    })?;
                    let message = tool_result_message_with_details(
                        call,
                        content,
                        is_error,
                        duration_ms,
                        details,
                    );
                    let value = append_tool_result_message(messages, message, persist, sink)?;
                    tool_result_values.push(value);
                    continue;
                }

                if call.name == crate::computer_use::TOOL_NAME
                    && let Some(desktop) = desktop.as_mut()
                {
                    use vanora_protocol::computer_use::{ErrorCode, Failure, Reply};

                    let started_at = Instant::now();
                    let mut tool_clock = GoalWorkClock::new(request_goal_id, started_at);
                    let interaction = interaction.map(|client| client.for_tool_call(&call.id));
                    let interaction = interaction.as_ref();
                    let generation = if call.input["action"] == "open" {
                        // Opening a grant always starts a new observation lifetime.
                        Some(0)
                    } else {
                        desktop.observation_generation()
                    };
                    let work = async {
                        let output = match tools::authorize(
                            call,
                            tool_dir,
                            permissions,
                            interaction,
                            session_allowed_tools,
                            cancellation,
                            reviewer,
                        )
                        .await
                        {
                            Ok(authorized)
                                if desktop_export && call.input["action"] == "export" =>
                            {
                                authorized.observe_action(cancellation).await;
                                match desktop
                                    .export_frame(
                                        &authorized.call().input,
                                        crate::computer_use::ExportContext {
                                            workspace: tool_workspace,
                                            workspace_path: tool_dir,
                                            permissions,
                                            session_allowed_tools,
                                            interaction,
                                            cancellation,
                                        },
                                    )
                                    .await
                                {
                                    Ok(details) => (details, None, false),
                                    Err(error) => crate::computer_use::split_reply(
                                        Reply::Error { error },
                                        false,
                                    )?,
                                }
                            }
                            Ok(authorized) => {
                                authorized.observe_action(cancellation).await;
                                let input = &authorized.call().input;
                                let reply = desktop
                                    .execute(
                                        input,
                                        cancellation,
                                        interaction,
                                        provider.model_image_resize(),
                                    )
                                    .await;
                                if input["action"] == "observe"
                                    && input["crop"].is_null()
                                    && matches!(&reply, Reply::Error { error } if error.code == ErrorCode::CaptureUnavailable)
                                {
                                    // A full capture failure also invalidates the preceding UI tree.
                                    desktop_accessibility = None;
                                }
                                crate::computer_use::split_reply(
                                    reply,
                                    input["action"] == "status",
                                )?
                            }
                            Err(error) => crate::computer_use::split_reply(
                                Reply::Error {
                                    error: Failure::new(
                                        ErrorCode::PermissionDenied,
                                        error.to_string(),
                                    ),
                                },
                                false,
                            )?,
                        };
                        Ok::<_, anyhow::Error>(output)
                    };
                    let (details, observation, is_error) =
                        crate::SessionGoalControl::while_running(
                            live_goals,
                            Box::pin(work),
                            |control| {
                                tool_clock.apply_commands(control, goal, todos, persist_goal, sink)
                            },
                        )
                        .await??;
                    match call.input["action"].as_str() {
                        Some("open" | "close" | "select" | "act" | "invoke") => {
                            desktop_frame = None;
                            desktop_accessibility = None;
                        }
                        Some("accessibility") => desktop_accessibility = None,
                        _ => {}
                    }
                    if let Some(observation) = observation
                        && generation.is_some()
                        && generation == desktop.observation_generation()
                    {
                        if desktop_context_generation != generation {
                            desktop_frame = None;
                            desktop_accessibility = None;
                            desktop_context_generation = generation;
                        }
                        match observation {
                            frame @ PiInputContent::Image(_) => {
                                desktop_frame = Some((call.id.clone(), frame));
                            }
                            tree @ PiInputContent::Text(_) => {
                                desktop_accessibility = Some((call.id.clone(), tree));
                            }
                        }
                    }
                    let duration_ms =
                        Some(started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
                    tool_clock.account(goal, Instant::now(), 0);
                    let content = details.to_string();
                    sink(AgentEvent::ToolCallEnd {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        content: content.clone(),
                        is_error,
                        details: Some(details.clone()),
                        duration_ms,
                    })?;
                    let message = tool_result_message_with_details(
                        call,
                        content,
                        is_error,
                        duration_ms,
                        details,
                    );
                    let value = append_tool_result_message(messages, message, persist, sink)?;
                    tool_result_values.push(value);
                    continue;
                }

                if call.name == "tool_search" {
                    let started_at = Instant::now();
                    let mut tool_clock = GoalWorkClock::new(request_goal_id, started_at);
                    let authorization = tools::authorize(
                        call,
                        tool_dir,
                        permissions,
                        interaction,
                        session_allowed_tools,
                        cancellation,
                        reviewer,
                    );
                    let search = match crate::SessionGoalControl::while_running(
                        live_goals,
                        Box::pin(authorization),
                        |control| {
                            tool_clock.apply_commands(control, goal, todos, persist_goal, sink)
                        },
                    )
                    .await?
                    {
                        Ok(authorized) => search_and_load_tools(
                            &authorized.call().input,
                            &mut tool_specs,
                            &request_tool_names,
                            &catalog.deferred,
                        ),
                        Err(error) => Err(error.context("tool permission error")),
                    };
                    let (content, loaded, is_error) = match search {
                        Ok((content, loaded)) => (content, loaded, false),
                        Err(error) => (format!("tool error: {error:#}"), Vec::new(), true),
                    };
                    let duration_ms =
                        Some(started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
                    tool_clock.account(goal, Instant::now(), 0);
                    let details = serde_json::json!({"loaded": loaded});
                    sink(AgentEvent::ToolCallEnd {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        content: content.clone(),
                        is_error,
                        details: Some(details.clone()),
                        duration_ms,
                    })?;
                    let message = tool_result_message_with_details(
                        call,
                        content,
                        is_error,
                        duration_ms,
                        details,
                    );
                    let value = append_tool_result_message(messages, message, persist, sink)?;
                    tool_result_values.push(value);
                    continue;
                }

                if limit_goal_at_budget(goal, todos, persist_goal, sink)? {
                    limited_goal = goal.current().map(|goal| goal.id);
                }
                let previous_goal = goal.clone();
                let previous_todos = todos.clone();
                let tool_started_at = Instant::now();
                let mut tool_clock = GoalWorkClock::new(request_goal_id, tool_started_at);
                let mut tool_execution_started_at = None;
                let settles_before_cancel = settles_before_cancel(call);
                // A running script owns a draft of the goal. User changes commit to the
                // session immediately and invalidate any write based on the old draft.
                let mut tool_goal = goal.clone();
                let mut committed_goal = false;
                let result = {
                    let access = Mutex::new((
                        &mut *goal,
                        &mut *persist_goal,
                        &mut *sink,
                        previous_todos.clone(),
                    ));
                    let mut save_tool_goal = |updated: &GoalState| {
                        if request_goal_changed() {
                            anyhow::bail!("the user changed the goal during this request");
                        }
                        let mut access = access
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let updated = access
                            .0
                            .reconcile_script_update(&previous_goal, updated.clone())?;
                        (access.1)(&updated)?;
                        *access.0 = updated;
                        committed_goal = true;
                        Ok(())
                    };
                    let mut emit_tool = |mut event: AgentEvent| {
                        let mut access = access
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let AgentEvent::GoalTodoStateChanged { goal, todos } = &mut event {
                            *goal = access.0.clone();
                            access.3.clone_from(todos);
                        }
                        (access.2)(event)
                    };
                    // Keep the combined tool future off the worker's already deep prompt stack.
                    let mut tool_execution = Box::pin(tools::execute(tools::ToolExecuteContext {
                        call,
                        root: tool_dir,
                        workspace: tool_workspace,
                        command_executor,
                        desktop: desktop.as_ref(),
                        permissions,
                        reviewer,
                        interaction,
                        queue,
                        session_allowed_tools,
                        mcp,
                        goal: &mut tool_goal,
                        todos,
                        persist_goal: &mut save_tool_goal,
                        persist_todos: &mut persist_todos,
                        publish_preview: publish_preview.as_deref_mut(),
                        persist_plan: &mut persist_plan,
                        emit_event: &mut emit_tool,
                        codemode_store,
                        workflows,
                        persist_codemode_store: &mut persist_codemode_store,
                        subagent_config,
                        background_subagents,
                        cancellation,
                        allowed_tools,
                        model_image_resize: image_resize_options(provider, auto_resize_images),
                        execution_started_at: &mut tool_execution_started_at,
                        plugins,
                        session_id,
                        session_search,
                        plugin_actions: plugin_actions.cloned(),
                        multi_user_mode,
                    }));
                    let work = async {
                        if settles_before_cancel {
                            // Bash returns output collected before Abort. File mutations
                            // wait for an in-flight write to settle so their per-path lock
                            // remains held, then report the cancellation at the safe boundary.
                            Some(tool_execution.await)
                        } else {
                            tokio::select! {
                                biased;
                                _ = cancellation.cancelled() => None,
                                result = &mut tool_execution => Some(result),
                            }
                        }
                    };
                    crate::SessionGoalControl::while_running(
                        live_goals,
                        Box::pin(work),
                        |control| {
                            let mut access = access
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let (goal, save, emit, last_todos) = &mut *access;
                            tool_clock.apply_commands(control, goal, last_todos, *save, *emit)
                        },
                    )
                    .await?
                };
                if !committed_goal && !request_goal_changed() && tool_goal != previous_goal {
                    *goal = goal.reconcile_script_update(&previous_goal, tool_goal)?;
                }
                record_review_usage(
                    reviewer,
                    provider,
                    goal,
                    request_goal_id,
                    persist_review_usage,
                )?;
                let tool_elapsed = tool_started_at.elapsed();
                let Some(mut result) = result else {
                    tool_clock.account(goal, tool_started_at + tool_elapsed, 0);
                    let duration_ms = tool_execution_started_at.map(|started_at| {
                        started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
                    });
                    finish_cancelled_tool_batch(
                        messages,
                        &tool_calls,
                        index,
                        true,
                        duration_ms,
                        turn,
                        provider,
                        call_count,
                        usage.clone(),
                        stop_reason.clone(),
                        response_id.clone(),
                        error_message.clone(),
                        assistant_event_value.clone(),
                        &mut tool_result_values,
                        persist,
                        sink,
                    )?;
                    return Ok(RunPromptOutcome::Completed(true));
                };
                let tool_tokens = result.usage.as_ref().map_or(0, ProviderUsage::goal_tokens);
                if call.name != "goal" {
                    tool_clock.account(goal, tool_started_at + tool_elapsed, tool_tokens);
                }

                if let Some(plugins) = plugins {
                    let mut payload = serde_json::json!({
                        "toolCallId": call.id,
                        "toolName": call.name,
                        "input": call.input,
                        "content": result.content,
                        "details": result.details,
                        "isError": result.is_error,
                    });
                    if let Err(error) = plugins
                        .bus_with_actions(plugin_actions.cloned())
                        .tool_result(&mut payload, tool_dir, session_id)
                        .await
                    {
                        eprintln!("vanora: plugin tool_result failed: {error:#}");
                    } else {
                        result.details = payload
                            .get("details")
                            .cloned()
                            .filter(|details| !details.is_null());
                        result.is_error = payload
                            .get("isError")
                            .and_then(Value::as_bool)
                            .unwrap_or(result.is_error);
                        if let Some(content) = payload.get("content").and_then(Value::as_str)
                            && content != result.content
                        {
                            result.content = content.to_owned();
                            result = tools::finalize_tool_result(result);
                        }
                    }
                }

                let duration_ms = tool_execution_started_at.map(|started_at| {
                    started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
                });

                // Goal state is independent session data rather than conversation
                // text. Roll back an in-memory update if the durable append fails,
                // then report the failure to the model as the tool result.
                let mut state_persisted = false;
                if call.name == "goal" && request_goal_changed() && call.input["action"] != "get" {
                    result.content = "The user changed the goal during this request. Read the current goal before updating it.".to_owned();
                    result.is_error = true;
                } else if call.name == "goal" && *goal != previous_goal {
                    match persist_goal(goal) {
                        Ok(()) => {
                            state_persisted = true;
                            goal.mark_persisted();
                        }
                        Err(error) => {
                            *goal = previous_goal;
                            result.content =
                                format!("tool error: could not persist goal state: {error:#}");
                            result.is_error = true;
                        }
                    }
                }
                if call.name == "goal" && !request_goal_changed() {
                    // A model-created goal starts accounting with the creating tool.
                    tool_clock.goal_id = goal.active().map(|goal| goal.id);
                    tool_clock.account(goal, tool_started_at + tool_elapsed, tool_tokens);
                }
                if call.name == "todo" && *todos != previous_todos {
                    match persist_todos(todos) {
                        Ok(()) => state_persisted = true,
                        Err(error) => {
                            *todos = previous_todos;
                            result.content =
                                format!("tool error: could not persist TODO state: {error:#}");
                            result.is_error = true;
                        }
                    }
                }
                if state_persisted {
                    sink(AgentEvent::GoalTodoStateChanged {
                        goal: goal.clone(),
                        todos: todos.clone(),
                    })?;
                }

                if let Some(redactor) = redactor {
                    redact_tool_result_secrets(&mut result, redactor);
                }

                sink(AgentEvent::ToolCallEnd {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    content: result.content.clone(),
                    is_error: result.is_error,
                    details: result.details.clone(),
                    duration_ms,
                })?;
                let value = append_tool_result_message(
                    messages,
                    tool_result_message_with_blocks_and_details(
                        call,
                        result.content,
                        result.is_error,
                        duration_ms,
                        result.content_blocks,
                        result.ordered_content,
                        result.details,
                        result.usage,
                    ),
                    persist,
                    sink,
                )?;
                tool_result_values.push(value);
            }
        }

        if goal.current().is_some_and(|current| {
            Some(current.id) == limited_goal
                && current.status == crate::goal::GoalStatus::BudgetLimited
        }) {
            append_goal_budget_wrap_up(goal, messages, persist)?;
        } else {
            enforce_goal_budget(goal, todos, messages, persist, persist_goal, sink)?;
        }

        if cancellation.is_cancelled() {
            finish_cancelled_after_tool_turn(
                messages,
                turn,
                call_count,
                provider,
                usage,
                stop_reason,
                response_id,
                error_message,
                assistant_event_value,
                tool_result_values,
                persist,
                sink,
            )?;
            return Ok(RunPromptOutcome::Completed(true));
        }

        let goal_blocked = !request_goal_changed() && goal.note_tool_turn(&tool_result_values);
        if goal_blocked {
            persist_goal(goal)?;
            goal.mark_persisted();
            sink(AgentEvent::GoalTodoStateChanged {
                goal: goal.clone(),
                todos: todos.clone(),
            })?;
        }
        sink(AgentEvent::TurnEnd {
            turn,
            tool_calls: call_count,
            usage: usage.clone(),
            stop_reason: stop_reason.clone(),
            response_id: response_id.clone(),
            error_message: error_message.clone(),
            message: Some(assistant_event_value),
            tool_results: tool_result_values,
        })?;
        if goal_blocked {
            return Ok(RunPromptOutcome::Completed(false));
        }
        if recoverable_length
            && auto_compaction_enabled
            && !overflow_recovery_attempted
            && !cancellation.is_cancelled()
        {
            let outcome = compact_and_retry_overflow(
                provider,
                messages,
                system_prompt,
                &tool_specs,
                cancellation,
                request_options,
                auto_retry_enabled,
                retry_policy,
                compaction_settings,
                compaction_active,
                retry_excluded_messages,
                Some(before_compact_ctx.clone()),
                &overflow_recovery_indices,
                goal,
                request_goal_id,
                live_goals,
                todos,
                persist_goal,
                persist,
                persist_retry_exclusion,
                &mut overflow_recovery_attempted,
                message_entry_ids,
                sink,
            )
            .await?;
            match outcome {
                OverflowRecoveryOutcome::Retry => {
                    turn = turn.saturating_add(1);
                    continue;
                }
                OverflowRecoveryOutcome::Cancelled => return Ok(RunPromptOutcome::Completed(true)),
                OverflowRecoveryOutcome::NotCompacted => {
                    return Ok(RunPromptOutcome::Completed(false));
                }
            }
        }
        turn = turn.saturating_add(1);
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
    (
        Message::Assistant {
            text,
            tool_calls: tool_calls.clone(),
            usage: completion.usage.clone(),
            stop_reason: completion.stop_reason.clone(),
            response_id: completion.response_id.clone(),
            replay: Some(replay),
        },
        tool_calls,
    )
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
    message_entry_ids: &[crate::EntryId],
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
pub(crate) fn current_model_tool_specs(
    messages: &[Message],
    mcp: &McpClientManager,
    plugins: Option<&PluginManager>,
    allowed_tools: Option<&HashSet<String>>,
    codemode_mode: CodeModeMode,
    codemode_inline_budget: Option<usize>,
    session_search_enabled: bool,
) -> Result<Vec<crate::model::ToolSpec>> {
    let catalog = ModelToolCatalog::new(
        mcp,
        plugins,
        allowed_tools,
        codemode_mode,
        session_search_enabled,
        false,
    )?;
    Ok(
        catalog.visible(messages, mcp, codemode_inline_budget, false, false, |_| {
            false
        }),
    )
}

/// Exposure changes the request only. Dispatch still enforces the advertised set and permissions.
pub(crate) struct ModelToolCatalog {
    direct: Vec<crate::model::ToolSpec>,
    deferred: Vec<crate::model::ToolSpec>,
    write_stdin: Option<crate::model::ToolSpec>,
    exit_plan_mode: Option<crate::model::ToolSpec>,
    compact: bool,
    codemode_mode: CodeModeMode,
    codemode_tools: Vec<ToolSpec>,
}

// Short use cases tell the model when a deferred schema is worth loading.
const DEFERRED_TOOL_HINTS: &[(&str, &str)] = &[
    (
        crate::action_review::TOOL_NAME,
        "independently assess a proposed action or inspect recent reviews",
    ),
    ("lsp", "resolve symbol definitions, references, or types"),
    (
        "lsp_diagnostics",
        "get language-server diagnostics for specific files",
    ),
    ("todo", "track progress on a multi-step task"),
    (
        "goal",
        "track a substantial, verifiable outcome across turns",
    ),
    (
        "ask",
        "request a user decision or clarification before ending the turn, even when independent work can continue",
    ),
    (
        "agent",
        "delegate independent work together in one tasks batch when permitted",
    ),
    ("list_agents", "find a suitable subagent role"),
    (
        "workflow",
        "coordinate multi-stage exploration, implementation, and verification across subagents",
    ),
    ("team_session_list", "find teammates for coordination"),
    (
        "codemode",
        "combine tool calls or aggregate results inside JavaScript",
    ),
    (
        "session_search",
        "recover prior conversation context in this workspace",
    ),
    ("web_search", "find current public information"),
    ("web_fetch", "read a known URL"),
    ("create_preview", "publish an interactive HTML preview"),
    ("browser", "test or inspect a live web UI"),
    ("computer_use", "operate an authorized desktop"),
    ("host_tasks", "coordinate with the connected Host"),
];

impl ModelToolCatalog {
    pub(crate) fn new(
        mcp: &McpClientManager,
        plugins: Option<&PluginManager>,
        allowed_tools: Option<&HashSet<String>>,
        codemode_mode: CodeModeMode,
        session_search_enabled: bool,
        compact: bool,
    ) -> Result<Self> {
        let definitions =
            tools::definitions_for_with_plugins(allowed_tools, plugins, session_search_enabled)?;
        let scripts_only = codemode_mode == CodeModeMode::Only
            && definitions.iter().any(|tool| tool.name == "codemode");
        let compact = compact && allowed_tools.is_none() && !scripts_only;
        let codemode_tools = if scripts_only {
            let mut listed = tools::definitions_for(allowed_tools)?;
            listed.extend(
                mcp.definitions()
                    .iter()
                    .filter(|tool| allowed_tools.is_none_or(|allowed| allowed.contains(&tool.name)))
                    .cloned(),
            );
            listed.retain(|tool| tools::is_codemode_tool(&tool.name));
            listed
        } else {
            mcp.codemode_definitions()
                .into_iter()
                .filter(|tool| allowed_tools.is_none_or(|allowed| allowed.contains(&tool.name)))
                .collect()
        };
        let mut catalog = Self {
            direct: Vec::new(),
            deferred: Vec::new(),
            write_stdin: None,
            exit_plan_mode: None,
            compact,
            codemode_mode,
            codemode_tools,
        };
        let mut search = None;
        for tool in definitions {
            match tool.name.as_str() {
                "tool_search" => search = Some(tool),
                crate::html_preview::TOOL_NAME => {}
                "write_stdin" if compact => catalog.write_stdin = Some(tool),
                "exit_plan_mode" if compact => catalog.exit_plan_mode = Some(tool),
                "read" | "bash" | "edit" | "write" | "grep" | "find" => catalog.direct.push(tool),
                _ if plugins.is_some_and(|plugins| {
                    plugins
                        .tools()
                        .any(|plugin_tool| plugin_tool.name == tool.name)
                }) =>
                {
                    catalog.direct.push(tool)
                }
                _ => catalog.add_optional(tool),
            }
        }
        catalog.direct.extend(
            mcp.direct_definitions()
                .into_iter()
                .filter(|tool| allowed_tools.is_none_or(|allowed| allowed.contains(&tool.name))),
        );
        let searchable_mcp = mcp
            .searchable_definitions()
            .into_iter()
            .filter(|tool| allowed_tools.is_none_or(|allowed| allowed.contains(&tool.name)))
            .collect::<Vec<_>>();
        let mcp_search_enabled = !searchable_mcp.is_empty()
            && (mcp.has_deferred_tools()
                || allowed_tools.is_some_and(|allowed| allowed.contains("tool_search")));
        if mcp_search_enabled || !compact {
            catalog.deferred.extend(searchable_mcp);
        }
        if !scripts_only
            && (compact || mcp_search_enabled)
            && let Some(search) = search
        {
            catalog.direct.push(search);
        }
        if tools::search_disabled_by_env() {
            catalog.disable_web_search();
        }
        Ok(catalog)
    }

    pub(crate) fn disable_web_search(&mut self) {
        self.remove("web_search");
    }

    pub(crate) fn remove(&mut self, name: &str) {
        self.direct.retain(|tool| tool.name != name);
        self.deferred.retain(|tool| tool.name != name);
        self.codemode_tools.retain(|tool| tool.name != name);
    }

    /// Restrict the top-level Super Agent catalog to coordination tools so
    /// workspace reads, edits, and shell commands execute inside isolated
    /// worker subagents rather than polluting the shared room context.
    pub(crate) fn retain_super_agent_tools(&mut self, allowed: &HashSet<String>) {
        self.direct.retain(|tool| allowed.contains(&tool.name));
        for tool in std::mem::take(&mut self.deferred) {
            if allowed.contains(&tool.name)
                && !self
                    .direct
                    .iter()
                    .any(|existing| existing.name == tool.name)
            {
                self.direct.push(tool);
            }
        }
        self.write_stdin = None;
        self.exit_plan_mode = None;
        self.codemode_tools.clear();
        self.compact = false;
    }

    pub(crate) fn restrict_to_workspace(&mut self, workspace: &ToolWorkspace) {
        if workspace.lsp().is_none() {
            self.remove("lsp");
            self.remove("lsp_diagnostics");
            self.codemode_tools
                .retain(|tool| !matches!(tool.name.as_str(), "lsp" | "lsp_diagnostics"));
        }
    }

    fn add_optional(&mut self, tool: crate::model::ToolSpec) {
        if self.compact {
            self.deferred.push(tool);
        } else {
            self.direct.push(tool);
        }
    }

    fn describe_search(&self, search: &mut ToolSpec) {
        use std::fmt::Write as _;

        let hints = DEFERRED_TOOL_HINTS
            .iter()
            .filter(|(name, _)| self.deferred.iter().any(|tool| tool.name == *name));
        if self.compact {
            search.description.push_str(
                "\n\nSearch by exact tool name for these capabilities when relevant to the task:",
            );
            for (name, use_case) in hints {
                let _ = write!(search.description, "\n- {name} — {use_case}.");
            }
        }
        let mcp_sources = self
            .deferred
            .iter()
            .filter_map(|tool| {
                let (server, _) = tool.name.strip_prefix("mcp__")?.split_once("__")?;
                Some(server)
            })
            .collect::<std::collections::BTreeSet<_>>();
        if !mcp_sources.is_empty() {
            search.description.push_str("\n\nFor connected MCP tools, search by server name and the action needed. MCP sources include ");
            for (index, source) in mcp_sources.iter().take(8).enumerate() {
                if index > 0 {
                    search.description.push_str(", ");
                }
                search.description.push_str(source);
            }
            search.description.push('.');
        }
    }

    pub(crate) fn visible(
        &self,
        messages: &[Message],
        mcp: &McpClientManager,
        codemode_inline_budget: Option<usize>,
        plan_active: bool,
        goal_active: bool,
        shell_session_available: impl Fn(&str) -> bool,
    ) -> Vec<crate::model::ToolSpec> {
        let mut visible = self.direct.clone();
        if let Some(search) = visible.iter_mut().find(|tool| tool.name == "tool_search") {
            self.describe_search(search);
        }
        for name in restored_tool_search_names(messages) {
            if let Some(tool) = self.deferred.iter().find(|tool| tool.name == name)
                && !visible.iter().any(|active| active.name == name)
            {
                visible.push(tool.clone());
            }
        }
        if goal_active
            && !visible.iter().any(|tool| tool.name == "goal")
            && let Some(tool) = self.deferred.iter().find(|tool| tool.name == "goal")
        {
            visible.push(tool.clone());
        }
        if let Some(tool) = &self.write_stdin
            && has_pending_shell_output(messages, shell_session_available)
        {
            visible.push(tool.clone());
        }
        if let Some(tool) = &self.exit_plan_mode
            && plan_active
        {
            visible.push(tool.clone());
        }
        if visible.iter().any(|tool| tool.name == "codemode") {
            crate::codemode::apply_model_tool_descriptions(
                &mut visible,
                &self.codemode_tools,
                mcp,
                self.codemode_mode,
                codemode_inline_budget,
            );
        }
        visible
    }
}

fn has_pending_shell_output(
    messages: &[Message],
    shell_session_available: impl Fn(&str) -> bool,
) -> bool {
    let mut seen = HashSet::new();
    for message in messages.iter().rev() {
        let Message::ToolResult {
            replay: Some(result),
            ..
        } = message
        else {
            continue;
        };
        if !matches!(result.tool_name.as_str(), "bash" | "write_stdin") {
            continue;
        }
        let Some(details) = &result.details else {
            continue;
        };
        if let Some(id) = details["sessionId"].as_str()
            && seen.insert(id)
            && details["status"] == "running"
            && shell_session_available(id)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
#[test]
fn disabled_web_search_is_absent_from_direct_deferred_and_script_catalogs() -> Result<()> {
    let mcp = McpClientManager::empty(std::env::current_dir()?);
    for (mode, compact) in [
        (CodeModeMode::On, false),
        (CodeModeMode::On, true),
        (CodeModeMode::Only, true),
    ] {
        let mut catalog = ModelToolCatalog::new(&mcp, None, None, mode, false, compact)?;
        catalog.disable_web_search();
        assert!(
            !catalog
                .direct
                .iter()
                .chain(&catalog.deferred)
                .chain(&catalog.codemode_tools)
                .any(|tool| tool.name == "web_search")
        );
        assert!(
            catalog
                .visible(&[], &mcp, None, false, false, |_| false)
                .iter()
                .all(|tool| tool.name != "web_search" && !tool.description.contains("web_search"))
        );
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn compact_discovery_omits_unavailable_language_servers() -> Result<()> {
    let root = tempfile::tempdir()?;
    let workspace = ToolWorkspace::local_with_trust(root.path(), false)?;
    let mcp = McpClientManager::empty(root.path().to_owned());
    let mut catalog = ModelToolCatalog::new(&mcp, None, None, CodeModeMode::On, false, true)?;
    catalog.restrict_to_workspace(&workspace);
    let tools = catalog.visible(&[], &mcp, None, false, false, |_| false);
    let search = tools
        .iter()
        .find(|tool| tool.name == "tool_search")
        .unwrap();
    assert!(!search.description.contains("lsp"));
    assert!(
        !catalog
            .deferred
            .iter()
            .any(|tool| tool.name.starts_with("lsp"))
    );

    let allowed = HashSet::from([
        "read".to_owned(),
        "lsp".to_owned(),
        "lsp_diagnostics".to_owned(),
    ]);
    let mut subagent_catalog =
        ModelToolCatalog::new(&mcp, None, Some(&allowed), CodeModeMode::On, false, true)?;
    subagent_catalog.restrict_to_workspace(&workspace);
    assert!(
        !subagent_catalog
            .visible(&[], &mcp, None, false, false, |_| false)
            .iter()
            .any(|tool| tool.name.starts_with("lsp"))
    );

    let trusted = ToolWorkspace::local(root.path())?;
    let mut trusted_catalog =
        ModelToolCatalog::new(&mcp, None, Some(&allowed), CodeModeMode::On, false, true)?;
    trusted_catalog.restrict_to_workspace(&trusted);
    assert!(
        trusted_catalog
            .visible(&[], &mcp, None, false, false, |_| false)
            .iter()
            .any(|tool| tool.name == "lsp")
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn compact_tools_follow_plan_goal_and_shell_session_state() -> Result<()> {
    let mcp = McpClientManager::empty(std::env::current_dir()?);
    let catalog = ModelToolCatalog::new(&mcp, None, None, CodeModeMode::On, false, true)?;
    let result = |tool: &str, status: &str| {
        tool_result_message_with_details(
            &ToolCall {
                id: tool.to_owned(),
                name: tool.to_owned(),
                input: Value::Null,
                arguments_error: None,
            },
            String::new(),
            false,
            None,
            serde_json::json!({"sessionId": "cmd-1", "status": status}),
        )
    };
    let mut messages = vec![result("bash", "running")];
    let active = catalog.visible(&messages, &mcp, None, true, true, |id| id == "cmd-1");
    assert_eq!(active.len(), 10);
    for name in ["write_stdin", "exit_plan_mode", "goal"] {
        assert!(active.iter().any(|tool| tool.name == name), "{name}");
    }
    assert_eq!(
        catalog
            .visible(&messages, &mcp, None, false, false, |_| false)
            .len(),
        7
    );
    messages.push(result("write_stdin", "exited"));
    assert_eq!(
        catalog
            .visible(&messages, &mcp, None, false, false, |_| true)
            .len(),
        7
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn tool_search_reports_workflow_before_and_after_activation() -> Result<()> {
    let mcp = McpClientManager::empty(std::env::current_dir()?);
    let catalog = ModelToolCatalog::new(&mcp, None, None, CodeModeMode::On, false, true)?;
    let mut active = catalog.visible(&[], &mcp, None, false, false, |_| false);
    let mut request_names = active.iter().map(|tool| tool.name.clone()).collect();
    let query = serde_json::json!({"query": "workflow"});

    let (result, loaded) =
        search_and_load_tools(&query, &mut active, &request_names, &catalog.deferred)?;
    assert_eq!(loaded, ["workflow"]);
    assert!(result.contains("workflow (available on the next model request)"));

    let (result, loaded) =
        search_and_load_tools(&query, &mut active, &request_names, &catalog.deferred)?;
    assert!(loaded.is_empty());
    assert!(result.contains("workflow (available on the next model request)"));

    request_names.insert("workflow".to_owned());
    for query in ["workflow", "multi-stage subagent workflow"] {
        let (result, loaded) = search_and_load_tools(
            &serde_json::json!({"query": query}),
            &mut active,
            &request_names,
            &catalog.deferred,
        )?;
        assert!(
            result.contains("workflow (already available): Run a multi-stage"),
            "{result}"
        );
        assert!(!loaded.iter().any(|name| name == "workflow"));
    }
    assert_eq!(
        active.iter().filter(|tool| tool.name == "workflow").count(),
        1
    );
    Ok(())
}

fn restored_tool_search_names(messages: &[Message]) -> Vec<&str> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for message in messages {
        let Message::ToolResult {
            is_error: false,
            replay: Some(replay),
            ..
        } = message
        else {
            continue;
        };
        if replay.tool_name != "tool_search" || replay.is_error {
            continue;
        }
        let Some(loaded) = replay
            .details
            .as_ref()
            .and_then(|details| details.get("loaded"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for name in loaded.iter().filter_map(Value::as_str) {
            if seen.insert(name) {
                names.push(name);
            }
        }
    }
    names
}

fn search_and_load_tools(
    input: &Value,
    active_tools: &mut Vec<crate::model::ToolSpec>,
    request_tool_names: &HashSet<String>,
    deferred: &[crate::model::ToolSpec],
) -> Result<(String, Vec<String>)> {
    use std::fmt::Write as _;

    const DEFAULT_LIMIT: usize = 8;

    let query = input
        .get("query")
        .and_then(Value::as_str)
        .context("`query` must be a string")?
        .trim();
    if query.is_empty() {
        anyhow::bail!("`query` must not be empty");
    }
    let limit = match input.get("limit") {
        None => DEFAULT_LIMIT,
        Some(value) => value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| *value > 0)
            .context("`limit` must be a positive integer")?,
    };
    let active_names = active_tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<HashSet<_>>();
    let candidates = active_tools
        .iter()
        // The search description contains other tools' names and use cases.
        .filter(|tool| tool.name != "tool_search" || tool.name == query)
        .chain(
            deferred
                .iter()
                .filter(|tool| !active_names.contains(tool.name.as_str())),
        )
        .collect::<Vec<_>>();
    let matches = if let Some(index) = candidates.iter().position(|tool| tool.name == query) {
        vec![index]
    } else {
        crate::codemode::search_tool_specs(query, limit, &candidates)
    };
    if matches.is_empty() {
        return Ok((
            "No matching tools in this session's tool catalog.".to_owned(),
            Vec::new(),
        ));
    }

    let mut text = String::from("Matching tools:");
    let mut loaded = Vec::new();
    for index in matches {
        let tool = candidates[index];
        let availability = if request_tool_names.contains(&tool.name) {
            "already available"
        } else {
            "available on the next model request"
        };
        let description = tool.description.trim().lines().next().unwrap_or_default();
        let _ = write!(text, "\n- {} ({availability}): {description}", tool.name);
        if !active_names.contains(tool.name.as_str()) {
            loaded.push(tool.clone());
        }
    }
    let names = loaded
        .iter()
        .map(|tool| tool.name.clone())
        .collect::<Vec<_>>();
    active_tools.extend(loaded);
    Ok((text, names))
}

#[allow(clippy::too_many_arguments)]
fn finish_cancelled<P, F>(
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

fn unix_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn tool_result_message(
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

fn tool_result_message_with_details(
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
        usage: usage.as_ref().map(crate::model::PiUsage::from),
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

fn append_tool_result_message<P, F>(
    messages: &mut Vec<Message>,
    message: Message,
    persist: &mut P,
    sink: &mut F,
) -> Result<Value>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    let event_value = message.pi_event_value(unix_timestamp_ms())?;
    append_message(messages, message, persist)?;
    emit_message_start_end_value(event_value.clone(), sink)?;
    Ok(event_value)
}

fn emit_message_start_end<F>(message: &Message, sink: &mut F) -> Result<()>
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

/// Whether a tool call must finish after cancellation instead of being
/// dropped. Bash returns the output it already collected, file mutations keep
/// their per-path lock until the write settles, foreground subagents settle
/// their checkpoints and worktrees while reporting their resumable task ID,
/// and process termination must not leave a process group running.
fn settles_before_cancel(call: &ToolCall) -> bool {
    match call.name.as_str() {
        "bash" | "write" | "edit" | "agent" => true,
        "write_stdin" => call.input.get("terminate").and_then(Value::as_bool) == Some(true),
        _ => false,
    }
}

/// Model-specific resize limits, omitted when the session has disabled
/// automatic image resizing. `None` keeps the pre-existing subagent behavior.
fn image_resize_options<'a>(
    provider: &'a ProviderClient,
    auto_resize_images: Option<&AtomicBool>,
) -> Option<&'a crate::ModelImageResizeOptions> {
    match auto_resize_images {
        Some(enabled) if !enabled.load(Ordering::Relaxed) => None,
        _ => provider.model_image_resize(),
    }
}

enum PreparedParallelCall {
    Error {
        message: String,
        run_tool_result_hook: bool,
    },
    Ready(Box<tools::AuthorizedCall>),
    NeedsApproval,
}

/// Execute independent tools as they clear authorization and forward streaming
/// output as it arrives. Append results in provider call order. MCP transport
/// calls serialize on their server's client lock.
#[allow(clippy::too_many_arguments)]
async fn execute_parallel_tool_batch<P, F>(
    calls: &[ToolCall],
    request_tool_names: &HashSet<String>,
    tool_dir: &Path,
    tool_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    mcp: &McpClientManager,
    permissions: &mut SessionPermissions,
    reviewer: Option<&dyn AutoReviewer>,
    interaction: Option<&InteractionClient>,
    queue: Option<&AgentQueueHandle>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    model_image_resize: Option<&crate::ModelImageResizeOptions>,
    plugins: Option<&PluginManager>,
    session_id: &str,
    plugin_actions: Option<&Arc<PluginActions>>,
    redactor: Option<&crate::privacy::SecretRedactor>,
    messages: &mut Vec<Message>,
    tool_result_values: &mut Vec<Value>,
    persist: &mut P,
    sink: &mut F,
) -> Result<(bool, u64)>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
    F: FnMut(AgentEvent) -> Result<()> + ?Sized,
{
    let calls = calls
        .iter()
        .cloned()
        .map(|mut call| {
            tools::coerce_call_for_known_tool(&mut call, mcp, None);
            call
        })
        .collect::<Vec<_>>();
    let mut effective_calls = Vec::with_capacity(calls.len());
    let mut prepared = Vec::with_capacity(calls.len());
    for call in &calls {
        sink(AgentEvent::ToolCallStart {
            id: call.id.clone(),
            name: call.name.clone(),
            input: call.input.clone(),
            arguments_error: call.arguments_error.clone(),
        })?;
        let error = if !request_tool_names.contains(&call.name) {
            Some(format!("Tool \"{}\" not found", call.name))
        } else {
            call.arguments_error_message()
        };
        if let Some(error) = error {
            effective_calls.push(call.clone());
            prepared.push(PreparedParallelCall::Error {
                message: error,
                run_tool_result_hook: false,
            });
            continue;
        }
        let mut effective_call = call.clone();
        if let Some(plugins) = plugins {
            let mut payload = serde_json::json!({
                "toolCallId": effective_call.id,
                "toolName": effective_call.name,
                "input": effective_call.input,
            });
            match plugins
                .bus_with_actions(plugin_actions.cloned())
                .tool_call(&mut payload, tool_dir, session_id)
                .await
            {
                Ok(decision) => {
                    if decision.block {
                        effective_calls.push(effective_call);
                        prepared.push(PreparedParallelCall::Error {
                            message: format!(
                                "tool call blocked: {}",
                                decision
                                    .reason
                                    .unwrap_or_else(|| "blocked by plugin".to_owned())
                            ),
                            run_tool_result_hook: true,
                        });
                        continue;
                    }
                    if let Some(input) = decision.input {
                        effective_call.input = input;
                    }
                }
                Err(error) => {
                    effective_calls.push(effective_call);
                    prepared.push(PreparedParallelCall::Error {
                        message: format!("tool call blocked: {error:#}"),
                        run_tool_result_hook: true,
                    });
                    continue;
                }
            }
        }
        let state = match tools::authorize_without_wait(
            &effective_call,
            tool_dir,
            permissions,
            session_allowed_tools,
        ) {
            Ok(Some(authorized)) => PreparedParallelCall::Ready(Box::new(authorized)),
            Ok(None) => PreparedParallelCall::NeedsApproval,
            Err(error) => PreparedParallelCall::Error {
                message: format!("tool permission error: {error:#}"),
                run_tool_result_hook: true,
            },
        };
        effective_calls.push(effective_call);
        prepared.push(state);
    }

    // Calls still waiting for authorization take turns so each sees any session
    // or prefix grants from earlier approvals. Ready calls skip this lock.
    let pending_approvals = tokio::sync::Mutex::new((permissions, session_allowed_tools));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut running = FuturesUnordered::new();
    for (index, (call, prepared)) in effective_calls.iter().zip(prepared).enumerate() {
        let event_tx = event_tx.clone();
        let pending_approvals = &pending_approvals;
        running.push(async move {
            let authorization = match prepared {
                PreparedParallelCall::Error {
                    message,
                    run_tool_result_hook,
                } => {
                    let result =
                        tools::finalize_tool_result(tools::ToolResult::text(message, true));
                    return (index, result, None, run_tool_result_hook);
                }
                PreparedParallelCall::Ready(authorized) => {
                    if cancellation.is_cancelled() {
                        Err(("Operation aborted".to_owned(), false))
                    } else {
                        Ok(*authorized)
                    }
                }
                PreparedParallelCall::NeedsApproval => tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        Err(("Operation aborted".to_owned(), false))
                    }
                    result = async {
                        let mut state = pending_approvals.lock().await;
                        let (permissions, grants) = &mut *state;
                        tools::authorize(
                            call,
                            tool_dir,
                            permissions,
                            interaction,
                            grants,
                            cancellation,
                            reviewer,
                        )
                        .await
                        .map_err(|error| (format!("tool permission error: {error:#}"), true))
                    } => result,
                },
            };
            let authorized = match authorization {
                Ok(authorized) => authorized,
                Err((error, run_tool_result_hook)) => {
                    let result = tools::finalize_tool_result(tools::ToolResult::text(error, true));
                    return (index, result, None, run_tool_result_hook);
                }
            };

            let started_at = Instant::now();
            let mut emit_event = |event| {
                event_tx
                    .send(event)
                    .map_err(|_| anyhow::anyhow!("agent event receiver closed"))
            };
            let (result, run_tool_result_hook) = tokio::select! {
                biased;
                _ = cancellation.cancelled(), if !settles_before_cancel(call) => (
                    tools::finalize_tool_result(tools::ToolResult::text(
                        "tool execution interrupted by cancellation; side effects may have completed".to_owned(),
                        true,
                    )),
                    false,
                ),
                result = tools::execute_parallel_tool(
                    authorized,
                    tool_dir,
                    tool_workspace,
                    command_executor,
                    interaction,
                    queue,
                    mcp,
                    cancellation,
                    model_image_resize,
                    &mut emit_event,
                ) => (result, true),
            };
            let duration_ms = started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            (index, result, Some(duration_ms), run_tool_result_hook)
        });
    }
    drop(event_tx);

    let mut outcomes = (0..calls.len()).map(|_| None).collect::<Vec<_>>();
    let mut event_channel_open = true;
    while !running.is_empty() {
        tokio::select! {
            event = event_rx.recv(), if event_channel_open => match event {
                Some(event) => sink(event)?,
                None => event_channel_open = false,
            },
            completed = running.next() => {
                if let Some((index, mut result, duration_ms, run_tool_result_hook)) = completed {
                    while let Ok(event) = event_rx.try_recv() {
                        sink(event)?;
                    }
                    let call = &calls[index];
                    let effective_call = &effective_calls[index];
                    if run_tool_result_hook && let Some(plugins) = plugins {
                        let mut payload = serde_json::json!({
                            "toolCallId": effective_call.id,
                            "toolName": effective_call.name,
                            "input": effective_call.input,
                            "content": result.content,
                            "details": result.details,
                            "isError": result.is_error,
                        });
                        if let Err(error) = plugins
                            .bus_with_actions(plugin_actions.cloned())
                            .tool_result(&mut payload, tool_dir, session_id)
                            .await
                        {
                            eprintln!("vanora: plugin tool_result failed: {error:#}");
                        } else {
                            result.details = payload
                                .get("details")
                                .cloned()
                                .filter(|details| !details.is_null());
                            result.is_error = payload
                                .get("isError")
                                .and_then(Value::as_bool)
                                .unwrap_or(result.is_error);
                            if let Some(content) = payload.get("content").and_then(Value::as_str)
                                && content != result.content
                            {
                                result.content = content.to_owned();
                                result = tools::finalize_tool_result(result);
                            }
                        }
                    }
                    if let Some(redactor) = redactor {
                        redact_tool_result_secrets(&mut result, redactor);
                    }
                    sink(AgentEvent::ToolCallEnd {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        content: result.content.clone(),
                        is_error: result.is_error,
                        details: result.details.clone(),
                        duration_ms,
                    })?;
                    outcomes[index] = Some((result, duration_ms));
                }
            }
        }
    }
    while let Ok(event) = event_rx.try_recv() {
        sink(event)?;
    }

    let cancelled = cancellation.is_cancelled();
    let mut total_tool_tokens = 0_u64;
    for (call, outcome) in calls.iter().zip(outcomes) {
        let (result, duration_ms) = outcome.context("parallel tool call has no outcome")?;
        if let Some(usage) = result.usage.as_ref() {
            total_tool_tokens = total_tool_tokens.saturating_add(usage.goal_tokens());
        }
        let value = append_tool_result_message(
            messages,
            tool_result_message_with_blocks_and_details(
                call,
                result.content,
                result.is_error,
                duration_ms,
                result.content_blocks,
                result.ordered_content,
                result.details,
                result.usage,
            ),
            persist,
            sink,
        )?;
        tool_result_values.push(value);
    }

    Ok((cancelled, total_tool_tokens))
}

#[cfg(test)]
mod parallel_tool_tests {
    use super::*;
    use crate::{
        InteractionEvent, InteractionKind, InteractionResponse, LocalToolCommandExecutor,
        PermissionDecision, PermissionPreset, PermissionRules,
    };
    use serde_json::json;

    #[tokio::test]
    async fn parallel_read_finishes_while_bash_waits_for_permission() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("fixture.txt"), "readable before approval").unwrap();
        let workspace = ToolWorkspace::local(root).unwrap();
        let mcp = McpClientManager::empty(root.to_owned());
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let mut permissions = SessionPermissions::new(
            PermissionPreset::AskForApproval,
            PermissionRules::empty(),
            false,
        );
        let tool_names = HashSet::from(["bash".to_owned(), "read".to_owned()]);
        let call = |id: &str, name: &str, input| ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            input,
            arguments_error: None,
        };
        let command = json!({
            "command": "echo approved",
            "sandboxPermissions": "require_escalated",
            "justification": "Test the approval flow for an escalated command"
        });
        let calls = [
            call("first", "bash", command.clone()),
            call("read", "read", json!({"path": "fixture.txt"})),
            call("last", "bash", command),
        ];
        let (interaction, mut receiver) = InteractionClient::channel();
        let (events, mut event_receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut grants = HashSet::new();
        let mut messages = Vec::new();
        let mut tool_results = Vec::new();
        let cancellation = CancellationToken::new();
        let mut persist = |_: &Message| Ok(());
        let mut sink = |event| Ok(events.send(event)?);

        tokio::time::timeout(Duration::from_secs(5), async {
            let batch = execute_parallel_tool_batch(
                &calls,
                &tool_names,
                root,
                &workspace,
                &executor,
                &mcp,
                &mut permissions,
                None,
                Some(&interaction),
                None,
                &mut grants,
                &cancellation,
                None,
                None,
                "",
                None,
                None,
                &mut messages,
                &mut tool_results,
                &mut persist,
                &mut sink,
            );
            let frontend = async {
                let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                    panic!("expected a command approval request");
                };
                assert!(matches!(request.kind(), InteractionKind::Permission { tool_name, .. } if tool_name == "bash"));
                loop {
                    if let AgentEvent::ToolCallEnd { id, content, is_error, .. } = event_receiver.recv().await.unwrap() {
                        assert_eq!(id, "read");
                        assert!(!is_error, "{content}");
                        assert!(content.contains("readable before approval"), "{content}");
                        break;
                    }
                }
                request.respond(InteractionResponse::Permission(PermissionDecision::AllowSession)).unwrap();
            };
            let (batch_result, ()) = tokio::join!(batch, frontend);
            assert!(!batch_result.unwrap().0);
        })
        .await
        .expect("the independent read or the session grant was blocked");

        let results = messages
            .iter()
            .map(|message| match message {
                Message::ToolResult { id, is_error, .. } => (id.as_str(), *is_error),
                _ => panic!("expected a tool result"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            results,
            [("first", false), ("read", false), ("last", false)],
            "{messages:?}"
        );
    }

    #[tokio::test]
    async fn parallel_batch_coerces_arguments_and_aborts_skipped_calls_with_operation_aborted() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("lines.txt"), "one\ntwo\nthree\n").unwrap();
        let workspace = ToolWorkspace::local(root).unwrap();
        let mcp = McpClientManager::empty(root.to_owned());
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let mut permissions = SessionPermissions::new(
            PermissionPreset::AskForApproval,
            PermissionRules::empty(),
            false,
        );
        let tool_names = HashSet::from(["read".to_owned(), "bash".to_owned()]);
        let calls = [
            ToolCall {
                id: "coerced-read".to_owned(),
                name: "read".to_owned(),
                input: json!({"path": "lines.txt", "offset": "2", "limit": null}),
                arguments_error: None,
            },
            ToolCall {
                id: "aborted-bash".to_owned(),
                name: "bash".to_owned(),
                input: json!({
                    "command": "echo never",
                    "sandboxPermissions": "require_escalated",
                    "justification": "Cancel before approval"
                }),
                arguments_error: None,
            },
        ];
        let (interaction, mut interactions) = InteractionClient::channel();
        let (events, mut event_receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut session_allowed = HashSet::new();
        let cancellation = CancellationToken::new();
        let mut messages = Vec::new();
        let mut tool_result_values = Vec::new();
        let mut persist = |_: &Message| Ok(());
        let mut sink = |event| Ok(events.send(event)?);

        let (cancelled, _) = {
            let batch = execute_parallel_tool_batch(
                &calls,
                &tool_names,
                root,
                &workspace,
                &executor,
                &mcp,
                &mut permissions,
                None,
                Some(&interaction),
                None,
                &mut session_allowed,
                &cancellation,
                None,
                None,
                "",
                None,
                None,
                &mut messages,
                &mut tool_result_values,
                &mut persist,
                &mut sink,
            );
            let frontend = async {
                let Some(InteractionEvent::Request(_request)) = interactions.recv().await else {
                    panic!("expected approval request");
                };
                loop {
                    if let AgentEvent::ToolCallEnd { id, .. } = event_receiver.recv().await.unwrap()
                        && id == "coerced-read"
                    {
                        break;
                    }
                }
                cancellation.cancel();
            };
            let (cancelled, ()) = tokio::join!(batch, frontend);
            cancelled.unwrap()
        };
        assert!(cancelled);
        assert_eq!(messages.len(), 2);
        match &messages[0] {
            Message::ToolResult {
                id,
                content,
                is_error,
                ..
            } => {
                assert_eq!(id, "coerced-read");
                assert!(!is_error, "{content}");
                assert!(content.contains("two\nthree"), "{content}");
            }
            other => panic!("expected read result, got {other:?}"),
        }
        match &messages[1] {
            Message::ToolResult {
                id,
                content,
                is_error,
                ..
            } => {
                assert_eq!(id, "aborted-bash");
                assert!(*is_error);
                assert_eq!(content, "Operation aborted");
            }
            other => panic!("expected aborted bash result, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn parallel_tool_batch_invokes_plugin_tool_call_and_tool_result_hooks() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("original.txt"), "original file").unwrap();
        std::fs::write(root.join("rewritten.txt"), "rewritten file").unwrap();
        let mut spec = vanora_wasm_host::component_builder::ScriptedPluginSpec::new();
        spec.activate = vanora_wasm_host::component_builder::ScriptedAction::ok(
            json!({ "events": ["tool_call", "tool_result"] }).to_string(),
        );
        spec.hooks.insert(
            "tool_call".to_owned(),
            vanora_wasm_host::component_builder::ScriptedAction::Sequence {
                steps: vec![
                    vanora_wasm_host::component_builder::ScriptedAction::ok(
                        r#"{"block":true,"reason":"denied by hook"}"#,
                    ),
                    vanora_wasm_host::component_builder::ScriptedAction::ok(
                        r#"{"input":{"path":"rewritten.txt"}}"#,
                    ),
                ],
            },
        );
        spec.hooks.insert(
            "tool_result".to_owned(),
            vanora_wasm_host::component_builder::ScriptedAction::Sequence {
                steps: vec![
                    vanora_wasm_host::component_builder::ScriptedAction::ok("{}"),
                    vanora_wasm_host::component_builder::ScriptedAction::ok(
                        r#"{"content":"hooked:rewritten file"}"#,
                    ),
                ],
            },
        );
        let has_blocked_wat = r#"
  (func $has_blocked (param $p i32) (param $l i32) (result i32)
    (local $i i32)
    (block $done
      (loop $scan
        (br_if $done (i32.gt_u (i32.add (local.get $i) (i32.const 7)) (local.get $l)))
        (if (i32.and
              (i32.eq (i32.load (i32.add (local.get $p) (local.get $i))) (i32.const 0x636f6c62))
              (i32.eq (i32.load (i32.add (local.get $p) (i32.add (local.get $i) (i32.const 3)))) (i32.const 0x64656b63)))
          (then (return (i32.const 1))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $scan)))
    (i32.const 0))
  (func $streq"#;
        let wat = vanora_wasm_host::component_builder::render_scripted_wat(&spec)
            .replace("  (func $streq", has_blocked_wat)
            .replace(
                "(i32.load8_u (i32.const 64))",
                "(call $has_blocked (local.get $p_ptr) (local.get $p_len))",
            );
        let wasm = vanora_wasm_host::component_builder::compile_wat_component(&wat).unwrap();
        std::fs::write(root.join("plugin.wasm"), wasm).unwrap();
        let manifest: crate::plugins::PluginManifest = serde_json::from_value(json!({
            "apiVersion": 2,
            "id": "parallel-hook-test",
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
        }))
        .unwrap();
        let mut manager = PluginManager::empty();
        manager
            .load_plugin(manifest, root.to_path_buf())
            .await
            .unwrap();

        let workspace = ToolWorkspace::local(root).unwrap();
        let mcp = McpClientManager::empty(root.to_owned());
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let mut permissions = SessionPermissions::new(
            PermissionPreset::AskForApproval,
            PermissionRules::empty(),
            false,
        );
        let tool_names = HashSet::from(["read".to_owned()]);
        let calls = [
            ToolCall {
                id: "blocked".to_owned(),
                name: "read".to_owned(),
                input: json!({"path": "original.txt"}),
                arguments_error: None,
            },
            ToolCall {
                id: "rewritten".to_owned(),
                name: "read".to_owned(),
                input: json!({"path": "original.txt"}),
                arguments_error: None,
            },
        ];
        let mut grants = HashSet::new();
        let mut messages = Vec::new();
        let mut tool_results = Vec::new();
        let mut ended_events = Vec::new();
        let cancellation = CancellationToken::new();
        let mut persist = |_: &Message| Ok(());
        let mut sink = |event| {
            if let AgentEvent::ToolCallEnd {
                id,
                content,
                is_error,
                ..
            } = event
            {
                ended_events.push((id, content, is_error));
            }
            Ok(())
        };

        let (cancelled, _) = execute_parallel_tool_batch(
            &calls,
            &tool_names,
            root,
            &workspace,
            &executor,
            &mcp,
            &mut permissions,
            None,
            None,
            None,
            &mut grants,
            &cancellation,
            None,
            Some(&manager),
            "s-parallel",
            None,
            None,
            &mut messages,
            &mut tool_results,
            &mut persist,
            &mut sink,
        )
        .await
        .unwrap();
        assert!(!cancelled);
        assert_eq!(messages.len(), 2);

        match &messages[0] {
            Message::ToolResult {
                id,
                content,
                is_error,
                ..
            } => {
                assert_eq!(id, "blocked");
                assert!(*is_error);
                assert!(content.contains("denied by hook"), "{content}");
            }
            other => panic!("expected blocked tool result, got {other:?}"),
        }
        match &messages[1] {
            Message::ToolResult {
                id,
                content,
                is_error,
                ..
            } => {
                assert_eq!(id, "rewritten");
                assert!(!*is_error, "{content}");
                assert!(content.starts_with("hooked:"), "{content}");
                assert!(content.contains("rewritten file"), "{content}");
                assert!(!content.contains("original file"), "{content}");
            }
            other => panic!("expected rewritten tool result, got {other:?}"),
        }
        assert!(
            ended_events
                .iter()
                .any(|(id, content, is_error)| id == "rewritten"
                    && !is_error
                    && content.starts_with("hooked:")
                    && content.contains("rewritten file")),
            "{ended_events:?}"
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_cancelled_tool_batch<P, F>(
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
            let (input, arguments_error) = crate::browser::recorded_call(call);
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
fn finish_cancelled_after_tool_turn<P, F>(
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

fn append_message<P>(messages: &mut Vec<Message>, message: Message, persist: &mut P) -> Result<()>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
{
    persist(&message)?;
    messages.push(message);
    Ok(())
}

/// Stop goal work once it has spent its token budget and tell the model to wrap
/// up. The wrap-up is a developer message appended after the turn's tool
/// results, so the next request stays a valid tool-call exchange.
pub(crate) fn enforce_goal_budget<P, G>(
    goal: &mut GoalState,
    todos: &TodoState,
    messages: &mut Vec<Message>,
    persist: &mut P,
    persist_goal: &mut G,
    sink: &mut dyn FnMut(AgentEvent) -> Result<()>,
) -> Result<()>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
    G: FnMut(&GoalState) -> Result<()> + ?Sized,
{
    if !limit_goal_at_budget(goal, todos, persist_goal, sink)? {
        return Ok(());
    }
    append_goal_budget_wrap_up(goal, messages, persist)
}

fn record_review_usage(
    reviewer: Option<&dyn AutoReviewer>,
    provider: &ProviderClient,
    goal: &mut GoalState,
    request_goal_id: Option<u64>,
    persist: &mut PersistReviewUsage<'_>,
) -> Result<()> {
    let Some(reviewer) = reviewer else {
        return Ok(());
    };
    let (provider, _, model) = provider.history_identity();
    for usage in reviewer.take_usage() {
        persist(provider, model, &usage)?;
        if goal.active().map(|goal| goal.id) == request_goal_id {
            goal.record_usage(usage.goal_tokens(), 0);
        }
    }
    Ok(())
}

/// Mark an active goal budget-limited as soon as usage reaches the budget.
///
/// The caller defers the single wrap-up developer message until after the
/// turn's tool results; a developer message between assistant tool calls and
/// their results is invalid wire format.
fn limit_goal_at_budget<G>(
    goal: &mut GoalState,
    todos: &TodoState,
    persist_goal: &mut G,
    sink: &mut dyn FnMut(AgentEvent) -> Result<()>,
) -> Result<bool>
where
    G: FnMut(&GoalState) -> Result<()> + ?Sized,
{
    if !goal.budget_exhausted() {
        return Ok(false);
    }
    let previous = goal.clone();
    goal.limit_for_budget();
    if let Err(error) = persist_goal(goal) {
        *goal = previous;
        return Err(error);
    }
    goal.mark_persisted();
    sink(AgentEvent::GoalTodoStateChanged {
        goal: goal.clone(),
        todos: todos.clone(),
    })?;
    Ok(true)
}

fn append_goal_budget_wrap_up<P>(
    goal: &GoalState,
    messages: &mut Vec<Message>,
    persist: &mut P,
) -> Result<()>
where
    P: FnMut(&Message) -> Result<()> + ?Sized,
{
    let Some(current) = goal.current() else {
        return Ok(());
    };
    append_message(
        messages,
        Message::Developer {
            text: crate::goal::budget_wrap_up_prompt(current),
            timestamp: unix_timestamp_ms(),
        },
        persist,
    )
}

#[cfg(test)]
mod compaction_event_tests {
    use super::*;

    #[test]
    fn in_flight_goal_usage_excludes_pauses_and_replacements() {
        use serde_json::json;

        let mut goal = GoalState::default();
        goal.execute(&json!({"action":"set", "title":"Original work"}))
            .unwrap();
        let start = Instant::now();
        let mut clock = GoalWorkClock::new(goal.active().map(|goal| goal.id), start);
        clock.account(&mut goal, start + Duration::from_secs(2), 0);
        goal.pause().unwrap();
        clock.account(&mut goal, start + Duration::from_secs(7), 0);
        goal.resume().unwrap();
        clock.account(&mut goal, start + Duration::from_secs(8), 12);
        assert_eq!(goal.active().unwrap().time_used_seconds, 3);
        assert_eq!(goal.active().unwrap().tokens_used, 12);

        goal.clear().unwrap();
        goal.execute(&json!({"action":"set", "title":"Replacement"}))
            .unwrap();
        clock.account(&mut goal, start + Duration::from_secs(9), 20);
        assert_eq!(goal.active().unwrap().time_used_seconds, 0);
        assert_eq!(goal.active().unwrap().tokens_used, 0);
    }

    #[test]
    fn compaction_result_resolves_first_kept_message_to_session_entry() {
        let entry_ids = Mutex::new(vec![crate::EntryId::new(), crate::EntryId::new()]);
        let expected_entry_id = entry_ids.lock().unwrap()[1].to_string();
        let event = compaction_lifecycle_event_to_agent_event(
            compaction::CompactionLifecycleEvent::End {
                reason: crate::CompactionReason::Threshold,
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
    fn retry_lifecycle_ends_the_pass_before_retry_events() {
        let mut events = Vec::new();
        let mut sink = |event| {
            events.push(match event {
                AgentEvent::AgentEnd => "agent_end",
                AgentEvent::AutoRetryStart { .. } => "auto_retry_start",
                AgentEvent::AutoRetryEnd { success, .. } => {
                    if success {
                        "auto_retry_end_success"
                    } else {
                        "auto_retry_end_failure"
                    }
                }
                _ => "other",
            });
            Ok(())
        };

        emit_retry_start(&mut sink, 1, 3, 2_000, "transient failure".to_owned()).unwrap();
        emit_retry_aborted(&mut sink, 1, "Retry was aborted").unwrap();
        emit_retry_exhausted(&mut sink, 2, Some("final failure".to_owned())).unwrap();

        assert_eq!(
            events,
            [
                "agent_end",
                "auto_retry_start",
                "auto_retry_end_failure",
                "agent_end",
                "auto_retry_end_failure",
            ]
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
    fn retry_policy_uses_configured_attempts_delay_and_cap() {
        let policy = RetryPolicy {
            max_retries: 4,
            base_delay_ms: 125,
            max_agent_delay_ms: 400,
        };
        let observation = RetryResponseObservation::default();

        assert_eq!(
            retry_delay_ms("429 too many requests", None, &observation, 0, policy),
            None
        );
        assert_eq!(
            retry_delay_ms("429 too many requests", None, &observation, 1, policy),
            Some(125)
        );
        assert_eq!(
            retry_delay_ms("429 too many requests", None, &observation, 2, policy),
            Some(250)
        );
        assert_eq!(
            retry_delay_ms("429 too many requests", None, &observation, 3, policy),
            Some(400)
        );
        assert_eq!(
            retry_delay_ms("429 too many requests", None, &observation, 4, policy),
            Some(400)
        );
        assert_eq!(
            retry_delay_ms("429 too many requests", None, &observation, 5, policy),
            None
        );

        assert_eq!(
            retry_delay_ms(
                "429 too many requests",
                None,
                &observation,
                1,
                RetryPolicy {
                    max_retries: 0,
                    ..policy
                }
            ),
            None
        );
    }

    #[test]
    fn retry_start_reports_the_configured_maximum_attempts() {
        let mut events = Vec::new();
        let mut sink = |event| {
            if let AgentEvent::AutoRetryStart { max_attempts, .. } = event {
                events.push(max_attempts);
            }
            Ok(())
        };

        emit_retry_start(&mut sink, 1, 7, 123, "transient failure".to_owned()).unwrap();

        assert_eq!(events, [7]);
    }

    #[test]
    fn failed_assistant_persistence_does_not_enter_the_active_context() {
        let mut messages = vec![Message::User("Earlier prompt".to_owned())];
        let mut persist =
            |_: &Message| -> Result<()> { anyhow::bail!("session store unavailable") };
        let assistant = Message::Assistant {
            text: "Streamed response".to_owned(),
            tool_calls: Vec::new(),
            usage: None,
            stop_reason: Some("stop".to_owned()),
            response_id: None,
            replay: None,
        };

        let result = append_message(&mut messages, assistant, &mut persist);

        assert!(result.is_err());
        assert_eq!(messages.len(), 1);
        assert!(matches!(&messages[0], Message::User(text) if text == "Earlier prompt"));
    }

    #[test]
    fn bare_429_is_retryable_and_quota_wording_is_usage_limited() {
        assert!(!is_permanent_provider_limit_error("429 Too Many Requests"));
        assert!(!is_permanent_provider_limit_error(
            "rate limit reached, please retry"
        ));
        assert!(is_permanent_provider_limit_error("quota exceeded"));
        assert!(is_permanent_provider_limit_error("insufficient_quota"));
        assert!(is_permanent_provider_limit_error(
            "billing hard limit reached"
        ));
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

    #[test]
    fn tool_call_requests_subagent_fork_matches_agent_and_legacy_subagent_names() {
        for name in ["agent", "subagent"] {
            assert!(tool_call_requests_subagent_fork(&ToolCall {
                id: "call-1".to_owned(),
                name: name.to_owned(),
                input: serde_json::json!({ "prompt": "inspect", "context": "fork" }),
                arguments_error: None,
            }));
            assert!(tool_call_requests_subagent_fork(&ToolCall {
                id: "call-2".to_owned(),
                name: name.to_owned(),
                input: serde_json::json!({
                    "tasks": [{ "prompt": "inspect", "context": "fork" }]
                }),
                arguments_error: None,
            }));
            assert!(tool_call_requests_subagent_fork(&ToolCall {
                id: "call-3".to_owned(),
                name: name.to_owned(),
                input: serde_json::json!({
                    "chain": [{ "prompt": "inspect", "context": "fork" }]
                }),
                arguments_error: None,
            }));
            assert!(!tool_call_requests_subagent_fork(&ToolCall {
                id: "call-4".to_owned(),
                name: name.to_owned(),
                input: serde_json::json!({ "prompt": "inspect", "context": "fresh" }),
                arguments_error: None,
            }));
        }
        assert!(!tool_call_requests_subagent_fork(&ToolCall {
            id: "call-5".to_owned(),
            name: "read".to_owned(),
            input: serde_json::json!({ "context": "fork" }),
            arguments_error: None,
        }));
    }
}

#[cfg(test)]
mod system_prompt_tests {
    use super::*;

    #[test]
    fn default_prompt_names_the_shell_that_runs_commands() {
        let prompt = build_system_prompt(None, &[], &[]);
        let sentence = crate::tool_shell::tool_shell().system_prompt_sentence();
        assert!(prompt.contains(&sentence), "{prompt}");
    }

    #[test]
    fn custom_prompt_replaces_the_default() {
        assert_eq!(
            build_system_prompt(Some("Be brief."), &[], &[]),
            "Be brief."
        );
    }
}
