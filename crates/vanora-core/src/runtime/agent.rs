//! Headless agent loop shared by every frontend.

pub(crate) mod branch_summary;
mod bridge_privacy;
mod compaction;
#[cfg(all(test, unix))]
mod computer_use_context_tests;
mod context;
pub(crate) mod deferred_tools;
mod environment;
mod parallel_tools;
pub(crate) mod persistent;
mod retry;
mod system_prompt;
mod tool_catalog;
mod turn_output;
#[cfg(test)]
mod turn_tests;
mod work_state;

pub(crate) use context::{
    CompactionSettings, checkpoint_retained_cutoff, compact_manually, compaction_entry_data,
    compaction_entry_message, context_checkpoint_index, context_projection,
    request_context_messages,
};
pub(crate) use environment::{AnnouncedPermissions, AnnouncedState, Environment, sandbox_note};
pub(crate) use retry::{RetryPolicy, is_permanent_provider_limit_error};
pub(crate) use system_prompt::{
    DEFAULT_SYSTEM_PROMPT, PERSISTENT_INSTRUCTIONS, append_model_identity, build_system_prompt,
    model_system_prompt, model_system_prompt_for_mode,
};
#[cfg(test)]
pub(crate) use tool_catalog::current_model_tool_specs;
pub(crate) use tool_catalog::{EditToolPreference, ModelToolCatalog, RequestTools};
pub(crate) use work_state::{
    PollGuard, WorkState, extract_proposed_plan, watched_running_processes,
};

use context::{
    CompactionGoalEvents, LiveContextUsage, OverflowRecoveryOutcome, compact_and_retry_overflow,
    compaction_lifecycle_event_to_agent_event, is_context_overflow_error, is_recoverable_length,
    reported_context_usage_exceeds_window,
};
use environment::permission_notice;
use parallel_tools::execute_parallel_tool_batch_with_poll_guard;
use retry::{
    RetryResponseObserver, emit_retry_aborted, emit_retry_exhausted, emit_retry_start,
    request_options_with_response_observer, retry_delay_ms,
};
use tool_catalog::search_and_load_tools;
pub(crate) use turn_output::{
    ResponseStreamTiming, StreamedAssistantContent, assistant_message_from_completion,
    synthetic_interrupted_tool_result, tool_result_message_with_blocks_and_details,
};
use turn_output::{
    append_message, append_tool_result_message, emit_message_start_end, finish_cancelled,
    finish_cancelled_after_tool_turn, finish_cancelled_tool_batch, finish_plugin_reply,
    record_room_chatter, tool_result_message, tool_result_message_with_details, unix_timestamp_ms,
};

use std::{
    collections::HashSet,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use serde_json::Value;

use crate::runtime::codemode::{CodeModeStore, StoreWrites};
use crate::runtime::workflow::WorkflowRegistry;
use crate::runtime::{
    AgentEvent, AgentQueueHandle, AssistantStreamEvent, CancellationToken, GoalState,
    InteractionClient, PendingSwitchHandle, ProviderRequestOptions, ProviderUsage,
    RetryControlHandle, SubagentConfig, TodoState, ToolCommandExecutor, ToolExecutionMode,
    ToolWorkspace,
    mcp::McpClientManager,
    model::{
        Completion, Message, PiAssistantContent, PiInputContent, ToolCall, ToolSpec, UserInput,
        pending_pi_assistant_event_value,
    },
    permissions::{AutoReviewer, SessionPermissions},
    plugins::{PluginActions, PluginManager},
    provider::{MidConvoUpdate, ProviderClient, pi_tool_definition},
    sandbox::resources::AccessReview,
    subagent_runtime::BackgroundSubagentManager,
    tools,
};

/// The last tool loadout belongs to one session and provider. System instructions
/// already travel in full with each request and must never be repeated as a delta.
#[derive(Default)]
pub(crate) struct MidConvoState {
    identity: Option<(String, String, String)>,
    pub(crate) tools: Vec<Value>,
    /// The caller restores this from the saved conversation before a pass.
    pub(crate) announced_permissions: AnnouncedState,
}

/// Append a notice if the permissions changed since the model's last request.
fn announce_permissions(
    state: &MidConvoState,
    permissions: &SessionPermissions,
    executor: &dyn ToolCommandExecutor,
    messages: &mut Vec<Message>,
    persist: &mut (dyn FnMut(&Message) -> Result<()> + Send),
) -> Result<()> {
    match permission_notice(&state.announced_permissions, permissions, executor) {
        Some(notice) => append_message(messages, notice, persist),
        None => Ok(()),
    }
}

/// Compare the current tool loadout with the previous declaration and
/// return the update to send at this point in the conversation, if anything changed.
fn mid_convo_updates(
    state: &mut MidConvoState,
    identity: (&str, &str, &str),
    tools: &[ToolSpec],
) -> Option<Vec<MidConvoUpdate>> {
    let declarations = tools.iter().map(pi_tool_definition).collect::<Vec<_>>();
    let previous_tools = std::mem::replace(&mut state.tools, declarations.clone());

    // A newly selected model receives a full declaration. Replaying the
    // previous model's delta would duplicate the prompt and could hide tools.
    if state
        .identity
        .as_ref()
        .map(|(provider, api, model)| (provider.as_str(), api.as_str(), model.as_str()))
        != Some(identity)
    {
        state.identity = Some((
            identity.0.to_owned(),
            identity.1.to_owned(),
            identity.2.to_owned(),
        ));
        return None;
    }
    if previous_tools == declarations {
        return None;
    }

    let mut update = MidConvoUpdate::default();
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

/// A final reply supplied by a plugin that took over an eligible turn.
#[derive(Clone, Debug)]
pub(crate) struct PluginReply {
    pub(crate) plugin: String,
    pub(crate) text: String,
}

/// Result of one queued agent pass. `PendingSwitch` returns control to the
/// session so it can apply a queued model/thinking switch and resume at the
/// same turn number before the next provider request.
pub(crate) enum RunPromptOutcome {
    Completed(String),
    Failed(String),
    Cancelled,
    NoResponse,
    /// Multi-user room turn settled silently without persisting an assistant
    /// reply (for example when the Super Agent emitted `[[NO_REPLY]]`).
    Silent,
    PendingSwitch {
        next_turn: usize,
        allow_follow_up: bool,
    },
}

/// Steering ends just the provider request. Cancellation ends the whole run.
enum RequestOutcome {
    Completed(Result<Completion>),
    Steered(Option<Completion>),
    Cancelled,
}

fn is_private_tool(name: &str) -> bool {
    name == crate::runtime::computer_use::TOOL_NAME
        || crate::protocol::browser_use::canonical_tool_name(name)
            == crate::protocol::browser_use::TOOL_NAME
}

fn redact_assistant_message_secrets(
    message: &mut Message,
    redactor: &crate::runtime::privacy::SecretRedactor,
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
    redactor: &crate::runtime::privacy::SecretRedactor,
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
    pub(crate) computer_use: Option<&'a crate::runtime::ComputerUseControl>,
    pub(crate) browser: Option<&'a crate::runtime::BrowserControl>,
    pub(crate) host_task_desktop_workspace: Option<&'a Path>,
    pub(crate) reviewer: Option<&'a dyn AutoReviewer>,
    pub(crate) tool_execution_mode: ToolExecutionMode,
    pub(crate) interaction: Option<&'a InteractionClient>,
    pub(crate) session_allowed_tools: &'a mut HashSet<String>,
    pub(crate) mcp: &'a mut McpClientManager,
    pub(crate) plugins: Option<&'a PluginManager>,
    pub(crate) session_id: &'a str,
    pub(crate) session_search:
        Option<(&'a crate::runtime::SessionStore, crate::runtime::SessionId)>,
    pub(crate) plugin_actions: Option<&'a Arc<PluginActions>>,
    pub(crate) goal: &'a mut GoalState,
    pub(crate) live_goals: Option<&'a crate::runtime::SessionGoalControl>,
    pub(crate) automatic_goal: bool,
    pub(crate) todos: &'a mut TodoState,
    pub(crate) subagent_config: &'a SubagentConfig,
    pub(crate) background_subagents: Option<&'a BackgroundSubagentManager>,
    pub(crate) mid_convo_state: &'a mut MidConvoState,
    /// Input that opens the pass; `None` starts from queued input.
    pub(crate) prompt: Option<UserInput>,
    /// Final text supplied by a plugin for this pass instead of a provider request.
    pub(crate) plugin_takeover: Option<PluginReply>,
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
    pub(crate) ultracode_enabled: bool,
    pub(crate) retry_policy: RetryPolicy,
    pub(crate) retry_control: &'a RetryControlHandle,
    pub(crate) retry_excluded_messages: &'a mut HashSet<usize>,
    pub(crate) message_entry_ids: Option<&'a Mutex<Vec<crate::runtime::EntryId>>>,
    pub(crate) start_turn: usize,
    pub(crate) start_with_follow_up: bool,
    pub(crate) pending_switch: Option<&'a PendingSwitchHandle>,
    pub(crate) multi_user_mode: crate::runtime::multi_user::SuperAgentTurnMode,
    pub(crate) multi_user: Option<&'a crate::runtime::multi_user::MultiUserContext>,
    pub(crate) redactor: Option<&'a crate::runtime::privacy::SecretRedactor>,
    pub(crate) initial_room_class: Option<crate::protocol::RoomMessageClass>,
}

pub(crate) struct SessionRunPermissions<'a> {
    pub(crate) executor_handle: &'a Mutex<Arc<dyn ToolCommandExecutor>>,
    pub(crate) capabilities: &'a std::sync::RwLock<Option<Value>>,
    pub(crate) sandbox_review: bool,
    pub(crate) resource_turn: &'a mut Option<crate::runtime::sandbox::resources::ResourceTurn>,
    pub(crate) control: Option<&'a crate::runtime::SessionPermissionControl>,
    pub(crate) executor_settings: &'a mut crate::runtime::session::CommandSandboxSettings,
    pub(crate) multi_user: &'a crate::runtime::multi_user::MultiUserContext,
    /// The Project's environment variables, which a rebuilt executor installs
    /// on every command it starts. Empty without a Project.
    pub(crate) project_environment: Vec<(String, String)>,
}

impl SessionRunPermissions<'_> {
    fn publish(&self, permissions: &SessionPermissions) {
        if let Some(control) = self.control {
            control.publish_if_current(permissions);
        } else {
            *self
                .capabilities
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                permissions.sandbox_capabilities(self.sandbox_review);
        }
    }

    fn refresh(
        &mut self,
        permissions: &mut SessionPermissions,
        grants: &mut HashSet<String>,
        tool_dir: &Path,
        workspace: &ToolWorkspace,
        executor: &mut Arc<dyn ToolCommandExecutor>,
        plan_approved: bool,
    ) {
        // Copied rather than shared, so that work which is already running
        // keeps the permissions it started with.
        permissions.collaborator_run |= self.multi_user.is_collaborator_run();
        if !permissions.multi_user_privacy && self.multi_user.is_privacy_enforced() {
            // The first guest joined after the run had started. What the owner
            // approved for the session was not meant for guests. A new approval
            // lifetime would also stop the work that is already running.
            grants.clear();
            permissions.resources.clear();
            permissions.multi_user_privacy = true;
            workspace.set_privacy_filter(true);
            executor.set_strip_sensitive_env(true);
            self.publish(permissions);
        }
        let changed = self
            .control
            .is_some_and(|control| control.refresh(permissions, grants));
        // The approval tool updates the running permissions directly. Reconcile
        // that transition even if no frontend sent a settings change.
        if !changed && !plan_approved {
            return;
        }
        if crate::runtime::session::run_executor_needs_update(
            executor.as_ref(),
            *self.executor_settings,
            permissions,
        ) {
            *self.executor_settings = crate::runtime::session::rebuild_command_executor_for_session(
                tool_dir,
                permissions.host_task_checkout.clone().as_deref(),
                workspace.workspace_trusted,
                self.project_environment.clone(),
                executor,
                self.executor_handle,
                permissions,
                *self.executor_settings,
            );
            executor.set_strip_sensitive_env(permissions.protects_host_secrets());
        }
        // Leaving a read-only plan can re-enable scoped requests even if the
        // configured sandbox is also read-only and the executor stays put.
        self.publish(permissions);
        let access = permissions.tool_file_access();
        workspace.set_file_access(access.read_outside, access.write_outside);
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
    pub(crate) publish_preview: Option<&'a mut crate::runtime::html_preview::PreviewPublisher<'a>>,
    pub(crate) persist_plan:
        &'a mut (dyn FnMut(&crate::runtime::permissions::PlanState) -> Result<()> + Send),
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
) -> Result<RunPromptOutcome> {
    let mut codemode_store = CodeModeStore::default();
    let mut workflows = WorkflowRegistry::default();
    let mut retry_excluded_messages = HashSet::new();
    let retry_control = RetryControlHandle::default();
    let compaction_active = AtomicBool::new(false);
    let mut persist_codemode_store = |_writes: &StoreWrites| -> Result<()> { Ok(()) };
    let mut persist_plan =
        |_plan: &crate::runtime::permissions::PlanState| -> Result<()> { Ok(()) };
    let mut persist_retry_exclusion =
        |_message_index: usize, _reason: &str| -> Result<()> { Ok(()) };
    let mut command_executor = Arc::clone(command_executor);
    let child_privacy = permissions.multi_user_privacy;
    let context = PromptRunContext {
        computer_use: subagent_config.computer_use.as_ref(),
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
        plugin_takeover: None,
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
            reserve_tokens: crate::runtime::DEFAULT_COMPACTION_RESERVE_TOKENS,
            keep_recent_tokens: crate::runtime::DEFAULT_COMPACTION_KEEP_RECENT_TOKENS,
        },
        compaction_trigger_percent: None,
        compaction_active: &compaction_active,
        auto_retry_enabled: true,
        ultracode_enabled: false,
        retry_policy: RetryPolicy {
            max_retries: crate::runtime::DEFAULT_RETRY_MAX_RETRIES,
            base_delay_ms: crate::runtime::DEFAULT_RETRY_BASE_DELAY_MS,
            max_agent_delay_ms: crate::runtime::DEFAULT_RETRY_MAX_AGENT_DELAY_MS,
        },
        retry_control: &retry_control,
        retry_excluded_messages: &mut retry_excluded_messages,
        message_entry_ids: None,
        start_turn: 1,
        start_with_follow_up: false,
        pending_switch: None,
        multi_user_mode: crate::runtime::multi_user::SuperAgentTurnMode::SingleUser,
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
    run_prompt_inner(context, callbacks, None).await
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
    mut recorder: Option<&mut super::session_checkpoint::Recorder>,
) -> Result<RunPromptOutcome> {
    let outcome = run_prompt_inner(context, callbacks, recorder.as_deref_mut()).await;
    // Cancellation and tool errors can leave real edits behind, too.
    if let Some(recorder) = recorder
        && let Err(error) = recorder.finish().await
    {
        log::warn!("Could not save workspace checkpoint: {error:#}");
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
        control: &crate::runtime::SessionGoalControl,
        goal: &mut GoalState,
        todos: &TodoState,
        persist: &mut dyn FnMut(&GoalState) -> Result<()>,
        sink: &mut dyn FnMut(AgentEvent) -> Result<()>,
    ) -> Result<()> {
        self.account(goal, Instant::now(), 0);
        control.apply_pending(goal, todos, persist, sink, None)
    }
}

// Subagent tools re-enter the prompt loop. Keep its future off both the caller's
// stack and the recursive tool future's concrete type.
fn run_prompt_inner<'run, 'ctx: 'run, 'cb: 'run>(
    context: PromptRunContext<'ctx>,
    callbacks: PromptRunCallbacks<'cb>,
    recorder: Option<&'run mut super::session_checkpoint::Recorder>,
) -> futures_util::future::BoxFuture<'run, Result<RunPromptOutcome>> {
    Box::pin(run_prompt_body(context, callbacks, recorder))
}

async fn run_prompt_body(
    context: PromptRunContext<'_>,
    callbacks: PromptRunCallbacks<'_>,
    mut recorder: Option<&mut super::session_checkpoint::Recorder>,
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
        mut plugin_takeover,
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
        ultracode_enabled,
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
    tool_workspace.ensure_read_state_seeded(messages).await;
    let plugin_reviewer = plugins
        .filter(|p| p.has_seam("permission_reviewer"))
        .map(|p| {
            crate::runtime::plugins::PluginAutoReviewer::new(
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
        config: subagent_config,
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
            first_message.and_then(crate::runtime::team::title_from_message),
        )
    });
    let _team_run = _team_run.flatten();
    let catalog_allowlist =
        crate::runtime::browser_use::catalog_allowlist(allowed_tools, browser.is_some());
    let (_, _, model_id) = provider.history_identity();
    let model_compat = provider
        .model_record()
        .and_then(|record| record.compat.clone());
    let mut catalog = ModelToolCatalog::new(
        mcp,
        plugins,
        catalog_allowlist.as_deref(),
        subagent_config.codemode_mode,
        session_search.is_some(),
        compact_tool_catalog,
        EditToolPreference::for_model(model_id, model_compat.as_ref()),
    )?;
    catalog.restrict_to_workspace(tool_workspace);
    let codex_clock =
        allowed_tools.is_none() && persistent::codex_budget(provider, request_options).is_some();
    if codex_clock {
        catalog.direct.push(persistent::clock_spec());
    }
    if !permissions.action_review.enabled() {
        catalog.remove(crate::runtime::action_review::TOOL_NAME);
    }
    if !permissions.web_search.enabled() {
        catalog.disable_web_search();
    }
    let host_task = permissions.host_task_checkout.is_some();
    let mut desktop = if allowed_tools
        .is_none_or(|tools| tools.contains(crate::runtime::computer_use::TOOL_NAME))
        && !permissions.plan.is_active()
    {
        computer_use
            .and_then(|control| {
                use crate::runtime::computer_use::DesktopTool;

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
                crate::runtime::model_selection::model_record_for_identity(provider_id, model_id)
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
        && permissions.effective_sandbox_mode()
            != crate::runtime::permissions::SandboxMode::ReadOnly
        && allowed_tools.is_none_or(|tools| tools.contains("write"));
    if host_task || desktop.is_some() {
        catalog.remove(crate::runtime::computer_use::TOOL_NAME);
    }
    if let Some(desktop) = &desktop {
        catalog.add_optional(desktop.definition(desktop_export));
    }
    let browser = browser.filter(|_| {
        !host_task
            && !permissions.plan.is_active()
            && permissions.effective_sandbox_mode()
                != crate::runtime::permissions::SandboxMode::ReadOnly
            && allowed_tools.is_none_or(|tools| {
                tools
                    .iter()
                    .any(|name| crate::protocol::browser_use::is_tool_name(name))
            })
    });
    if browser.is_some() {
        catalog.add_optional(crate::runtime::browser_use::definition());
    }
    let mut browser_observations: Vec<(
        String,
        crate::runtime::browser_use::Observation,
        CancellationToken,
    )> = Vec::new();
    let mut desktop_frame: Option<(String, PiInputContent)> = None;
    let mut desktop_accessibility: Option<(String, PiInputContent)> = None;
    let mut desktop_context_generation = None;
    if host_task && let Some(ask) = catalog.direct.iter_mut().find(|tool| tool.name == "ask") {
        ask.description = "Sends a question to the originating Host. This call waits for the answer before the task resumes.".to_owned();
        ask.input_schema["properties"]["blocking"]["default"] = serde_json::json!(true);
    }
    if allowed_tools.is_none()
        && interaction.is_some_and(|client| client.host_coordination_available())
    {
        catalog.remove(tools::host_coordination::TOOL_NAME);
        catalog.add_optional(tools::host_coordination::definition());
    }
    if publish_preview.is_some()
        && allowed_tools
            .is_none_or(|allowed| allowed.contains(crate::runtime::html_preview::TOOL_NAME))
    {
        catalog.add_optional(crate::runtime::html_preview::tool_spec());
    }
    let catalog_has_subagent_tool = catalog.direct.iter().any(|tool| tool.name == "agent")
        || catalog.deferred.iter().any(|tool| tool.name == "agent");
    let has_subagent_tool = !permissions.plan.is_active() && catalog_has_subagent_tool;
    if let Some(super_agent_tools) =
        crate::runtime::multi_user::super_agent_turn_allowlist(multi_user_mode, has_subagent_tool)
    {
        catalog.retain_super_agent_tools(&super_agent_tools);
    }
    let starting_from_queue = prompt.is_none();
    let mut pending_wire_messages = Vec::new();
    let mut queued_for_turn = Vec::new();
    let mut retry_attempt = 0_u32;
    let mut overflow_recovery_attempted = false;
    let mut overflow_compacted = false;
    // Only the session's own agent keeps its plan. A child reports to it, and
    // plan mode and a shared room decide the next step elsewhere.
    let tells_work_state = session_permissions.is_some()
        && plugin_takeover.is_none()
        && multi_user_mode == crate::runtime::multi_user::SuperAgentTurnMode::SingleUser;
    let work_notice = |todos: &TodoState,
                       goal: &GoalState,
                       workflows: &WorkflowRegistry,
                       executor: &dyn ToolCommandExecutor,
                       permissions: &SessionPermissions,
                       messages: &[Message],
                       ended: bool| {
        if !tells_work_state || permissions.plan.is_active() {
            return None;
        }
        let delegates = !permissions.plan.is_active() && catalog_has_subagent_tool;
        WorkState::read(
            todos,
            goal,
            background_subagents,
            workflows,
            Some(executor),
            session_id,
            delegates,
        )
        .notice(messages, ended)
    };
    // Results of background work arrive as notifications, in the prompt of a
    // session that was idle and in the queue of one that was not.
    let mut work_ended = prompt
        .as_ref()
        .is_some_and(|prompt| prompt.kind == crate::runtime::model::UserInputKind::Notification);
    if let Some(prompt) = prompt {
        // The prompt that opens the pass stays the last message, so a change
        // made since the previous pass is announced before it.
        if plugin_takeover.is_none() {
            if let Some(settings) = session_permissions.as_mut() {
                settings.refresh(
                    permissions,
                    session_allowed_tools,
                    tool_dir,
                    tool_workspace,
                    command_executor,
                    false,
                );
            }
            announce_permissions(
                mid_convo_state,
                permissions,
                command_executor.as_ref(),
                messages,
                persist,
            )?;
        }
        if !work_ended
            && let Some(notice) = work_notice(
                todos,
                goal,
                workflows,
                command_executor.as_ref(),
                permissions,
                messages,
                false,
            )
        {
            append_message(messages, notice, persist)?;
        }
        let message = prompt.into_message_with_class(initial_room_class);
        append_message(messages, message.clone(), persist)?;
        pending_wire_messages.push(message);
    }
    // Computed once per turn so a retried request resends the same update instead of
    // losing it, and cleared when the turn advances.
    let mut pending_mid_convo: Option<Vec<MidConvoUpdate>>;
    let mut poll_guard = PollGuard::default();
    let mut turn = start_turn;
    let mut working_on_goal_alone = automatic_goal;
    const GOAL_CONTINUATION_STOPPED: &str = "Automatic goal continuation stopped";
    loop {
        let _has_subagent_tool = !permissions.plan.is_active() && catalog_has_subagent_tool;
        if let Some(control) = live_goals {
            control.apply_pending(goal, todos, persist_goal, sink, None)?;
            if let Some(update) = control.take_objective_update(goal) {
                let message = UserInput::developer(update).into_message_with_class(None);
                append_message(messages, message, persist)?;
            }
            if working_on_goal_alone
                && control.stopped_automatic(goal)
                && queued_for_turn.is_empty()
            {
                if retry_attempt > 0 {
                    emit_retry_aborted(sink, retry_attempt, GOAL_CONTINUATION_STOPPED)?;
                }
                return Ok(RunPromptOutcome::NoResponse);
            }
        }
        let request_goal_id = goal.active().map(|goal| goal.id);
        let request_goal_revision =
            live_goals.map_or(0, crate::runtime::SessionGoalControl::revision);
        if let Some(control) = live_goals {
            control.begin_request(goal);
        }
        // The team is read at every turn: the agent may have joined one during the run.
        if let Some(queue) = queue
            && !session_id.is_empty()
            && let Some((_, root)) = subagent_config.team.current(session_id)
        {
            for message in crate::runtime::team::drain(&root, session_id).unwrap_or_default() {
                if message.restricted_desktop {
                    subagent_config.team.disable_desktop_if_restricted();
                }
                match message.mode.as_str() {
                    "steer" => {
                        queue.steer(crate::runtime::team::format_message(&message));
                    }
                    "stop" => cancellation.cancel(),
                    _ => {
                        queue.follow_up(crate::runtime::team::format_message(&message));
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
        let steering = AgentQueueHandle::watch_steering(queue);
        // A plugin taking over this prompt answers it now. Queued input stays
        // queued so the session can run the next pass against it.
        if plugin_takeover.is_none()
            && let Some(queue) = queue
        {
            if queued_for_turn.is_empty() {
                // A pass that starts from the queue has no other work that a
                // follow-up would have to wait for.
                let allow_follow_up = (turn == 1 && starting_from_queue)
                    || (turn == start_turn && start_with_follow_up);
                queued_for_turn = queue
                    .take_inputs_for_turn(
                        allow_follow_up,
                        image_resize_options(provider, auto_resize_images),
                        cancellation,
                        redactor,
                        |run_id| {
                            crate::runtime::workflow::collect_completion(
                                workflows,
                                run_id,
                                session_allowed_tools,
                                &mut *sink,
                            )
                        },
                    )
                    .await?;
            }
            if turn == 1
                && starting_from_queue
                && pending_wire_messages.is_empty()
                && queued_for_turn
                    .iter()
                    .all(|input| input.intent == crate::protocol::MessageIntent::ChatOnly)
            {
                record_room_chatter(&mut queued_for_turn, messages, persist, sink)?;
                if cancellation.is_cancelled() {
                    sink(AgentEvent::AgentCancelled)?;
                    return Ok(RunPromptOutcome::Cancelled);
                }
                return Ok(RunPromptOutcome::NoResponse);
            }
            if !queued_for_turn.is_empty() {
                working_on_goal_alone = false;
            }
            if let Some(multi_user) = multi_user {
                for input in &queued_for_turn {
                    // Room chatter asks nothing of the agent.
                    if input.intent != crate::protocol::MessageIntent::ChatOnly {
                        multi_user.note_run_input(input.author.as_ref());
                    }
                }
            }
            if queued_for_turn
                .iter()
                .any(|input| input.kind == crate::runtime::model::UserInputKind::User)
                && let Some(settings) = session_permissions.as_mut()
            {
                *settings.resource_turn = Some(permissions.resources.begin_turn());
                settings.publish(permissions);
            }
        }
        // Whose input this request answers decides what it may do, so the
        // permissions and the tools that depend on them come after that input.
        if let Some(settings) = session_permissions.as_mut() {
            settings.refresh(
                permissions,
                session_allowed_tools,
                tool_dir,
                tool_workspace,
                command_executor,
                false,
            );
        }
        // The catalog outlives a turn. Rebuild the shell schema after a
        // permission change and before rendering any nested declarations.
        let access_review = AccessReview::new(
            interaction,
            reviewer.is_some() && permissions.effective_axes().auto_review,
        );
        catalog.apply_sandbox_tools(permissions, access_review);
        if catalog_allowlist.is_none() {
            catalog.collect_search_tools(mcp);
        }
        catalog.promote_goal_if_present(goal.current().is_some());
        catalog.promote_ultracode_if_present(ultracode_enabled);
        let mut catalog = catalog.for_turn(
            tool_dir,
            permissions,
            !session_id.is_empty() && subagent_config.team.available(),
        );
        let mut tool_specs = catalog.for_provider(
            messages,
            mcp,
            subagent_config.codemode_inline_budget,
            provider,
        );
        let mut turn_tool_mask = None;
        // A request follows from here on. The results of the previous calls
        // are all in place, and the input this turn adds comes after the notice.
        if plugin_takeover.is_none() {
            announce_permissions(
                mid_convo_state,
                permissions,
                command_executor.as_ref(),
                messages,
                persist,
            )?;
            for message in queued_for_turn.drain(..) {
                if matches!(
                    message.kind,
                    crate::runtime::model::UserInputKind::User
                        | crate::runtime::model::UserInputKind::Notification
                ) {
                    poll_guard.reset();
                }
                work_ended |= message.kind == crate::runtime::model::UserInputKind::Notification;
                let room_class = (message.intent == crate::protocol::MessageIntent::ChatOnly)
                    .then_some(crate::protocol::RoomMessageClass::Chitchat);
                let message = message.into_message_with_class(room_class);
                append_message(messages, message.clone(), persist)?;
                pending_wire_messages.push(message);
            }
            let ended = std::mem::take(&mut work_ended);
            if ended {
                poll_guard.reset();
            }
            if let Some(notice) = work_notice(
                todos,
                goal,
                workflows,
                command_executor.as_ref(),
                permissions,
                messages,
                ended,
            ) {
                append_message(messages, notice, persist)?;
            }
        }

        permissions.update_review_task(messages);
        sink(AgentEvent::TurnStart { turn })?;
        for message in pending_wire_messages.drain(..) {
            emit_message_start_end(&message, sink)?;
        }
        if let Some(reply) = plugin_takeover.take() {
            if cancellation.is_cancelled() {
                return finish_cancelled(
                    messages,
                    String::new(),
                    Vec::new(),
                    request_options.thinking_name().map(str::to_owned),
                    turn,
                    false,
                    None,
                    provider,
                    Vec::new(),
                    persist,
                    sink,
                )
                .map(|()| RunPromptOutcome::Cancelled);
            }
            return finish_plugin_reply(
                messages,
                reply,
                turn,
                provider,
                request_options,
                persist,
                sink,
            );
        }
        if let Some(plugins) = plugins
            && plugins.subscribes(crate::runtime::plugins::PluginEventName::BeforeTurn)
        {
            let available_names: Vec<String> = tool_specs
                .specs
                .iter()
                .map(|spec| spec.name.clone())
                .collect();
            let mask = plugins
                .bus_with_actions(plugin_actions.cloned())
                .before_turn(turn, &available_names, tool_dir, session_id)
                .await;
            if !mask.is_noop() {
                // Discovery and execution must agree about the capabilities of this turn.
                mask.apply(&mut catalog.to_mut().deferred);
                mask.apply(&mut catalog.to_mut().direct);
                tool_specs = catalog.for_provider(
                    messages,
                    mcp,
                    subagent_config.codemode_inline_budget,
                    provider,
                );
                mask.apply(&mut tool_specs.specs);
                turn_tool_mask = Some(mask);
            }
        }
        if session_permissions.is_some()
            && !cancellation.is_cancelled()
            && let (Some(manager), Some(queue)) = (background_subagents, queue)
            && manager.take_recovery(session_id)
        {
            let enabled = tool_workspace.workspace_trusted
                && !host_task
                && !permissions.plan.is_active()
                && multi_user_mode == crate::runtime::multi_user::SuperAgentTurnMode::SingleUser
                && tool_specs.offers_coordination("agent")
                && !plugins.is_some_and(|plugins| {
                    plugins.subscribes(crate::runtime::plugins::PluginEventName::ToolCall)
                });
            let mut recovery = tools::SubagentRecovery {
                manager,
                root: tool_dir,
                workspace: tool_workspace,
                executor: command_executor,
                permissions,
                grants: session_allowed_tools,
                interaction,
                config: subagent_config,
                queue,
                cancellation,
                steering: &steering,
                via_tool_call: tool_specs.specs.iter().any(|tool| tool.name == "tool_call")
                    && !tool_specs.specs.iter().any(|tool| tool.name == "agent"),
                enabled,
            };
            if let Some(text) = Box::pin(recovery.run(messages)).await {
                let message = Message::Notification {
                    text,
                    timestamp: unix_timestamp_ms(),
                    display: true,
                };
                append_message(messages, message.clone(), persist)?;
                emit_message_start_end(&message, sink)?;
            }
        }
        let make_system_prompt = |tools: &mut RequestTools, goal: &GoalState| {
            let mut prompt = model_system_prompt_for_mode(
                base_system_prompt,
                tools,
                provider,
                ultracode_enabled,
            );
            if session_permissions.is_some() {
                prompt = crate::runtime::session::active_system_prompt_with_ultracode(
                    &prompt,
                    permissions,
                    access_review,
                    ultracode_enabled,
                );
                if let Some(goal_context) = goal.request_context() {
                    prompt.push_str("\n\n");
                    prompt.push_str(&goal_context);
                }
            }
            Environment {
                working_directory: tool_dir,
                workspace: tool_workspace,
                permissions,
                executor: command_executor.as_ref(),
                offers_shell: tools.offers_shell(),
                resource_review: access_review.resources,
            }
            .append_to(&mut prompt);
            if multi_user_mode != crate::runtime::multi_user::SuperAgentTurnMode::SingleUser {
                let participants = multi_user
                    .map(crate::runtime::multi_user::MultiUserContext::participants)
                    .unwrap_or_default();
                let active_runs = background_subagents
                    .map(BackgroundSubagentManager::runs)
                    .unwrap_or_default();
                prompt.push_str("\n\n");
                prompt.push_str(&crate::runtime::multi_user::super_agent_system_prompt(
                    multi_user_mode,
                    &participants,
                    &active_runs,
                    tools.specs.iter().any(|tool| tool.name == "agent"),
                ));
            }
            prompt
        };
        let mut system_prompt_buf = make_system_prompt(&mut tool_specs, goal);
        let system_prompt = system_prompt_buf.as_str();
        if cancellation.is_cancelled() {
            return finish_cancelled(
                messages,
                String::new(),
                Vec::new(),
                request_options.thinking_name().map(str::to_owned),
                turn,
                false,
                None,
                provider,
                Vec::new(),
                persist,
                sink,
            )
            .map(|()| RunPromptOutcome::Cancelled);
        }

        let events = CompactionGoalEvents::new(sink, message_entry_ids);

        let mut compaction_events = |event| events.compact_event(event);
        let mut request_view = None;
        let work = compaction::compact_if_needed(
            auto_compaction_enabled,
            provider,
            messages,
            system_prompt,
            &tool_specs.specs,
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
                Vec::new(),
                request_options.thinking_name().map(str::to_owned),
                turn,
                false,
                None,
                provider,
                Vec::new(),
                persist,
                sink,
            )
            .map(|()| RunPromptOutcome::Cancelled);
        }
        let compacted = std::mem::take(&mut overflow_compacted)
            || matches!(compaction, compaction::CompactionOutcome::Compacted(_));
        if compacted
            && let Some(notice) = work_notice(
                todos,
                goal,
                workflows,
                command_executor.as_ref(),
                permissions,
                messages,
                false,
            )
        {
            append_message(messages, notice, persist)?;
            request_view = None;
        }
        // The summary may leave out what subagents delivered, and nothing else
        // would bring it up again.
        if compacted
            && session_permissions.is_some()
            && multi_user_mode == crate::runtime::multi_user::SuperAgentTurnMode::SingleUser
            && let Some(manager) = background_subagents
            && let Some(changes) = tools::list_open_changes(subagent_config, manager, false).await
        {
            append_message(
                messages,
                UserInput::notification(changes).into_message_with_class(None),
                persist,
            )?;
            request_view = None;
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
            if working_on_goal_alone && control.stopped_automatic(goal) {
                if retry_attempt > 0 {
                    emit_retry_aborted(sink, retry_attempt, GOAL_CONTINUATION_STOPPED)?;
                }
                return Ok(RunPromptOutcome::NoResponse);
            }
            if goal.current().is_some() {
                catalog.to_mut().promote_goal_if_present(true);
            }
            tool_specs = catalog.for_provider(
                messages,
                mcp,
                subagent_config.codemode_inline_budget,
                provider,
            );
            if let Some(mask) = &turn_tool_mask {
                mask.apply(&mut tool_specs.specs);
            }
            system_prompt_buf = make_system_prompt(&mut tool_specs, goal);
            control.begin_request(goal);
        }
        let mut tool_specs = tool_specs.specs;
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
            && plugins.subscribes(crate::runtime::plugins::PluginEventName::ContextBuild)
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
            .and_then(crate::runtime::computer_use::DesktopTool::observation_permit)
            .filter(|permit| Some(permit.generation) == desktop_context_generation)
        {
            // A failed capture can clear the frame while keeping the desktop grant open.
            if desktop_frame.is_some()
                && !desktop
                    .as_ref()
                    .is_some_and(crate::runtime::computer_use::DesktopTool::has_live_frame)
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
        let browser_lifetime = browser.map(crate::runtime::BrowserControl::current_lifetime);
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
            != crate::runtime::multi_user::SuperAgentTurnMode::SingleUser
            || multi_user.is_some_and(|ctx| ctx.is_active(messages));
        if multi_user_active {
            context_messages = std::borrow::Cow::Owned(
                crate::runtime::multi_user::project_room_context_messages(&context_messages, true)
                    .into_owned(),
            );
        }
        let request_tool_names = tool_specs
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<HashSet<_>>();
        let local_discovery = request_tool_names.contains("tool_call").then(|| {
            deferred_tools::Discovery::from_messages(&context_messages)
                .with_json_string_arguments(provider.tool_call_uses_json_string())
        });
        // The request's context is complete here: the frontends show it before the response
        // starts, and the response streams onto it.
        let context_window = provider.context_window();
        let request_tokens = (context_window > 0).then(|| {
            crate::runtime::provider::estimate::estimate_context_tokens(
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
        let mut pending_assistant_start = pending_pi_assistant_event_value(
            provider_id,
            api,
            model_id,
            provider_thinking_level,
            assistant_timestamp,
        )?;
        let mut streamed_text = String::new();
        let mut streamed_content = StreamedAssistantContent::default();
        let sink_ref = Mutex::new(&mut *sink);
        let sink_error = Mutex::new(None::<String>);
        let stream_started = AtomicBool::new(false);
        let stream_terminal = AtomicBool::new(false);
        // In multi-user turns, buffer only the tiny prefix that could still be
        // `[[NO_REPLY]]` so silent decisions never leak sentinel tokens to UIs.
        let sentinel_buffer = Mutex::new(
            (multi_user_mode != crate::runtime::multi_user::SuperAgentTurnMode::SingleUser
                && turn == 1)
                .then(String::new),
        );
        // Tracks TTFT and active writing duration directly on the provider stream so prefill
        // waits, unstreamed or summarized reasoning, initial buffered bursts, inter-block
        // pauses, and post-token server work do not distort token speed.
        let mut request_started = Instant::now();
        let stream_timing = Mutex::new(ResponseStreamTiming::new(request_started));
        let mut request_clock = GoalWorkClock::new(request_goal_id, request_started);
        let retry_response = RetryResponseObserver::default();
        let mut private_tool_stream_blocks = HashSet::new();
        if pending_mid_convo.is_none() {
            pending_mid_convo =
                mid_convo_updates(mid_convo_state, (provider_id, api, model_id), &tool_specs);
        }
        let mut observed_request_options =
            request_options_with_response_observer(request_options, retry_response.clone());
        observed_request_options.mid_convo = pending_mid_convo.clone();
        let client_deadline = persistent::prepare_codex_request(
            provider,
            messages,
            assistant_timestamp,
            &mut observed_request_options,
        );
        if let Some(deadline) = client_deadline {
            pending_assistant_start["reasoningDeadlineMs"] = deadline.into();
        }
        let inline_compaction_threshold = auto_compaction_enabled
            .then(|| {
                compaction::inline_threshold(
                    provider,
                    compaction_settings,
                    compaction_trigger_percent,
                    &observed_request_options,
                )
            })
            .flatten();
        observed_request_options.responses_compaction = inline_compaction_threshold
            .map(|threshold| crate::runtime::ResponsesCompactionMode::Inline { threshold });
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
                    report_streamed(crate::runtime::provider::estimate::text_length(&emitted))?;
                }
                Ok(())
            };
            let mut on_text = |text: &str| {
                stream_timing
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .observe_text(text, Instant::now());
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
                            || crate::runtime::multi_user::NO_REPLY_SENTINEL.starts_with(trimmed);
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
                report_streamed(crate::runtime::provider::estimate::text_length(&emitted))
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
                stream_timing
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .observe_stream_event(&event, Instant::now());
                if matches!(
                    &event,
                    AssistantStreamEvent::Done { .. } | AssistantStreamEvent::Error { .. }
                ) {
                    stream_terminal.store(true, Ordering::Relaxed);
                }
                let event = match event {
                    AssistantStreamEvent::TextDelta {
                        content_index,
                        delta,
                    } if redactor.is_some() => AssistantStreamEvent::TextDelta {
                        content_index,
                        delta: redactor.expect("checked").redact_text(&delta),
                    },
                    AssistantStreamEvent::TextEnd {
                        content_index,
                        content,
                    } if redactor.is_some() => AssistantStreamEvent::TextEnd {
                        content_index,
                        content: redactor.expect("checked").redact_text(&content),
                    },
                    AssistantStreamEvent::ThinkingDelta {
                        content_index,
                        delta,
                    } if redactor.is_some() => AssistantStreamEvent::ThinkingDelta {
                        content_index,
                        delta: redactor.expect("checked").redact_text(&delta),
                    },
                    AssistantStreamEvent::ThinkingEnd {
                        content_index,
                        content,
                    } if redactor.is_some() => AssistantStreamEvent::ThinkingEnd {
                        content_index,
                        content: redactor.expect("checked").redact_text(&content),
                    },
                    other => other,
                };
                // Record redacted streamed blocks before sentinel deferral so an aborted turn
                // persists every thinking and text fragment that was already received.
                streamed_content.observe_stream_event(&event);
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
                    AssistantStreamEvent::ToolCallStart {
                        content_index,
                        id,
                        name,
                        ..
                    } if is_private_tool(&name) || name == "tool_call" => {
                        private_tool_stream_blocks.insert(content_index);
                        AssistantStreamEvent::ToolCallStart {
                            content_index,
                            id,
                            name: crate::protocol::browser_use::canonical_tool_name(&name)
                                .to_owned(),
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
                    } if is_private_tool(&name) || name == "tool_call" => {
                        let canonical_name =
                            crate::protocol::browser_use::canonical_tool_name(&name);
                        let arguments = if canonical_name == "tool_call" {
                            bridge_privacy::redact_arguments(&arguments)
                        } else if canonical_name == crate::protocol::browser_use::TOOL_NAME {
                            crate::runtime::browser_use::redact_input(&arguments)
                        } else {
                            crate::runtime::computer_use::redact_input(&arguments)
                        };
                        AssistantStreamEvent::ToolCallEnd {
                            content_index,
                            id,
                            name: canonical_name.to_owned(),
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
                        crate::runtime::provider::estimate::text_length(delta)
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
                    if request_options.reasoning == Some(crate::runtime::ThinkingLevel::Persistent)
                    {
                        persistent::restore_hosted_deadline(
                            provider,
                            messages,
                            &mut context_messages,
                        );
                    }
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
                    let interrupt = crate::runtime::provider::ResponseInterrupt::default();
                    let completion_future = provider.complete_turn(
                        &context_messages,
                        effective_system_prompt.as_ref(),
                        &tool_specs,
                        live_request_options
                            .as_ref()
                            .unwrap_or(&observed_request_options),
                        &interrupt,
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
                    let response = crate::runtime::SessionGoalControl::while_running(live_goals, Box::pin(async {
                        tokio::pin!(completion_future);
                        tokio::select! {
                            biased;
                            () = observation_revoked => None,
                            () = steering.wait(), if !cancellation.is_cancelled() => {
                                // Only an active Responses WebSocket can settle this request
                                // in place. Every other transport is dropped immediately.
                                let settled = if interrupt.request() {
                                    tokio::select! {
                                        biased;
                                        _ = cancellation.cancelled() => return Some(RequestOutcome::Cancelled),
                                        result = &mut completion_future => result.ok(),
                                    }
                                } else {
                                    None
                                };
                                Some(RequestOutcome::Steered(settled))
                            }
                            result = &mut completion_future => Some(RequestOutcome::Completed(result)),
                            _ = cancellation.cancelled() => Some(RequestOutcome::Cancelled),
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
                        crate::runtime::multi_user::project_room_context_messages(
                            &context_messages,
                            true,
                        )
                        .into_owned(),
                    );
                }
                desktop_request_cancellation = None;
                browser_request_cancellation = None;
                desktop_frame = None;
                desktop_accessibility = None;
                desktop_context_generation = None;
                retry_response.take();
                request_started = Instant::now();
                stream_timing
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .reset_attempt(request_started);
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
        let duration = request_started.elapsed();
        let steered = matches!(completion, RequestOutcome::Steered(_));
        let completion = match completion {
            RequestOutcome::Completed(result) => result,
            RequestOutcome::Steered(settled) => {
                let buffered = sentinel_buffer
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                // A drained response can contain finished items. Keep only those
                // items in history, never the streamed draft as fallback text.
                let reply = match settled {
                    Some(reply)
                        if matches!(reply.stop_reason.as_deref(), Some("stop" | "toolUse"))
                            && (!reply.content.is_empty()
                                || !reply.responses_timing.is_empty()) =>
                    {
                        streamed_text.clear();
                        reply
                    }
                    other => {
                        if buffered.is_some() {
                            streamed_text.clear();
                        }
                        Completion {
                            usage: other.and_then(|reply| reply.usage),
                            stop_reason: Some("steered".to_owned()),
                            ..Completion::default()
                        }
                    }
                };
                if stream_started.load(Ordering::Relaxed)
                    && !stream_terminal.load(Ordering::Relaxed)
                {
                    sink(AgentEvent::AssistantStream {
                        event: AssistantStreamEvent::Done {
                            stop_reason: reply.stop_reason.clone(),
                            usage: reply.usage.clone(),
                        },
                    })?;
                }
                Ok(reply)
            }
            RequestOutcome::Cancelled => {
                if stream_started.load(Ordering::Relaxed)
                    && !stream_terminal.load(Ordering::Relaxed)
                {
                    sink(AgentEvent::AssistantStream {
                        event: AssistantStreamEvent::Error {
                            reason: "aborted".to_owned(),
                            message: "Request was aborted".to_owned(),
                        },
                    })?;
                }
                let redacted_text = redactor
                    .map(|redactor| redactor.redact_text(&streamed_text))
                    .unwrap_or(streamed_text);
                let partial_content = streamed_content.into_content(&redacted_text);
                return finish_cancelled(
                    messages,
                    redacted_text,
                    partial_content,
                    request_options.thinking_name().map(str::to_owned),
                    turn,
                    stream_started.load(Ordering::Relaxed),
                    Some(assistant_timestamp),
                    provider,
                    Vec::new(),
                    persist,
                    sink,
                )
                .map(|()| RunPromptOutcome::Cancelled);
            }
        };
        let (retry_error_message, source_error) = match &completion {
            Err(error) => (Some(format!("{error:#}")), Some(error)),
            Ok(completion) if completion.stop_reason.as_deref() == Some("error") => (
                completion.error_message.clone(),
                completion.stream_error.as_ref(),
            ),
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
                let partial_content = streamed_content.into_content(&streamed_text);
                Completion {
                    text: streamed_text.clone(),
                    stop_reason: Some(if aborted { "aborted" } else { "error" }.to_owned()),
                    error_message: Some(if aborted {
                        "Request was aborted".to_owned()
                    } else {
                        format!("{error:#}")
                    }),
                    content: partial_content,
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
        let thinking_level = request_options.thinking_name().map(str::to_owned);
        let (mut assistant_message, mut tool_calls) = assistant_message_from_completion(
            &completion,
            provider_id,
            api,
            model_id,
            thinking_level,
            &streamed_text,
            assistant_timestamp,
            Some(duration.as_millis().min(u128::from(u64::MAX)) as u64),
        );
        if let Message::Assistant {
            replay: Some(replay),
            ..
        } = &mut assistant_message
        {
            replay.reasoning_deadline_ms = replay.reasoning_deadline_ms.or(client_deadline);
        }
        crate::runtime::computer_use::redact_assistant_message(&mut assistant_message);
        crate::runtime::browser_use::redact_assistant_message(&mut assistant_message);
        for call in &mut tool_calls {
            let name = crate::protocol::browser_use::canonical_tool_name(&call.name);
            if name != call.name {
                call.name = name.to_owned();
            }
        }
        if let Some(redactor) = redactor {
            redact_assistant_message_secrets(&mut assistant_message, redactor);
        }
        stream_timing
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .apply_to_message(&mut assistant_message, steered);
        let call_count = tool_calls.len();
        if !steered
            && multi_user_mode != crate::runtime::multi_user::SuperAgentTurnMode::SingleUser
            && call_count == 0
            && !matches!(stop_reason.as_deref(), Some("error" | "aborted"))
            && crate::runtime::multi_user::is_no_reply_sentinel(&completion.text)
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
            let reason = crate::runtime::CompactionReason::Threshold;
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
        let partial = stop_reason.as_deref() == Some("steered");
        if (!partial || !streamed_text.is_empty())
            && let Err(error) = append_message(messages, assistant_message, persist)
        {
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
        // A partial reply stays visible in the transcript. Exclude it from the
        // replacement request and future requests, even after a session resume.
        if partial && !streamed_text.is_empty() {
            retry_excluded_messages.insert(assistant_message_index);
            persist_retry_exclusion(assistant_message_index, "steered")?;
        }
        sink(AgentEvent::MessageEnd {
            message: assistant_event_value.clone(),
        })?;
        let response_tokens = usage.as_ref().map_or(0, ProviderUsage::goal_tokens);
        request_clock.account(goal, request_started + duration, response_tokens);
        if steered {
            // The server already has these calls in its response prefix. Pair
            // them with results before the new input, without dispatching them.
            let mut tool_results = Vec::with_capacity(call_count);
            for call in &tool_calls {
                tool_results.push(append_tool_result_message(
                    messages,
                    synthetic_interrupted_tool_result(call, "aborted before dispatch".to_owned()),
                    persist,
                    sink,
                )?);
            }
            sink(AgentEvent::TurnEnd {
                turn,
                tool_calls: call_count,
                usage,
                stop_reason: Some("steered".to_owned()),
                response_id,
                error_message: None,
                message: Some(assistant_event_value),
                tool_results,
            })?;
            turn = turn.saturating_add(1);
            continue;
        }
        // What the account's plan has left: the headers this response came with, or what the
        // provider last read from its own endpoint.
        if let Some(quota) = retry_observation
            .response
            .as_ref()
            .and_then(|response| crate::runtime::plan_quota_from_headers(&response.headers))
            .or_else(|| provider.plan_quota())
        {
            sink(AgentEvent::PlanQuota { quota })?;
        }
        if matches!(stop_reason.as_deref(), Some("error" | "aborted")) {
            let failure = error_message
                .clone()
                .unwrap_or_else(|| "the provider ended the request early".to_owned());
            // A replacement needs a fresh continuation for its own objective.
            // Retrying the previous request would replay the old instructions.
            let goal_stopped = |goal: &GoalState| {
                working_on_goal_alone
                    && live_goals.is_some_and(|control| {
                        control.stopped_automatic(goal)
                            || goal
                                .active()
                                .is_some_and(|active| Some(active.id) != request_goal_id)
                    })
            };
            let can_recover = stop_reason.as_deref() == Some("error")
                && !cancellation.is_cancelled()
                && !goal_stopped(goal);
            let context_overflow = can_recover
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
                        overflow_compacted = true;
                        turn = turn.saturating_add(1);
                        continue;
                    }
                    OverflowRecoveryOutcome::Cancelled => {
                        return Ok(RunPromptOutcome::Cancelled);
                    }
                    OverflowRecoveryOutcome::NotCompacted => {
                        return Ok(RunPromptOutcome::Failed(failure));
                    }
                }
            }
            if can_recover && let Some(delay_ms) = retry_delay {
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
                let resume_retry = tokio::sync::Notify::new();
                let delay = async {
                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => 0,
                        _ = retry_cancellation.cancelled() => 1,
                        () = resume_retry.notified() => 2,
                        () = steering.wait() => 2,
                        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => 2,
                    }
                };
                let delay_result = crate::runtime::SessionGoalControl::while_running(
                    live_goals,
                    Box::pin(delay),
                    |control| {
                        control.apply_pending(
                            goal,
                            todos,
                            persist_goal,
                            sink,
                            request_goal_id.map(|id| (id, &resume_retry)),
                        )?;
                        if goal_stopped(goal) {
                            retry_cancellation.cancel();
                        }
                        Ok(())
                    },
                )
                .await;
                retry_control.clear_retry_delay();
                match delay_result? {
                    0 => {
                        emit_retry_aborted(sink, retry_attempt, "Request was aborted")?;
                        sink(AgentEvent::AgentCancelled)?;
                        return Ok(RunPromptOutcome::Cancelled);
                    }
                    1 => {
                        let reason = if goal_stopped(goal) {
                            GOAL_CONTINUATION_STOPPED
                        } else {
                            "Retry was aborted"
                        };
                        emit_retry_aborted(sink, retry_attempt, reason)?;
                        return Ok(RunPromptOutcome::NoResponse);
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
            return Ok(RunPromptOutcome::Failed(failure));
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
            // Post-response compaction can change the transcript before this
            // pass returns. Keep the answer from the turn that just ended.
            let Message::Assistant { text, .. } = &messages[assistant_message_index] else {
                unreachable!("the completed turn appended an assistant message")
            };
            let answer = text.clone();
            let sync_turn_end_message = plugins
                .is_some_and(|p| p.subscribes(crate::runtime::plugins::PluginEventName::TurnEnd))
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
                        overflow_compacted = true;
                        turn = turn.saturating_add(1);
                        continue;
                    }
                    OverflowRecoveryOutcome::Cancelled => {
                        return Ok(RunPromptOutcome::Cancelled);
                    }
                    OverflowRecoveryOutcome::NotCompacted => {
                        return Ok(RunPromptOutcome::Failed(
                            "response was truncated at the model's output limit".to_owned(),
                        ));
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
                        return Ok(RunPromptOutcome::Cancelled);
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
                        return Ok(RunPromptOutcome::Cancelled);
                    }
                }
            }
            enforce_goal_budget(goal, todos, messages, persist, persist_goal, sink)?;
            if let Some((plugins, turn_end_msg)) = plugins.zip(sync_turn_end_message) {
                plugins
                    .bus_with_actions(plugin_actions.cloned())
                    .session_event(
                        crate::runtime::plugins::PluginEventName::TurnEnd,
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
                            redactor,
                            |run_id| {
                                crate::runtime::workflow::collect_completion(
                                    workflows,
                                    run_id,
                                    session_allowed_tools,
                                    &mut *sink,
                                )
                            },
                        )
                        .await?;
                    if queued_for_turn.is_empty() {
                        break;
                    }
                    if queued_for_turn
                        .iter()
                        .all(|input| input.intent == crate::protocol::MessageIntent::ChatOnly)
                    {
                        record_room_chatter(&mut queued_for_turn, messages, persist, sink)?;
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
                    return Ok(RunPromptOutcome::Cancelled);
                }
            }
            if permissions.plan.is_active()
                && session_permissions.is_some()
                && queued_for_turn.is_empty()
                && !matches!(
                    stop_reason.as_deref(),
                    Some("length" | "aborted" | "error" | "toolUse" | "deferred")
                )
                && let Some(plan) = extract_proposed_plan(&answer)
            {
                let previous_plan = permissions.plan.clone();
                permissions.plan.set_plan(plan.clone());
                if let Err(error) = persist_plan(&permissions.plan) {
                    permissions.plan = previous_plan;
                    return Err(error.context("could not persist plan state"));
                }
                if let Some(interaction) = interaction {
                    let request =
                        interaction.request(crate::runtime::InteractionKind::PlanApproval { plan });
                    let response = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => {
                            sink(AgentEvent::AgentCancelled)?;
                            return Ok(RunPromptOutcome::Cancelled);
                        }
                        response = request => response,
                    };
                    match response {
                        Ok(crate::runtime::InteractionResponse::Plan(
                            crate::runtime::PlanDecision::Execute,
                        )) => {
                            let previous = permissions.clone();
                            permissions.leave_plan_on_host();
                            if let Err(error) = persist_plan(&permissions.plan) {
                                *permissions = previous;
                                return Err(error.context("could not persist plan state"));
                            }
                            permissions.revoke_session_grants(session_allowed_tools);
                            if let Some(settings) = session_permissions.as_mut() {
                                settings.refresh(
                                    permissions,
                                    session_allowed_tools,
                                    tool_dir,
                                    tool_workspace,
                                    command_executor,
                                    true,
                                );
                            }
                            append_message(
                                messages,
                                Message::Notification {
                                    text: "Plan approved. Plan mode is off. Carry out the approved plan."
                                        .to_owned(),
                                    timestamp: unix_timestamp_ms(),
                                    display: false,
                                },
                                persist,
                            )?;
                            poll_guard.reset();
                            turn = turn.saturating_add(1);
                            continue;
                        }
                        Ok(crate::runtime::InteractionResponse::Plan(
                            crate::runtime::PlanDecision::Deny,
                        )) => {
                            let previous = permissions.plan.clone();
                            permissions.plan.clear_plan();
                            if let Err(error) = persist_plan(&permissions.plan) {
                                permissions.plan = previous;
                                return Err(error.context("could not persist plan state"));
                            }
                        }
                        Ok(crate::runtime::InteractionResponse::Plan(
                            crate::runtime::PlanDecision::KeepPlanning,
                        )) => {}
                        Ok(_) => {
                            sink(AgentEvent::Warning {
                                message: "Plan approval received a response of the wrong kind."
                                    .to_owned(),
                            })?;
                        }
                        Err(error) => {
                            sink(AgentEvent::Warning {
                                message: format!("Plan approval failed: {error:#}"),
                            })?;
                        }
                    }
                }
            }
            return Ok(match stop_reason.as_deref() {
                Some("length") => RunPromptOutcome::Failed(
                    "response was truncated at the model's output limit".to_owned(),
                ),
                Some("toolUse" | "deferred") => RunPromptOutcome::NoResponse,
                _ if answer.trim().is_empty() => RunPromptOutcome::NoResponse,
                _ => RunPromptOutcome::Completed(answer),
            });
        }

        // A completed response owns its tool batch. The next loop iteration
        // drains steering after these calls have reported their results.
        // Use the persisted call names, including deferred-tool wrappers, to
        // identify the same batches when reconstructing a checkpoint on resume.
        if let Some(recorder) = recorder.as_deref_mut()
            && tool_calls
                .iter()
                .any(|call| super::session_checkpoint::may_write(&call.name, &call.input))
        {
            // A missing file checkpoint cannot prevent the requested tools from running.
            let warning = recorder.begin(cancellation).await.unwrap_or_else(|error| {
                Some(format!(
                    "Workspace checkpoint unavailable for this tool batch: {error:#}"
                ))
            });
            if let Some(message) = warning {
                sink(AgentEvent::Warning { message })?;
            }
        }
        // The persisted assistant response retains the provider's original calls. Resolve
        // only the execution projection, before fork selection and batch scheduling.
        let mut executable = std::borrow::Cow::Borrowed(&request_tool_names);
        let mut rejections = std::collections::HashMap::new();
        for (index, call) in tool_calls.iter_mut().enumerate() {
            if call.name != "tool_call" {
                // A valid wrapper in the same batch must not authorize a sibling
                // that tried to call its hidden target directly.
                if local_discovery.is_some() && !request_tool_names.contains(&call.name) {
                    call.arguments_error =
                        Some("Use tool_search and tool_call for deferred tools".into());
                } else if call.arguments_error.is_none()
                    && let Some(spec) = tool_specs.iter().find(|spec| spec.name == call.name)
                    && let Err(error) = tools::prepare_call_with_schema(call, &spec.input_schema)
                {
                    rejections.insert(index, tools::argument_validation_details(&spec.name));
                    call.arguments_error = Some(format!("{error}. Target not executed."));
                }
                continue;
            }
            let mut resolved = match &local_discovery {
                Some(discovery) => discovery.resolve(call, &catalog, mcp).map_err(|error| {
                    rejections.insert(index, error.details());
                    anyhow::Error::new(error)
                }),
                None => Err(anyhow::anyhow!("tool_call is unavailable")),
            };
            if resolved.is_ok()
                && stop_reason.as_deref() != Some("length")
                && !cancellation.is_cancelled()
            {
                // An explicit rule on the bridge can only narrow access. The
                // target still passes its own authorization in the scheduler.
                let mut wrapper = call.clone();
                wrapper.input = bridge_privacy::redact_arguments(&wrapper.input);
                if let Err(error) = Box::pin(tools::authorize(
                    &wrapper,
                    tool_dir,
                    permissions,
                    interaction,
                    session_allowed_tools,
                    cancellation,
                    reviewer,
                ))
                .await
                {
                    resolved = Err(error);
                }
            }
            match resolved {
                Ok(target) => {
                    executable.to_mut().insert(target.name.clone());
                    *call = target;
                }
                Err(error) => {
                    call.input = Value::Null;
                    call.arguments_error = Some(error.to_string());
                }
            }
        }
        // A detached child may read its snapshot after later batches have run.
        let fork_config = tool_calls
            .iter()
            .any(tool_call_requests_subagent_fork)
            .then(|| {
                let mut config = subagent_config.clone();
                config.fork_messages = Some(Arc::from(messages.as_slice()));
                config
            });
        let subagent_config = fork_config.as_ref().unwrap_or(subagent_config);
        let mut tool_result_values = Vec::new();
        let mut overflow_recovery_indices = if recoverable_length {
            vec![assistant_message_index]
        } else {
            Vec::new()
        };
        let has_sequential_tool = tool_calls.iter().any(|call| {
            tool_specs.iter().chain(&catalog.deferred).any(|tool| {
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
                        | "ps"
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
                    return Ok(RunPromptOutcome::Cancelled);
                }

                let (input, arguments_error) = crate::runtime::browser_use::recorded_call(call);
                sink(AgentEvent::ToolCallStart {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input,
                    arguments_error,
                })?;
                let content = format!(
                    "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Execution requires complete arguments.",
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
                    false,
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
            let input_specs = tool_specs
                .iter()
                .chain(&catalog.deferred)
                .collect::<Vec<_>>();
            let batch = execute_parallel_tool_batch_with_poll_guard(
                &tool_calls,
                &executable,
                &input_specs,
                rejections,
                tool_dir,
                tool_workspace,
                command_executor,
                mcp,
                permissions,
                reviewer,
                interaction,
                queue,
                &steering,
                session_allowed_tools,
                cancellation,
                image_resize_options(provider, auto_resize_images),
                plugins,
                session_id,
                plugin_actions,
                redactor,
                &mut poll_guard,
                messages,
                &mut tool_result_values,
                persist,
                &mut batch_emit,
            );
            let batch_outcome = crate::runtime::SessionGoalControl::while_running(
                live_goals,
                Box::pin(batch),
                |control| {
                    tool_clock.apply_commands(control, goal, todos, persist_goal, &mut { emit })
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
                return Ok(RunPromptOutcome::Cancelled);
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
                        false,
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
                    return Ok(RunPromptOutcome::Cancelled);
                }

                let (input, arguments_error) = crate::runtime::browser_use::recorded_call(call);
                sink(AgentEvent::ToolCallStart {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input,
                    arguments_error,
                })?;

                if call.name == "goal" && call.input["action"] != "get" && request_goal_changed() {
                    let content = "The user changed the goal during this request. The previous goal state is stale. The get action returns the current goal.".to_owned();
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
                if !executable.contains(&call.name) {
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
                    let details = rejections.remove(&index);
                    let content = if is_private_tool(&call.name) && details.is_none() {
                        format!("Invalid arguments for {}.", call.name)
                    } else {
                        content
                    };
                    sink(AgentEvent::ToolCallEnd {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        content: content.clone(),
                        is_error: true,
                        details: details.clone(),
                        duration_ms: None,
                    })?;
                    let message = match details {
                        Some(details) => {
                            tool_result_message_with_details(call, content, true, None, details)
                        }
                        None => tool_result_message(call, content, true, None),
                    };
                    let value = append_tool_result_message(messages, message, persist, sink)?;
                    tool_result_values.push(value);
                    continue;
                }

                if let Some(mut result) = poll_guard.check(
                    call,
                    workflows,
                    background_subagents,
                    command_executor.as_ref(),
                ) {
                    if let Some(redactor) = redactor {
                        redact_tool_result_secrets(&mut result, redactor);
                    }
                    sink(AgentEvent::ToolCallEnd {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        content: result.content.clone(),
                        is_error: result.is_error,
                        details: result.details.clone(),
                        duration_ms: Some(0),
                    })?;
                    let value = append_tool_result_message(
                        messages,
                        tool_result_message_with_blocks_and_details(
                            call,
                            result.content,
                            result.is_error,
                            Some(0),
                            result.content_blocks,
                            result.ordered_content,
                            result.details,
                            result.usage,
                        ),
                        persist,
                        sink,
                    )?;
                    tool_result_values.push(value);
                    continue;
                }

                if call.name == crate::protocol::browser_use::TOOL_NAME
                    && let (Some(browser), Some(lifetime)) = (browser, browser_lifetime.as_ref())
                {
                    use crate::protocol::browser_use::{ErrorCode, Failure, Request};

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
                                            let target =
                                                crate::runtime::browser_use::request_tab(&request);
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
                    let result = crate::runtime::SessionGoalControl::while_running(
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
                            let (details, observation) =
                                crate::runtime::browser_use::split_reply(reply);
                            if let Some(observation) = observation {
                                // Keep a bounded set of observations for this batch only.
                                if browser_observations.len() == 4 {
                                    browser_observations.remove(0);
                                }
                                browser_observations.push((call.id.clone(), observation, lifetime));
                            }
                            (details, false)
                        }
                        Err(error) => (crate::runtime::browser_use::failure_details(error), true),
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

                if call.name == crate::runtime::computer_use::TOOL_NAME
                    && let Some(desktop) = desktop.as_mut()
                {
                    use crate::protocol::computer_use::{ErrorCode, Failure, Reply};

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
                        let authorization = tools::authorize(
                            call,
                            tool_dir,
                            permissions,
                            interaction,
                            session_allowed_tools,
                            cancellation,
                            reviewer,
                        )
                        .await;
                        if let Ok(authorized) = &authorization {
                            authorized.observe_action(cancellation).await;
                        }
                        let output = match authorization {
                            Ok(authorized)
                                if desktop_export && call.input["action"] == "export" =>
                            {
                                match desktop
                                    .export_frame(
                                        &authorized.call().input,
                                        crate::runtime::computer_use::ExportContext {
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
                                    Err(error) => crate::runtime::computer_use::split_reply(
                                        Reply::Error { error },
                                        false,
                                    )?,
                                }
                            }
                            Ok(authorized) => {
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
                                crate::runtime::computer_use::split_reply(
                                    reply,
                                    input["action"] == "status",
                                )?
                            }
                            Err(error) => crate::runtime::computer_use::split_reply(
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
                        crate::runtime::SessionGoalControl::while_running(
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
                    let authorization = async {
                        let authorized = tools::authorize(
                            call,
                            tool_dir,
                            permissions,
                            interaction,
                            session_allowed_tools,
                            cancellation,
                            reviewer,
                        )
                        .await?;
                        if catalog_allowlist.is_none() && !mcp.pending_namespaces(None).is_empty() {
                            let names = deferred_tools::lookup_names(authorized.call());
                            tokio::select! {
                                biased;
                                _ = cancellation.cancelled() => anyhow::bail!("Search cancelled"),
                                _ = mcp.prepare_discovery(&names) => {}
                            }
                            catalog.to_mut().collect_search_tools(mcp);
                            if let Some(mask) = &turn_tool_mask {
                                mask.apply(&mut catalog.to_mut().deferred);
                            }
                        }
                        Ok::<_, anyhow::Error>(authorized)
                    };
                    let search = match crate::runtime::SessionGoalControl::while_running(
                        live_goals,
                        Box::pin(authorization),
                        |control| {
                            tool_clock.apply_commands(control, goal, todos, persist_goal, sink)
                        },
                    )
                    .await?
                    {
                        Ok(authorized) => match &local_discovery {
                            Some(discovery) => discovery.search(
                                &authorized.call().input,
                                deferred_tools::SearchScope {
                                    catalog: &catalog,
                                    direct: &tool_specs,
                                    mcp,
                                    base_prompt: base_system_prompt,
                                    inline_budget: subagent_config.codemode_inline_budget,
                                    budget: request_tokens
                                        .map_or(8192, |used| context_window.saturating_sub(used)),
                                },
                            ),
                            None => search_and_load_tools(
                                &authorized.call().input,
                                &mut tool_specs,
                                &request_tool_names,
                                &catalog.deferred,
                            )
                            .map(|(text, loaded)| (text, serde_json::json!({"loaded": loaded}))),
                        },
                        Err(error) => Err(error.context("tool permission error")),
                    };
                    let (content, details, is_error) = match search {
                        Ok((content, details)) => (content, details, false),
                        Err(error) => (
                            format!("tool error: {error:#}"),
                            serde_json::json!({"loaded": []}),
                            true,
                        ),
                    };
                    let duration_ms =
                        Some(started_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
                    tool_clock.account(goal, Instant::now(), 0);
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
                let planning = permissions.plan.is_active();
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
                        input_schema: tool_specs
                            .iter()
                            .chain(&catalog.deferred)
                            .find(|spec| spec.name == call.name)
                            .map(|spec| &spec.input_schema),
                        root: tool_dir,
                        workspace: tool_workspace,
                        command_executor,
                        desktop: desktop.as_ref(),
                        codex_clock,
                        permissions,
                        reviewer,
                        interaction,
                        queue,
                        steering: &steering,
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
                    crate::runtime::SessionGoalControl::while_running(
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
                if planning
                    && !permissions.plan.is_active()
                    && let Some(settings) = session_permissions.as_mut()
                {
                    settings.refresh(
                        permissions,
                        session_allowed_tools,
                        tool_dir,
                        tool_workspace,
                        command_executor,
                        true,
                    );
                } else if call.name == crate::runtime::sandbox::resources::REQUEST_PERMISSIONS
                    && let Some(settings) = session_permissions.as_ref()
                {
                    settings.publish(permissions);
                }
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
                    return Ok(RunPromptOutcome::Cancelled);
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
                        log::warn!("vanora: plugin tool_result failed: {error:#}");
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
                    result.content = "The user changed the goal during this request. The previous goal state is stale. The get action returns the current goal.".to_owned();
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

        if let Some(recorder) = recorder.as_deref_mut()
            && let Err(error) = recorder.finish().await
        {
            sink(AgentEvent::Warning {
                message: format!("Could not save workspace checkpoint: {error:#}"),
            })?;
        }
        if goal.current().is_some_and(|current| {
            Some(current.id) == limited_goal
                && current.status == crate::runtime::goal::GoalStatus::BudgetLimited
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
            return Ok(RunPromptOutcome::Cancelled);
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
            return Ok(RunPromptOutcome::NoResponse);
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
                    overflow_compacted = true;
                    turn = turn.saturating_add(1);
                    continue;
                }
                OverflowRecoveryOutcome::Cancelled => return Ok(RunPromptOutcome::Cancelled),
                OverflowRecoveryOutcome::NotCompacted => {
                    return Ok(RunPromptOutcome::Failed(
                        "response was truncated at the model's output limit".to_owned(),
                    ));
                }
            }
        }
        turn = turn.saturating_add(1);
    }
}

/// Whether a tool call must finish after cancellation instead of being
/// dropped. Bash returns the output it already collected, file mutations keep
/// their per-path lock until the write settles, foreground subagents settle
/// their checkpoints and worktrees while reporting their resumable task ID,
/// and process termination must not leave a process group running.
fn settles_before_cancel(call: &ToolCall) -> bool {
    match call.name.as_str() {
        "bash" | "write" | "edit" | "image_generate" | "agent" => true,
        // A patch holds every affected path's lock and may already have written
        // part of the patch; dropping it would leave the writes unaccounted for.
        name if name == crate::runtime::tools::APPLY_PATCH_TOOL_NAME => true,
        // Integrating writes several files too, and records what it wrote.
        "agent_workspaces" => true,
        "write_stdin" => call.input.get("terminate").and_then(Value::as_bool) == Some(true),
        _ => false,
    }
}

/// Model-specific resize limits, omitted when the session has disabled
/// automatic image resizing. `None` keeps the pre-existing subagent behavior.
fn image_resize_options<'a>(
    provider: &'a ProviderClient,
    auto_resize_images: Option<&AtomicBool>,
) -> Option<&'a crate::runtime::ModelImageResizeOptions> {
    match auto_resize_images {
        Some(enabled) if !enabled.load(Ordering::Relaxed) => None,
        _ => provider.model_image_resize(),
    }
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
            text: crate::runtime::goal::budget_wrap_up_prompt(current),
            timestamp: unix_timestamp_ms(),
        },
        persist,
    )
}
