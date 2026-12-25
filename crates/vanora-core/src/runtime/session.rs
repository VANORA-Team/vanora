//! The `AgentSession` runtime: construction, settings, context usage,
//! plan/goal state, and the system prompt and sandbox executor it runs with.

use super::*;
use crate::runtime::sandbox::resources::AccessReview;

mod live_goal;
pub use live_goal::{GoalActionResult, SessionGoalControl, goal_action_starts_run};

/// A headless conversation runtime. Frontends own presentation and send prompts
/// through this object; conversation state remains in the shared core.
pub struct AgentSession {
    pub(super) sandbox_capabilities: Arc<std::sync::RwLock<Option<serde_json::Value>>>,
    pub(crate) provider: provider::ProviderClient,
    /// Credential kind resolved for the session's provider, such as `oauth` or
    /// `api_key`. `None` when nothing records it, such as an explicit API key.
    pub(crate) credential_type: Option<String>,
    pub(crate) tool_dir: PathBuf,
    /// The Project this session belongs to, when its opener named one. The
    /// session's file tools and shell reach every Project directory, and its
    /// shell commands start with the Project's environment variables.
    pub(crate) project: Option<crate::runtime::projects::Project>,
    pub(crate) system_prompt: String,
    /// Compact list of configured agents appended to the parent prompt.
    pub(crate) subagent_catalog: String,
    /// Whether construction was allowed to discover AGENTS.md/CLAUDE.md.
    pub(crate) context_files_enabled: bool,
    pub(crate) workspace_trusted: bool,
    pub(crate) host_task_checkout: Option<PathBuf>,
    pub(crate) host_task_desktop_workspace: Option<PathBuf>,
    /// Directory whose parent supplies the global user instruction file.
    pub(crate) context_agent_dir: PathBuf,
    /// Explicit system prompt supplied at construction, before context files.
    pub(crate) custom_system_prompt: Option<String>,
    /// Extra system instructions supplied at construction, in order.
    pub(crate) append_system_prompt: Vec<String>,
    pub(crate) tool_workspace: ToolWorkspace,
    pub(crate) command_executor: Arc<dyn ToolCommandExecutor>,
    pub(crate) command_executor_handle: Arc<Mutex<Arc<dyn ToolCommandExecutor>>>,
    /// Settings the current command executor was built for.
    pub(crate) command_executor_settings: CommandSandboxSettings,
    pub(crate) messages: Vec<model::Message>,
    /// The last context estimate, kept so repeated stat reads during a turn do
    /// not rebuild the tool loadout and system prompt.
    pub(crate) context_usage_cache: Mutex<Option<ContextUsageCache>>,
    #[cfg(test)]
    pub(crate) context_usage_computations: AtomicUsize,
    pub(crate) read_snapshot: Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    pub(crate) compaction_active: Arc<AtomicBool>,
    pub(crate) retry_excluded_messages: std::collections::HashSet<usize>,
    pub(crate) persistence: Option<Persistence>,
    pub(crate) exclusive_writer: Option<Arc<crate::runtime::storage::transcript::SessionWriter>>,
    pub(crate) session_search_enabled: bool,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) pending_permission_review: bool,
    /// Warnings from opening the session, shown with the next prompt.
    pub(crate) pending_notices: Vec<String>,
    pub(crate) initial_permission_axes: crate::runtime::permissions::PermissionAxes,
    pub(crate) permission: SessionPermissions,
    pub(crate) live_permissions: Option<SessionPermissionControl>,
    pub(crate) tool_execution_mode: ToolExecutionMode,
    pub(crate) interaction: Option<InteractionClient>,
    pub(crate) goal: GoalState,
    pub(crate) interrupted_goal_entry: Arc<Mutex<Option<EntryId>>>,
    pub(crate) live_goals: std::sync::Weak<SessionGoalControl>,
    pub(crate) todos: TodoState,
    pub(crate) codemode_store: codemode::CodeModeStore,
    pub(crate) workflows: workflow::WorkflowRegistry,
    pub(crate) session_name: Arc<Mutex<SessionNameState>>,
    pub(crate) session_allowed_tools: std::collections::HashSet<String>,
    pub(crate) tool_allowlist: Option<std::collections::HashSet<String>>,
    pub(crate) subagent_config: SubagentConfig,
    /// Runtime overrides are scoped by provider and never persisted to sessions.
    pub(crate) runtime_provider_overrides: HashMap<String, RuntimeProviderOverrides>,
    pub(crate) background_subagents: BackgroundSubagentManager,
    /// The previous model and tool loadout, used to detect tool changes.
    pub(crate) mid_convo_state: agent::MidConvoState,
    configured_prompt_cache_key: Option<String>,
    pub(crate) request_options: ProviderRequestOptions,
    pub(crate) configured_reasoning: Option<ThinkingLevel>,
    pub(crate) thinking_selection: session_model::LiveSelection,
    pub(crate) scoped_models: Vec<ScopedModel>,
    pub(crate) auto_compaction_enabled: bool,
    pub(crate) auto_retry_enabled: bool,
    pub(crate) ultracode_enabled: bool,
    /// Runtime-toggleable model image resizing; shared so a setting update can
    /// take effect without rebuilding the session.
    pub(crate) auto_resize_images: ImageAutoResizeHandle,
    pub(crate) retry_policy: agent::RetryPolicy,
    pub(crate) compaction_settings: agent::CompactionSettings,
    pub(crate) retry_control: RetryControlHandle,
    pub(crate) bash_control: BashControlHandle,
    pub(crate) computer_use: crate::runtime::ComputerUseControl,
    pub(crate) browser: Option<crate::runtime::browser_use::BrowserOwner>,
    pub(crate) queue: AgentQueueHandle,
    pub(crate) pending_switch: PendingSwitchHandle,
    pub(crate) mcp: mcp::McpClientManager,
    pub(crate) plugins: Arc<plugins::PluginManager>,
    pub(crate) plugins_started: bool,
    pub(crate) plugin_auto_turns: Arc<std::sync::atomic::AtomicU32>,
    pub(crate) settings: Option<Arc<VanoraSettings>>,
    pub(crate) workspace_resource_options:
        Option<crate::runtime::workspace_resources::WorkspaceResourceOptions>,
    /// Multi-user room coordination state shared with the interaction channel
    /// and server worker.
    pub(crate) multi_user: Arc<crate::runtime::multi_user::MultiUserContext>,
    /// Whether background work of a collaborator's run can still report back.
    pub(crate) collaborator_work: bool,
    /// Output and payload redactor seeded with host environment secrets and
    /// active credentials.
    pub(crate) redactor: Arc<crate::runtime::privacy::SecretRedactor>,
}

/// Inputs that can change the estimated tool loadout without adding a message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ToolsRevision {
    pub(crate) mcp_definitions: usize,
    pub(crate) mcp_deferred: bool,
    pub(crate) plugin_tools: usize,
    pub(crate) allowed_tools: u64,
    pub(crate) codemode_mode: CodeModeMode,
    pub(crate) web_search_enabled: bool,
    pub(crate) codemode_inline_budget: Option<usize>,
    pub(crate) plan_active: bool,
    pub(crate) goal_active: bool,
}

pub(crate) struct ContextUsageCache {
    pub(crate) identity: (String, String, String),
    pub(crate) context_window: u64,
    pub(crate) tools_revision: ToolsRevision,
    pub(crate) messages_len: usize,
    pub(crate) excluded: Vec<usize>,
    pub(crate) value: Value,
}

pub(crate) fn excluded_matches(
    cached: &[usize],
    current: &std::collections::HashSet<usize>,
) -> bool {
    cached.len() == current.len() && cached.iter().all(|index| current.contains(index))
}

/// Apply permission settings while an operation owns the session.
#[derive(Clone)]
pub struct SessionPermissionControl {
    pub(crate) command_executor_handle: Arc<Mutex<Arc<dyn ToolCommandExecutor>>>,
    sandbox_capabilities: Arc<std::sync::RwLock<Option<serde_json::Value>>>,
    sandbox_review: bool,
    state: Arc<Mutex<ActivePermissionState>>,
    persistence: Option<Persistence>,
    read_snapshot: Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    computer_use: crate::runtime::ComputerUseControl,
}

struct ActivePermissionState {
    permission: SessionPermissions,
    changed: bool,
    closed: bool,
}

impl SessionPermissionControl {
    /// Persist the latest settings and retire old approval snapshots immediately.
    pub fn update(
        &self,
        update: impl FnOnce(
            crate::runtime::permissions::PermissionAxes,
        ) -> crate::runtime::permissions::PermissionAxes,
    ) -> Result<(
        PermissionPreset,
        crate::runtime::permissions::PermissionAxes,
    )> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            bail!("the session operation has already finished");
        }
        let mut permission = state.permission.clone();
        // A partial edit must inherit the configured mode through a plan overlay.
        let axes = update(permission.axes);
        let effective = axes.for_host();
        if permission.axes != effective {
            append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "permission_state",
                serde_json::to_value(axes)?,
            )
            .context("could not persist permission axes")?;
            let previous = permission.effective_axes();
            permission.set_axes(effective);
            if permission.effective_axes() != previous {
                self.computer_use.stop();
                permission.approval_lifetime.cancel();
                // A downgrade and a restore can both arrive before the next
                // tool call. Revoke broader processes as soon as it persists.
                let current = permission.effective_axes();
                let mode = current.sandbox_mode;
                let network_downgrade = previous.network_access && !current.network_access;
                if network_downgrade || previous.sandbox_mode.is_more_permissive_than(mode) {
                    let executor = self
                        .command_executor_handle
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if network_downgrade
                        && executor
                            .sandbox_authority()
                            .is_some_and(|authority| authority.revoke_session_network())
                    {
                        executor.reset_sessions();
                    } else {
                        let running = executor
                            .confinement()
                            .sandbox_mode()
                            .unwrap_or(SandboxMode::DangerFullAccess);
                        if running.is_more_permissive_than(mode) && !executor.set_sandbox_mode(mode)
                        {
                            executor.reset_sessions();
                        }
                    }
                }
            }
            self.publish_permissions(&mut state, &permission);
            state.changed = true;
        }
        Ok((permission.preset, permission.effective_axes()))
    }

    pub(crate) fn refresh(
        &self,
        permission: &mut SessionPermissions,
        grants: &mut std::collections::HashSet<String>,
    ) -> bool {
        self.refresh_inner(permission, grants, false)
    }

    fn refresh_inner(
        &self,
        permission: &mut SessionPermissions,
        grants: &mut std::collections::HashSet<String>,
        close: bool,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = std::mem::take(&mut state.changed);
        state.closed |= close;
        if changed {
            let previous = permission.effective_axes();
            permission.set_axes(state.permission.axes);
            if permission.approval_lifetime.is_cancelled()
                || permission.effective_axes() != previous
            {
                permission.revoke_session_grants(grants);
            }
        }
        self.publish_permissions(&mut state, permission);
        changed
    }

    pub(crate) fn publish_if_current(&self, permission: &SessionPermissions) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Executor startup and resource reviews run outside the lock. A newer
        // permission update must keep its snapshot until the next refresh.
        if !state.changed && !state.closed {
            self.publish_permissions(&mut state, permission);
        }
    }

    fn publish_permissions(
        &self,
        state: &mut ActivePermissionState,
        permission: &SessionPermissions,
    ) {
        // Clients see, and the owner changes, what the session is set to. The
        // limits of a collaborator's run are not part of that.
        let mut permission = permission.clone();
        permission.collaborator_run = false;
        *self
            .sandbox_capabilities
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            permission.sandbox_capabilities(self.sandbox_review);
        state.permission = permission;
    }
}

pub(crate) fn plan_system_prompt(base: &str, active: bool) -> String {
    if !active {
        return base.to_owned();
    }
    format!(
        "{base}\n\n<plan_mode>\nPlan mode is active. Investigate and produce a complete implementation plan without editing files, running side-effecting commands, or changing external state. For normal questions or discussion, reply in plain text. When your plan is ready for user approval, wrap the final plan in `<proposed_plan>...</proposed_plan>` tags.\n</plan_mode>"
    )
}

pub(crate) fn ultracode_system_prompt(base: &str, active: bool, plan_active: bool) -> String {
    if !active {
        return base.to_owned();
    }
    if plan_active {
        return format!(
            "{base}\n\n<ultracode_mode>\nUltracode mode is active alongside Plan mode. Act as a high-fan-out research orchestrator while remaining strictly read-only:\n\
             - Aggressively fan out parallel read-only subagents (`agent` with `tasks` batches and required `isolation: \"direct\"`, or `workflow` pipelines for multi-stage discovery) across subsystems, call paths, tests, and constraints instead of reading many files sequentially in this main context.\n\
             - Every subagent task requires `agent` (a peer read-only role such as `explorer`, `planner`, or a matching read-only custom role), `task`, and `isolation` (`\"direct\"` under Plan mode); `model` is optional. Write self-contained briefs naming exact paths, symbols, and questions to answer.\n\
             - Synthesize the subagents' findings yourself into a concrete, evidence-grounded `<proposed_plan>` without editing files or running side-effecting commands.\n\
             </ultracode_mode>"
        );
    }
    format!(
        "{base}\n\n<ultracode_mode>\nUltracode mode is active. Operate primarily as an aggressive, high-fan-out multi-agent orchestrator:\n\
         - Protect this main context window for decomposition, synthesis, coordination, and final judgment. Choose the right orchestration mechanism:\n\
           * Direct dispatch (`agent` single / `tasks` / `chain`): for immediate background tasks, flat parallel fan-out, or fixed sequential chains owned by this session.\n\
           * Procedural pipelines (`workflow`): when dependent stages need JS control flow (`parallel`, `pipeline`, conditionals, retry/review loops, structured `schema` handoffs) without round-tripping through this context between stages.\n\
           * Peer sessions (`team_session_create`, `team_task_*`): when large, long-running, or cross-repository streams benefit from independent top-level teammate sessions with their own contexts, tools, and subagents coordinated via the shared Team board.\n\
         - All configured subagent roles are same-level peers; every task requires both `agent` and `isolation` (`\"direct\"` or `\"worktree\"`), with optional `model`. Match `agent` to delegation intent without skewing toward one side: pick `general` (the all-capable superset inheriting full parent tools) for autonomous end-to-end objectives, builds/packaging, runtime or external-tool operations, or multi-stage closures; pick a built-in specialist (`explorer`, `planner`, `reviewer`, `worker`) for a single focused stage benefiting from tool/read-only guardrails, domain SOP, or a role-configured model; pick a user/project custom role when the assignment specifically matches its preset workflow or capabilities. Explicitly choose `isolation: \"direct\"` for in-place reads, builds, packaging, non-Git workspaces, or disjoint `owns` edits, and `isolation: \"worktree\"` (integrating afterward via `agent_workspaces`) when concurrent tasks might make conflicting edits in the same Git repository.\n\
         - Synthesize findings directly—fresh subagents do not see this parent conversation, so never delegate lazily (e.g. \"based on earlier findings...\"). Give every subagent a self-contained brief with exact file paths, symbols, interface contracts, non-overlapping `owns` paths, and concrete verification criteria.\n\
         - Steer running subagents with `send_message`, integrate worktree branches with `agent_workspaces`, and dispatch independent verification subagent(s) to run regression tests, builds, or checks before finishing.\n\
         - Use direct tools mainly for quick anchors, resolving integration conflicts, tiny one-spot glue edits, or answering trivial questions where spawning a subagent adds no value.\n\
         </ultracode_mode>"
    )
}

/// Composes the prompt a turn actually sends: the session prompt, plan mode,
/// ultracode mode, and the permissions in force right now.
///
/// The permissions block is rebuilt every turn so it can distinguish sandboxed,
/// unconfined, and refused shell commands as the executor changes.
pub(crate) fn active_system_prompt(
    base: &str,
    permissions: &crate::runtime::permissions::SessionPermissions,
    review: AccessReview,
) -> String {
    active_system_prompt_with_ultracode(base, permissions, review, false)
}

pub(crate) fn active_system_prompt_with_ultracode(
    base: &str,
    permissions: &crate::runtime::permissions::SessionPermissions,
    review: AccessReview,
    ultracode: bool,
) -> String {
    let plan_active = permissions.plan.is_active();
    let with_plan = plan_system_prompt(base, plan_active);
    let with_ultracode = ultracode_system_prompt(&with_plan, ultracode, plan_active);
    let boundary = session_boundary(permissions);
    // The renderer keys confinement off `sandbox_active`, so a session whose
    // sandbox exists but is bypassed must report it as inactive here rather
    // than leaving two sources of truth to disagree.
    let sandbox_active = boundary == crate::runtime::permissions::Boundary::InsideSandbox;
    let context = permissions
        .context(boundary)
        .with_sandbox_active(sandbox_active)
        .with_reviewer(review.escalation);
    format!(
        "{with_ultracode}\n\n<permissions instructions>\n{}\n</permissions instructions>",
        crate::runtime::permissions::render_permissions_instructions(&context).trim_end()
    )
}

/// The boundary a foreground turn's shell commands will actually run under.
///
/// A session's reported boundary records whether an OS sandbox is running.
/// A failed restricted configuration may refuse shell execution entirely;
/// absence of a sandbox need not mean commands can run locally.
pub(crate) fn session_boundary(
    permissions: &crate::runtime::permissions::SessionPermissions,
) -> crate::runtime::permissions::Boundary {
    use crate::runtime::permissions::{Boundary, SandboxMode};
    let sandboxed = permissions.effective_sandbox_mode() != SandboxMode::DangerFullAccess;
    if sandboxed && permissions.sandbox_active {
        Boundary::InsideSandbox
    } else {
        Boundary::SandboxUnavailable
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CommandSandboxSettings {
    pub(crate) mode: SandboxMode,
    network_access: bool,
}

impl From<crate::runtime::permissions::PermissionAxes> for CommandSandboxSettings {
    fn from(axes: crate::runtime::permissions::PermissionAxes) -> Self {
        Self {
            mode: axes.sandbox_mode,
            network_access: axes.network_access,
        }
    }
}

fn build_command_executor(
    tool_dir: &Path,
    settings: CommandSandboxSettings,
    workspace_trusted: bool,
    managed_host_checkout: bool,
    project_environment: Vec<(String, String)>,
) -> Arc<dyn ToolCommandExecutor> {
    match settings.mode {
        SandboxMode::DangerFullAccess => {
            let executor = local_command_executor(tool_dir, None);
            executor.set_project_environment(project_environment);
            executor
        }
        SandboxMode::ReadOnly | SandboxMode::WorkspaceWrite
            if crate::runtime::sandbox::OS_SANDBOX_DISABLED =>
        {
            crate::runtime::sandbox::refuse_restricted_shell_without_sandbox()
        }
        _ => command_executor_from_config(
            SandboxExecutorConfig::from_environment(tool_dir, workspace_trusted).map(
                |mut config| {
                    if managed_host_checkout {
                        config.managed_checkout = Some(tool_dir.to_owned());
                    }
                    config.project_environment = project_environment;
                    config
                },
            ),
            settings,
        ),
    }
}

fn local_command_executor(
    workspace: &Path,
    settings: Option<&Path>,
) -> Arc<dyn ToolCommandExecutor> {
    match crate::runtime::sandbox::resources::check_local_policy(workspace, settings) {
        Ok(()) => Arc::new(LocalToolCommandExecutor::default()),
        Err(error) => crate::runtime::sandbox::refuse_unconfined_commands(error),
    }
}

fn command_executor_from_config(
    config: anyhow::Result<SandboxExecutorConfig>,
    settings: CommandSandboxSettings,
) -> Arc<dyn ToolCommandExecutor> {
    let mut config = match config {
        Ok(config) => config,
        // Only valid settings can explicitly opt out of confinement.
        Err(error) => return crate::runtime::sandbox::refuse_unconfined_commands(error),
    };
    if let Err(error) = config.settings.validate_network_configuration() {
        return crate::runtime::sandbox::refuse_unconfined_commands(error);
    }
    if !config.settings.enabled {
        if let Err(error) = config
            .settings
            .validate_settings_location(&config.settings_file, &config.workspace_root)
        {
            return crate::runtime::sandbox::refuse_unconfined_commands(error);
        }
        return local_command_executor(&config.workspace_root, Some(&config.settings_file));
    }
    config.settings.mode = settings.mode;
    if settings.network_access {
        config.request_session_network();
    }
    match SandboxCommandExecutor::with_config(config) {
        Ok(executor) => Arc::new(executor),
        Err(error) => crate::runtime::sandbox::refuse_unconfined_commands(error),
    }
}

fn update_command_confinement(
    permission: &mut SessionPermissions,
    executor: &dyn ToolCommandExecutor,
) {
    permission.sandbox_active = executor.confinement().is_sandboxed();
    permission.sandbox_authority = executor.sandbox_authority();
    permission.sandbox_refusal = executor.sandbox_refusal().map(str::to_owned);
}

fn should_adopt_sandbox_retry(
    current: &dyn ToolCommandExecutor,
    candidate: &dyn ToolCommandExecutor,
) -> bool {
    candidate.confinement().is_sandboxed()
        || candidate
            .sandbox_refusal()
            .is_some_and(|reason| current.sandbox_refusal() != Some(reason))
}

fn would_drop_sandbox_refusal(
    current: &dyn ToolCommandExecutor,
    candidate: &dyn ToolCommandExecutor,
    mode: SandboxMode,
) -> bool {
    mode != SandboxMode::DangerFullAccess
        && current.sandbox_refusal().is_some()
        && candidate.sandbox_refusal().is_none()
        && !candidate.confinement().is_sandboxed()
}

/// A live downgrade can narrow the executor before the session refreshes its
/// cached settings. Compare both so a subsequent restore takes effect.
pub(crate) fn executor_needs_update(
    executor: &dyn ToolCommandExecutor,
    cached: CommandSandboxSettings,
    desired: CommandSandboxSettings,
) -> bool {
    cached.mode != desired.mode
        || executor_needs_network_update(executor, cached, desired)
        || executor
            .confinement()
            .sandbox_mode()
            .is_some_and(|actual| actual != desired.mode)
}

/// [`executor_needs_update`] for a run, which a collaborator can take part in.
pub(crate) fn run_executor_needs_update(
    executor: &dyn ToolCommandExecutor,
    cached: CommandSandboxSettings,
    permission: &SessionPermissions,
) -> bool {
    // Without a sandbox, the owner approves each command of a collaborator's
    // run. Moving the run into a sandbox instead would end the processes that
    // the owner left running.
    if permission.withholds_full_access() && !executor.confinement().is_sandboxed() {
        return false;
    }
    executor_needs_update(executor, cached, permission.effective_axes().into())
}

fn executor_needs_network_update(
    executor: &dyn ToolCommandExecutor,
    cached: CommandSandboxSettings,
    desired: CommandSandboxSettings,
) -> bool {
    cached.network_access != desired.network_access
        || executor
            .sandbox_authority()
            .is_some_and(|authority| authority.session_network_revoked())
}

/// Update the executor and publish any replacement to live session handles.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rebuild_command_executor_for_session(
    tool_dir: &Path,
    host_task_checkout: Option<&Path>,
    workspace_trusted: bool,
    project_environment: Vec<(String, String)>,
    command_executor: &mut Arc<dyn ToolCommandExecutor>,
    command_executor_handle: &Mutex<Arc<dyn ToolCommandExecutor>>,
    permission: &mut SessionPermissions,
    cached: CommandSandboxSettings,
) -> CommandSandboxSettings {
    let settings = permission.effective_axes().into();
    if executor_needs_network_update(command_executor.as_ref(), cached, settings)
        || !command_executor.set_sandbox_mode(settings.mode)
    {
        if let Some(authority) = command_executor.sandbox_authority() {
            authority.revoke_session_network();
        }
        let executor = build_command_executor(
            host_task_checkout.unwrap_or(tool_dir),
            settings,
            workspace_trusted,
            permission.managed_host_checkout,
            project_environment,
        );
        // A plan-mode transition or a change between restricted modes must not
        // silently turn a refusal into unconfined execution.
        if !would_drop_sandbox_refusal(command_executor.as_ref(), executor.as_ref(), settings.mode)
        {
            command_executor.reset_sessions();
            let mut handle = command_executor_handle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A live update can retire this snapshot while the backend is opening.
            if permission.approval_lifetime.is_cancelled()
                && let Some(authority) = executor.sandbox_authority()
            {
                authority.revoke_session_network();
            }
            *handle = Arc::clone(&executor);
            *command_executor = executor;
        }
    }
    update_command_confinement(permission, command_executor.as_ref());
    settings
}

/// Keep foreground execution as the default for existing plugins. Lifecycle
/// operations share the native validator and ownership checks.
fn plugin_subagent_input(mut request: Value) -> plugins::PluginResult<(Value, Option<String>)> {
    let invalid =
        |message: &str| plugins::PluginError::new(plugins::PluginErrorCode::InvalidParams, message);
    let object = request
        .as_object_mut()
        .ok_or_else(|| invalid("expected a subagent request"))?;
    let model = match object.remove("model") {
        None | Some(Value::Null) => None,
        Some(Value::String(model)) if !model.trim().is_empty() => Some(model.trim().to_owned()),
        Some(Value::String(_)) => return Err(invalid("model must not be empty")),
        Some(_) => return Err(invalid("model must be a string")),
    };
    if let Some(action) = object.get("action") {
        if !matches!(
            action.as_str(),
            Some("result" | "message" | "cancel" | "workspaces")
        ) {
            return Err(invalid("unsupported subagent action"));
        }
        if model.is_some() {
            return Err(invalid("model is only valid when starting a subagent"));
        }
    } else {
        if object.contains_key("resume") && model.is_some() {
            return Err(invalid("a resumed subagent keeps its saved model"));
        }
        if !["task", "tasks", "resume"]
            .iter()
            .any(|field| object.contains_key(*field))
        {
            let prompt = object
                .remove("prompt")
                .ok_or_else(|| invalid("missing task or prompt"))?;
            let role = object
                .remove("role")
                .unwrap_or_else(|| Value::from("explorer"));
            object.entry("agent").or_insert(role);
            object.entry("agentScope").or_insert(Value::from("both"));
            object
                .entry("isolation")
                .or_insert_with(|| Value::from("direct"));
            object.insert("task".into(), prompt);
        }
        object.entry("background").or_insert(Value::Bool(false));
    }
    Ok((request, model))
}

pub(crate) struct SessionToolRuntime {
    pub(crate) workspace: ToolWorkspace,
    pub(crate) command_executor: Arc<dyn ToolCommandExecutor>,
    pub(crate) permissions: SessionPermissions,
}

impl SessionToolRuntime {
    pub(crate) fn new(
        tool_dir: &Path,
        checkout: Option<&super::session_config::HostTaskCheckout>,
        axes: crate::runtime::permissions::PermissionAxes,
        workspace_trusted: bool,
        project: Option<&crate::runtime::projects::Project>,
    ) -> Result<Self> {
        let host_task_checkout = checkout.map(|checkout| checkout.path.as_path());
        let managed_host_checkout = checkout.is_some_and(|checkout| checkout.managed);
        let mut workspace =
            ToolWorkspace::local_for_session(tool_dir, workspace_trusted, host_task_checkout)?;
        // A Project's directories are working directories of the session, not
        // per-call approvals, so they join the workspace's additional roots.
        // A delegated task keeps its own checkout boundary: it takes no
        // Project roots.
        if let Some(project) = project.filter(|_| host_task_checkout.is_none()) {
            workspace.set_additional_roots(project.directories.clone().into())?;
        }
        let rules = if workspace_trusted {
            PermissionRules::load_project(tool_dir)?
        } else {
            PermissionRules::load_user()?
        };
        let command_executor = build_command_executor(
            host_task_checkout.unwrap_or(tool_dir),
            axes.into(),
            workspace_trusted,
            managed_host_checkout,
            project_environment_variables(project),
        );
        let mut permissions = SessionPermissions::from_axes(axes, rules, false);
        update_command_confinement(&mut permissions, command_executor.as_ref());
        permissions.host_task_checkout = host_task_checkout.map(Path::to_path_buf);
        permissions.managed_host_checkout = managed_host_checkout;
        if let Some(project) = project.filter(|_| host_task_checkout.is_none()) {
            let directories = project
                .directories
                .iter()
                .filter(|directory| **directory != tool_dir)
                .cloned()
                .collect::<Vec<PathBuf>>();
            permissions.additional_workspace_roots = directories.into();
        }
        let access = permissions.tool_file_access();
        workspace.set_file_access(access.read_outside, access.write_outside);
        Ok(Self {
            workspace,
            command_executor,
            permissions,
        })
    }
}

/// A Project's environment as `(name, value)` pairs for the command
/// executors. Names are uppercased, as the sandbox backends compare them.
pub(crate) fn project_environment_variables(
    project: Option<&crate::runtime::projects::Project>,
) -> Vec<(String, String)> {
    project
        .map(|project| {
            project
                .variables
                .iter()
                .map(|variable| (variable.name.to_ascii_uppercase(), variable.value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

impl AgentSession {
    /// Construct a new in-memory conversation using explicit credentials and settings.
    pub fn new(config: impl Into<SessionStartConfig>) -> Result<Self> {
        let SessionStartConfig {
            runtime: mut config,
            defaults,
            host_task_checkout,
        } = config.into();
        let tool_dir = config.tool_dir.canonicalize().with_context(|| {
            format!(
                "tool directory does not exist: {}",
                config.tool_dir.display()
            )
        })?;
        let mut host_task_checkout = host_task_checkout;
        if let Some(checkout) = &mut host_task_checkout {
            checkout.path = checkout
                .path
                .canonicalize()
                .context("resolve Host task checkout")?;
            anyhow::ensure!(
                tool_dir.starts_with(&checkout.path),
                "working directory must be within the Host task checkout"
            );
        }
        let SessionToolRuntime {
            workspace: tool_workspace,
            command_executor,
            permissions: mut permission,
        } = SessionToolRuntime::new(
            &tool_dir,
            host_task_checkout.as_ref(),
            permission_axes_for_config(&config),
            config.workspace_trusted,
            config.project.as_ref(),
        )?;
        // Reusable approvals belong only to this interactive root session.
        permission.resources.enabled = host_task_checkout.is_none();
        let host_task_checkout = host_task_checkout.map(|checkout| checkout.path);
        let legacy_permission_mode = crate::runtime::tools::permission_mode_for(&permission);
        config.permission_mode = legacy_permission_mode;
        let context_files_enabled = !config.no_context_files;
        let context_agent_dir = config
            .agent_user_dir
            .parent()
            .unwrap_or(&config.agent_user_dir)
            .to_path_buf();
        let custom_system_prompt = config.system_prompt.clone();
        let append_system_prompt = config.append_system_prompt.clone();
        let context_files = if context_files_enabled {
            context_files::load_context_files(
                config.workspace_trusted.then_some(tool_dir.as_path()),
                &context_agent_dir,
                host_task_checkout.as_deref(),
            )
        } else {
            Vec::new()
        };
        let system_prompt = agent::build_system_prompt(
            custom_system_prompt.as_deref(),
            &append_system_prompt,
            &context_files,
        );
        let plugins = config
            .workspace_trusted
            .then(plugins::global_plugins)
            .flatten()
            .unwrap_or_else(|| Arc::new(plugins::PluginManager::empty()));
        let mut subagent_config = SubagentConfig::from_run_config(&config);
        subagent_config.plugin_subagent_paths = plugins
            .subagent_paths()
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        let subagent_catalog = match crate::runtime::subagents::discover_agent_catalog_with_origins(
            &subagent_config.agent_user_dir,
            &subagent_config.agent_project_dir,
            AgentScope::Both,
            &subagent_config.plugin_subagent_paths,
        ) {
            Ok((definitions, origins, _)) => {
                let definitions = definitions.into_values().collect::<Vec<_>>();
                available_subagents_prompt_with_origins(&definitions, &origins)
            }
            Err(error) => {
                log::warn!("vanora: could not list subagents for the system prompt: {error:#}");
                String::new()
            }
        };
        subagent_config.system_prompt = system_prompt.clone();
        subagent_config.codemode_mode = defaults.codemode_mode;
        subagent_config.codemode_inline_budget = defaults.codemode_inline_budget;
        let provider = subagent_config.provider_client(None)?;
        if config.thinking_selection == ThinkingSelection::Level(ThinkingLevel::Persistent)
            && let Some(record) = provider.model_record()
        {
            config.thinking_selection = model_selection::resolve_inherited_thinking_for_model(
                config.thinking_selection,
                record,
                &subagent_config,
            );
        }
        let configured_reasoning = config.request_options.reasoning;
        let thinking_selection =
            normalized_thinking_selection(config.thinking_selection, provider.model_record());
        apply_thinking_selection(
            &mut config.request_options,
            thinking_selection,
            configured_reasoning,
        );
        subagent_config.request_options.reasoning = config.request_options.reasoning;
        let credential_type = session_credential_type(
            config.provider.id(),
            config.api_key_override.is_some(),
            None,
        )?;
        let read_snapshot = Arc::new(Mutex::new(empty_session_snapshot(
            session_metadata_with_project(
                &provider,
                defaults,
                None,
                &tool_dir,
                config.project.as_ref().map(|project| project.id.as_str()),
            ),
        )));
        let runtime_provider_overrides = HashMap::from([(
            config.provider.id().to_owned(),
            RuntimeProviderOverrides::from(&config),
        )]);
        subagent_config.provider_overrides = runtime_provider_overrides.clone();
        if !config.workspace_trusted {
            config.mcp.clear_project_overlay();
        }
        let mcp = mcp::McpClientManager::new(config.mcp, tool_dir.clone());
        let background_task_store = tool_dir
            .join(".vanora")
            .join("subagents")
            .join("tasks.json");
        let session_name = Arc::new(Mutex::new(SessionNameState::default()));
        let queue = AgentQueueHandle::new(defaults);
        let computer_use = crate::runtime::ComputerUseControl::default();
        // The session joins no team until it is asked to; its registration carries its workspace
        // and its name.
        subagent_config.team = crate::runtime::team::TeamMembership::new(
            crate::runtime::team::base_dir(&config.agent_user_dir),
            tool_dir.clone(),
            SessionNameHandle {
                state: Arc::clone(&session_name),
                read_snapshot: Arc::clone(&read_snapshot),
            },
            queue.clone(),
            Some(computer_use.clone()),
        );
        subagent_config.computer_use = Some(computer_use.clone());
        let multi_user = Arc::new(crate::runtime::multi_user::MultiUserContext::new());
        let redactor = Arc::new(crate::runtime::privacy::SecretRedactor::with_host_env_secrets());
        if let Some(api_key) = config.api_key_override.as_ref() {
            redactor.register_secret(api_key.as_str());
        }
        let thinking_selection = session_model::LiveSelection::new(
            &provider,
            credential_type.as_deref(),
            config.request_options.model_speed,
            session_model::selection_to_store(&provider, config.thinking_selection),
        );
        let pending_switch =
            PendingSwitchHandle::new(&runtime_provider_overrides, thinking_selection.clone());
        let session = Self {
            provider,
            credential_type,
            tool_dir: tool_dir.clone(),
            project: config.project.clone(),
            system_prompt,
            subagent_catalog,
            context_files_enabled,
            workspace_trusted: config.workspace_trusted,
            host_task_checkout,
            host_task_desktop_workspace: None,
            context_agent_dir,
            custom_system_prompt,
            append_system_prompt,
            tool_workspace,
            command_executor_handle: Arc::new(Mutex::new(Arc::clone(&command_executor))),
            command_executor,
            command_executor_settings: permission.effective_axes().into(),
            messages: Vec::new(),
            context_usage_cache: Mutex::new(None),
            #[cfg(test)]
            context_usage_computations: AtomicUsize::new(0),
            read_snapshot,
            compaction_active: Arc::new(AtomicBool::new(false)),
            retry_excluded_messages: std::collections::HashSet::new(),
            persistence: None,
            exclusive_writer: None,
            session_search_enabled: false,
            permission_mode: legacy_permission_mode,
            pending_permission_review: false,
            pending_notices: Vec::new(),
            initial_permission_axes: permission.axes,
            sandbox_capabilities: Arc::new(std::sync::RwLock::new(
                permission.sandbox_capabilities(false),
            )),
            live_permissions: None,
            permission,
            tool_execution_mode: config.tool_execution_mode,
            interaction: None,
            goal: GoalState::default(),
            interrupted_goal_entry: Default::default(),
            live_goals: std::sync::Weak::new(),
            todos: TodoState::default(),
            codemode_store: codemode::CodeModeStore::default(),
            workflows: workflow::WorkflowRegistry::default(),
            session_name,
            session_allowed_tools: std::collections::HashSet::new(),
            tool_allowlist: None,
            subagent_config,
            runtime_provider_overrides,
            background_subagents: BackgroundSubagentManager::with_persistence(
                background_task_store,
            ),
            mid_convo_state: agent::MidConvoState::default(),
            configured_prompt_cache_key: config.request_options.prompt_cache_key.clone(),
            request_options: config.request_options,
            configured_reasoning,
            thinking_selection,
            scoped_models: config.scoped_models,
            auto_compaction_enabled: defaults.auto_compaction_enabled,
            auto_retry_enabled: defaults.auto_retry_enabled,
            ultracode_enabled: defaults.ultracode_enabled,
            auto_resize_images: ImageAutoResizeHandle::new(
                config.auto_resize_images,
                config
                    .agent_user_dir
                    .parent()
                    .map(|path| path.join("settings.json")),
            ),
            retry_policy: agent::RetryPolicy {
                max_retries: defaults.retry_max_retries,
                base_delay_ms: defaults.retry_base_delay_ms,
                max_agent_delay_ms: defaults.retry_max_agent_delay_ms,
            },
            compaction_settings: agent::CompactionSettings {
                reserve_tokens: defaults.compaction_reserve_tokens,
                keep_recent_tokens: defaults.compaction_keep_recent_tokens,
            },
            retry_control: RetryControlHandle::default(),
            bash_control: BashControlHandle::default(),
            computer_use,
            browser: None,
            queue,
            pending_switch,
            mcp,
            plugins: Arc::clone(&plugins),
            plugins_started: false,
            plugin_auto_turns: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            settings: None,
            workspace_resource_options: None,
            multi_user,
            collaborator_work: false,
            redactor,
        };
        session.queue.set_plugins(plugins);
        session.persist_current_thinking_selection()?;
        Ok(session)
    }

    /// Process-wide plugin host shared by every session in this runtime.
    pub fn plugins(&self) -> &plugins::PluginManager {
        &self.plugins
    }

    /// Observe and revoke the foreground desktop grant without waiting for the agent loop.
    pub fn computer_use_control(&self) -> crate::runtime::ComputerUseControl {
        self.computer_use.clone()
    }

    /// Cloneable team membership handle used to inspect team state and resolve peers.
    pub fn team_membership(&self) -> crate::runtime::team::TeamMembership {
        self.subagent_config.team.clone()
    }

    /// Enable a managed browser for the local TUI session that owns this handle.
    pub fn enable_browser_control(&mut self) -> crate::runtime::BrowserControl {
        let control = self
            .browser
            .get_or_insert_with(|| {
                crate::runtime::browser_use::BrowserOwner(crate::runtime::BrowserControl::default())
            })
            .0
            .clone();
        self.sync_browser_permissions();
        self.invalidate_context_usage();
        control
    }

    fn sync_browser_permissions(&self) {
        if let Some(browser) = &self.browser {
            browser.0.set_available(
                !self.is_host_task()
                    && self.permission.effective_sandbox_mode() != SandboxMode::ReadOnly,
            );
        }
    }

    pub(crate) fn revoke_browser(&self) {
        if let Some(browser) = &self.browser {
            browser.0.revoke();
        }
    }

    /// Replace the process-wide plugin host (CLI/server inject a loaded manager).
    pub fn set_plugins(&mut self, plugins: Arc<plugins::PluginManager>) {
        self.queue.set_plugins(Arc::clone(&plugins));
        self.subagent_config.plugin_subagent_paths = plugins
            .subagent_paths()
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        if let Ok((definitions, origins, _)) =
            crate::runtime::subagents::discover_agent_catalog_with_origins(
                &self.subagent_config.agent_user_dir,
                &self.subagent_config.agent_project_dir,
                AgentScope::Both,
                &self.subagent_config.plugin_subagent_paths,
            )
        {
            let definitions = definitions.into_values().collect::<Vec<_>>();
            self.subagent_catalog = available_subagents_prompt_with_origins(&definitions, &origins);
        }
        self.plugins = plugins;
        self.plugins_started = false;
        self.invalidate_context_usage();
    }

    /// Install settings used by plugin `ctx.settings.get` and subagent roles.
    pub fn set_settings(&mut self, settings: Arc<VanoraSettings>) {
        self.subagent_config.subagent_models = settings.subagents.clone();
        self.subagent_config.lifecycle = settings.subagent_lifecycle;
        self.permission
            .web_search
            .set_enabled(settings.web_search_enabled);
        self.permission
            .action_review
            .configure(settings.action_review.clone());
        self.settings = Some(settings);
        self.invalidate_context_usage();
    }

    /// Change the advisory review mode for this session and its active workers.
    pub fn set_action_review_mode(&mut self, mode: crate::runtime::ActionReviewMode) {
        let mut settings = self.permission.action_review.settings();
        settings.mode = mode;
        self.permission.action_review.configure(settings);
        self.invalidate_context_usage();
    }

    /// Return recent necessity reviews in reverse completion order.
    pub fn recent_action_reviews(&self) -> Vec<crate::runtime::ActionReviewRecord> {
        self.permission.action_review.recent()
    }

    /// Apply a saved user role model to subsequent subagent invocations.
    pub fn set_user_subagent_role_model(&mut self, role: &str, model: Option<&str>) {
        self.subagent_config
            .subagent_models
            .set_user_role_model(role, model);
        if let Some(settings) = &mut self.settings {
            Arc::make_mut(settings)
                .subagents
                .set_user_role_model(role, model);
        }
    }

    /// Return the role catalog and the models a normal launch will use.
    pub fn subagent_catalog(&self) -> Result<crate::protocol::SubagentsCatalog> {
        let definitions = crate::runtime::subagents::discover_agents_with_extras(
            &self.subagent_config.agent_user_dir,
            &self.subagent_config.agent_project_dir,
            crate::runtime::AgentScope::Both,
            &self.subagent_config.plugin_subagent_paths,
        )?;
        let mut resolved = std::collections::BTreeMap::new();
        for definition in &definitions {
            if let Ok(identity) = self
                .subagent_config
                .resolved_subagent_model_identity(definition)
            {
                resolved.insert(definition.id.clone(), identity);
            }
        }
        crate::runtime::subagents::build_subagent_catalog_with_resolved(
            &self.subagent_config.agent_user_dir,
            &self.subagent_config.agent_project_dir,
            crate::runtime::AgentScope::Both,
            &self.subagent_config.plugin_subagent_paths,
            &self.subagent_config.subagent_models,
            Some(self.subagent_config.provider.id()),
            Some(&self.subagent_config.model),
            self.workspace_trusted,
            Some(&resolved),
        )
    }

    pub(crate) fn compact_tool_catalog(&self) -> bool {
        self.settings
            .as_ref()
            .is_none_or(|settings| !settings.full_tool_catalog)
    }

    pub(super) fn model_tool_specs(&self) -> Result<agent::RequestTools> {
        let catalog_allowlist = crate::runtime::browser_use::catalog_allowlist(
            self.tool_allowlist.as_ref(),
            self.browser.is_some(),
        );
        let (_, _, model) = self.provider.history_identity();
        let model_compat = self
            .provider
            .model_record()
            .and_then(|record| record.compat.clone());
        let mut catalog = agent::ModelToolCatalog::new(
            &self.mcp,
            Some(self.plugins.as_ref()),
            catalog_allowlist.as_deref(),
            self.subagent_config.codemode_mode,
            self.session_search_enabled && self.persistence.is_some(),
            self.compact_tool_catalog(),
            agent::EditToolPreference::for_model(model, model_compat.as_ref()),
        )?;
        catalog.restrict_to_workspace(&self.tool_workspace);
        catalog.apply_sandbox_tools(&self.permission, self.access_review());
        if !self.permission.action_review.enabled() {
            catalog.remove(crate::runtime::action_review::TOOL_NAME);
        }
        if !self.permission.web_search.enabled() {
            catalog.disable_web_search();
        }
        catalog.promote_goal_if_present(self.goal.current().is_some());
        catalog.promote_ultracode_if_present(self.ultracode_enabled);
        Ok(catalog
            .for_turn(
                &self.tool_dir,
                &self.permission,
                self.subagent_config.team.available(),
            )
            .for_provider(
                &self.messages,
                &self.mcp,
                self.subagent_config.codemode_inline_budget,
                &self.provider,
            ))
    }

    pub(crate) fn plugin_actions(
        &self,
        cancellation: &CancellationToken,
    ) -> Arc<plugins::PluginActions> {
        let session_id = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .id
            .to_string();
        let name = self
            .session_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .name
            .clone();
        let (provider, _api, model_id) = self.provider.history_identity();
        let model = self
            .provider
            .model_record()
            .map(|record| {
                serde_json::json!({
                    "provider": record.provider,
                    "id": record.id,
                    "name": record.name,
                    "contextWindow": record.context_window,
                    "maxTokens": record.max_output_tokens,
                    "reasoning": record.capabilities.reasoning,
                })
            })
            .unwrap_or_else(|| serde_json::json!({ "provider": provider, "id": model_id }));
        let thinking = model_selection::thinking_selection_level_name(self.thinking_selection())
            .map(str::to_owned);
        let image_resize = self.image_resize_options().cloned();
        let session_messages =
            if let Some(persistence) = self.persistence.clone().filter(Persistence::is_persisted) {
                plugins::LazySessionMessages::lazy(move || {
                    persistence
                        .store
                        .load(persistence.id)
                        .ok()
                        .and_then(|snapshot| {
                            crate::runtime::persistence::decode_persisted_session(&snapshot).ok()
                        })
                        .map(|(messages, ..)| {
                            messages
                                .iter()
                                .filter_map(|message| serde_json::to_value(message).ok())
                                .collect()
                        })
                        .unwrap_or_default()
                })
            } else if self.plugins.is_empty() {
                let snapshot = Arc::clone(&self.read_snapshot);
                plugins::LazySessionMessages::lazy(move || {
                    let snapshot = snapshot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    crate::runtime::persistence::decode_persisted_session(&snapshot)
                        .map(|(messages, ..)| {
                            messages
                                .iter()
                                .filter_map(|message| serde_json::to_value(message).ok())
                                .collect()
                        })
                        .unwrap_or_default()
                })
            } else {
                let messages = self
                    .messages
                    .iter()
                    .filter_map(|message| serde_json::to_value(message).ok())
                    .collect::<Vec<_>>();
                plugins::LazySessionMessages::from_values(messages)
            };

        let sample_provider = self.provider.clone();
        let sample_request_options = self.request_options.clone();
        let sample_config = self.subagent_config.clone();
        let sample_cancel = cancellation.clone();
        let llm_sampler: plugins::SamplingCallback = Arc::new(move |req| {
            let provider = sample_provider.clone();
            let conversation_options = sample_request_options.clone();
            let config = sample_config.clone();
            let cancel = sample_cancel.clone();
            Box::pin(async move {
                let requested_model = match req.get("model") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(model)) if !model.trim().is_empty() => {
                        Some(model.trim().to_owned())
                    }
                    Some(Value::String(_)) => {
                        return Err(plugins::PluginError::new(
                            plugins::PluginErrorCode::InvalidParams,
                            "llm-sample model must not be empty",
                        ));
                    }
                    Some(_) => {
                        return Err(plugins::PluginError::new(
                            plugins::PluginErrorCode::InvalidParams,
                            "llm-sample model must be a string",
                        ));
                    }
                };
                let overrides_model = requested_model.is_some();
                // A selected model resolves through the same configured provider
                // and catalog path as a subagent. Session credentials and runtime
                // overrides stay authoritative; the request cannot supply keys or URLs.
                let (provider, conversation_options) = match requested_model {
                    None => (provider, conversation_options),
                    Some(selector) => {
                        let resolved = crate::runtime::ResolvedSubagentModel {
                            model: selector,
                            source: crate::runtime::SubagentModelSource::Definition,
                        };
                        let (provider, child) =
                            config.subagent_client(&resolved).await.map_err(|error| {
                                plugins::PluginError::new(
                                    plugins::PluginErrorCode::InvalidParams,
                                    format!(
                                        "llm-sample model {:?} is unavailable: {error:#}",
                                        resolved.model
                                    ),
                                )
                            })?;
                        let options = child
                            .as_deref()
                            .map(|config| config.request_options.clone())
                            .unwrap_or(conversation_options);
                        (provider, options)
                    }
                };
                let mut options = provider.side_request_options(&conversation_options);
                options.session_id = None;
                options.prompt_cache_key = None;
                if overrides_model {
                    // A speed tier belongs to the session's selected model.
                    options.model_speed = None;
                }
                let max_tokens = req
                    .get("maxTokens")
                    .or_else(|| req.get("max_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(1024)
                    .clamp(1, 4096);
                options.max_tokens = Some(max_tokens as u32);
                if let Some(temp) = req.get("temperature").and_then(Value::as_f64) {
                    options.temperature = Some(temp);
                }
                options.signal = Some(cancel);

                let system = req
                    .get("system")
                    .or_else(|| req.get("systemPrompt"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let mut sample_messages = Vec::new();
                if let Some(prompt_text) = req.get("prompt").and_then(Value::as_str) {
                    sample_messages.push(model::Message::User(prompt_text.to_owned()));
                } else if let Some(arr) = req.get("messages").and_then(Value::as_array) {
                    for item in arr {
                        let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
                        let text = item
                            .get("content")
                            .or_else(|| item.get("text"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if role.eq_ignore_ascii_case("assistant") {
                            sample_messages.push(model::Message::Assistant {
                                text,
                                tool_calls: Vec::new(),
                                usage: None,
                                stop_reason: Some("stop".to_owned()),
                                response_id: None,
                                replay: None,
                            });
                        } else {
                            sample_messages.push(model::Message::User(text));
                        }
                    }
                }
                if sample_messages.is_empty() {
                    return Err(plugins::PluginError::new(
                        plugins::PluginErrorCode::InvalidParams,
                        "llm-sample request must include 'prompt' or non-empty 'messages'",
                    ));
                }

                let completion = provider
                    .complete(&sample_messages, &system, &[], &options, &mut |_| Ok(()))
                    .await
                    .map_err(|err| {
                        plugins::PluginError::new(
                            plugins::PluginErrorCode::Runtime,
                            format!("llm-sample failed: {err:#}"),
                        )
                    })?;
                if completion.stop_reason.as_deref() == Some("error") {
                    return Err(plugins::PluginError::new(
                        plugins::PluginErrorCode::Runtime,
                        completion
                            .error_message
                            .unwrap_or_else(|| "llm-sample provider returned an error".to_owned()),
                    ));
                }
                Ok(serde_json::json!({
                    "text": completion.text,
                    "stopReason": completion.stop_reason,
                    "usage": completion.usage,
                }))
            })
        });

        let subagent_root = self.tool_dir.clone();
        let subagent_ws = self.tool_workspace.clone();
        let subagent_exec = Arc::clone(&self.command_executor);
        let subagent_permission = self.permission.clone();
        let subagent_multi_user = Arc::clone(&self.multi_user);
        let subagent_interaction = self.interaction.clone();
        let subagent_allowed = self.session_allowed_tools.clone();
        let mut subagent_cfg = self.subagent_config.clone();
        subagent_cfg.plugin_subagent_paths = self
            .plugins
            .subagent_paths()
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        let subagent_bg = self.background_subagents.clone();
        let subagent_queue = self.queue.clone();
        let subagent_cancel = cancellation.clone();
        let subagent_runner: plugins::SubagentCallback = Arc::new(move |req| {
            let root = subagent_root.clone();
            let ws = subagent_ws.clone();
            let exec = Arc::clone(&subagent_exec);
            // A collaborator can join the run after the plugin got its callbacks.
            let mut permission = subagent_permission.clone();
            permission.collaborator_run = subagent_multi_user.is_collaborator_run();
            permission.multi_user_privacy |= subagent_multi_user.is_privacy_enforced();
            let perm = crate::runtime::tools::ChildPermission::inherit(&permission);
            let interaction = subagent_interaction.clone();
            let allowed = subagent_allowed.clone();
            let cfg = subagent_cfg.clone();
            let bg = subagent_bg.clone();
            let queue = subagent_queue.clone();
            let cancel = subagent_cancel.clone();
            Box::pin(async move {
                let (mut input, model) = plugin_subagent_input(req)?;
                if let Some(model) = model {
                    // Resolve before crossing the thread boundary so an unknown
                    // or unconfigured selector returns a plugin error, not a
                    // failed child run. Credentials and runtime overrides stay
                    // with the session configuration.
                    let resolved = crate::runtime::ResolvedSubagentModel {
                        model: model.clone(),
                        source: crate::runtime::SubagentModelSource::Definition,
                    };
                    cfg.validate_subagent_model(&resolved).map_err(|error| {
                        plugins::PluginError::new(
                            plugins::PluginErrorCode::InvalidParams,
                            format!("subagent model {model:?} is unavailable: {error:#}"),
                        )
                    })?;
                    input["model"] = Value::String(model);
                }
                let action = input["action"].as_str().unwrap_or("start").to_owned();
                let call = model::ToolCall {
                    id: "plugin-subagent".to_owned(),
                    name: "agent".to_owned(),
                    input,
                    arguments_error: None,
                };
                let (result, _) = crate::runtime::tools::execute_subagent_nested(
                    action,
                    call,
                    root,
                    ws,
                    exec,
                    perm,
                    interaction,
                    allowed,
                    cfg,
                    Some(bg),
                    Some(queue),
                    cancel,
                )
                .await;
                Ok(serde_json::json!({
                    "content": result.content,
                    "isError": result.is_error,
                    "details": result.details,
                }))
            })
        });

        Arc::new(plugins::PluginActions {
            session_info: serde_json::json!({
                "id": session_id,
                "cwd": self.tool_dir.to_string_lossy(),
                "name": name,
                "model": model,
                "thinkingLevel": thinking,
                "mode": "tui",
            }),
            session_messages,
            persistence: self.persistence.clone(),
            session_entries: Arc::clone(&self.read_snapshot),
            model_info: model,
            settings: self.settings.clone(),
            workspace: self.tool_workspace.clone(),
            command_executor: Arc::clone(&self.command_executor),
            interaction: self.interaction.clone(),
            queue: Some(self.queue.clone()),
            permissions: self.permission.clone(),
            allowed_tools: Mutex::new(self.session_allowed_tools.clone()),
            mcp: self.mcp.clone(),
            cancellation: cancellation.clone(),
            image_resize,
            plugin_auto_turns: Arc::clone(&self.plugin_auto_turns),
            llm_sampler: Some(llm_sampler),
            subagent_runner: Some(subagent_runner),
            notification_sink: None,
        })
    }

    /// Refresh the provider routing ID used for cache keys, session affinity,
    /// continuation state, and strict-tool session memory. Persisted sessions use
    /// their durable ID; in-memory sessions keep the snapshot's generated ID.
    pub(crate) fn refresh_request_session_id(&mut self) {
        let snapshot = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let session_id = self
            .persistence
            .as_ref()
            .map_or(snapshot.id, |saved| saved.id)
            .to_string();
        // A fresh session may have a parent too. Only a branch with inherited
        // entries can reuse the parent's prefix. Resume reads this same metadata.
        self.request_options.prompt_cache_key =
            self.configured_prompt_cache_key.clone().or_else(|| {
                if !self.provider.compat_flag("supportsForkPromptCache")
                    || !snapshot.metadata.0["forkedFromEntry"].is_string()
                {
                    return None;
                }
                Some(
                    snapshot
                        .parent_session()?
                        .parse::<SessionId>()
                        .ok()?
                        .to_string(),
                )
            });
        self.request_options.session_id = Some(session_id.clone());
        self.subagent_config.request_options.session_id = Some(session_id);

        let origin = snapshot.id;
        let saved = self.persistence.clone();
        let memory = Arc::downgrade(&self.read_snapshot);
        self.background_subagents.record_usage = Some(Arc::new(move |provider, model, usage| {
            let data = serde_json::json!({"provider":provider, "modelId":model, "reason":"subagent", "usage":usage});
            let kind = crate::runtime::session_read::MODEL_USAGE_ENTRY_KIND;
            // A background run can finish after a fork. Write to its original
            // store, never into a live snapshot that may now belong to the fork.
            // While the session still holds the original, the record joins its
            // in-memory copy too, so the next turn does not take it for a change
            // made by another Core and reload the conversation.
            if let Some(saved) = &saved {
                match memory.upgrade() {
                    Some(memory) => saved.append_bookkeeping(&memory, kind, data)?,
                    None => {
                        let _writer = saved.acquire_writer()?;
                        saved.store.append(origin, kind, data)?;
                    }
                }
            } else if let Some(memory) = memory.upgrade() {
                let mut snapshot = memory
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if snapshot.id == origin {
                    crate::runtime::persistence::push_session_entry(&mut snapshot, kind, data);
                }
            }
            Ok(())
        }));
    }

    pub(crate) fn apply_thinking_selection(&mut self, selection: ThinkingSelection) {
        self.thinking_selection.set_thinking(selection);
        let selection = normalized_thinking_selection(selection, self.provider.model_record());
        apply_thinking_selection(
            &mut self.request_options,
            selection,
            self.configured_reasoning,
        );
        self.subagent_config.request_options.reasoning = self.request_options.reasoning;
    }

    pub(crate) fn persist_current_thinking_selection(&self) -> Result<()> {
        let Some(data) = thinking_selection_entry(self.thinking_selection.requested()) else {
            return Ok(());
        };
        append_session_entry(
            self.persistence.as_ref(),
            &self.read_snapshot,
            "thinking_level_change",
            data,
        )?;
        Ok(())
    }

    pub(crate) fn persist_agent_settings(&self, settings: AgentSettings) -> Result<()> {
        append_session_entry(
            self.persistence.as_ref(),
            &self.read_snapshot,
            "agent_settings_change",
            agent_settings_value(settings),
        )?;
        Ok(())
    }

    /// Return the explicitly selected reasoning level for the active session.
    /// `Unspecified` means the provider/model default is in effect.
    pub fn thinking_selection(&self) -> ThinkingSelection {
        self.thinking_selection.thinking()
    }

    /// Whether automatic context compaction is enabled for this session.
    pub fn auto_compaction_enabled(&self) -> bool {
        self.auto_compaction_enabled
    }

    /// Use the configured percentage on the next prompt's compaction checks.
    pub fn set_compaction_trigger_percent(&mut self, percent: Option<u8>) {
        Arc::make_mut(self.settings.get_or_insert_with(Default::default))
            .compaction_trigger_percent = percent.filter(|value| (1..=100).contains(value));
    }

    /// Whether automatic retries are enabled for this session.
    pub fn auto_retry_enabled(&self) -> bool {
        self.auto_retry_enabled
    }

    /// Whether Ultracode aggressive multi-agent orchestration mode is enabled for this session.
    pub fn ultracode_enabled(&self) -> bool {
        self.ultracode_enabled
    }

    /// Whether images are resized to the active model's configured limits.
    pub fn auto_resize_images(&self) -> bool {
        self.auto_resize_images.enabled()
    }

    /// Enable or disable model-specific image resizing for this session. The
    /// switch is runtime-only; frontends persist their own preference.
    pub fn set_auto_resize_images(&self, enabled: bool) {
        self.auto_resize_images.set_enabled(enabled);
    }

    /// Return shared access to the image resizing option used by provider requests.
    pub fn image_auto_resize(&self) -> &ImageAutoResizeHandle {
        &self.auto_resize_images
    }

    pub(crate) fn image_resize_options(&self) -> Option<&crate::runtime::ModelImageResizeOptions> {
        if self.auto_resize_images() {
            self.provider.model_image_resize()
        } else {
            None
        }
    }

    /// Images resized for this session's model the way a prompt resizes
    /// them, so a frontend can send images larger than a Core's prompt
    /// accepts and the model still receives what it would have.
    pub fn resize_prompt_images(
        &self,
        images: &[crate::runtime::RawImageContent],
    ) -> anyhow::Result<Vec<crate::runtime::RawImageContent>> {
        use base64::Engine as _;
        crate::runtime::model::normalize_raw_images(images, self.image_resize_options())?
            .into_iter()
            .map(|image| {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(image.data)
                    .map_err(anyhow::Error::from)?;
                crate::runtime::RawImageContent::from_image_bytes(&bytes)
            })
            .collect()
    }

    /// Enable or disable automatic context compaction for this session.
    pub fn set_auto_compaction_enabled(&mut self, enabled: bool) -> Result<()> {
        if self.queue.snapshot().running {
            anyhow::bail!("cannot set auto compaction while the session is running");
        }
        if self.auto_compaction_enabled == enabled {
            return Ok(());
        }
        let settings = AgentSettings {
            auto_compaction_enabled: enabled,
            auto_retry_enabled: self.auto_retry_enabled,
            ultracode_enabled: self.ultracode_enabled,
        };
        self.persist_agent_settings(settings)?;
        self.auto_compaction_enabled = enabled;
        Ok(())
    }

    /// Enable or disable automatic retries for this session.
    pub fn set_auto_retry_enabled(&mut self, enabled: bool) -> Result<()> {
        if self.queue.snapshot().running {
            anyhow::bail!("cannot set auto retry while the session is running");
        }
        if self.auto_retry_enabled == enabled {
            return Ok(());
        }
        let settings = AgentSettings {
            auto_compaction_enabled: self.auto_compaction_enabled,
            auto_retry_enabled: enabled,
            ultracode_enabled: self.ultracode_enabled,
        };
        self.persist_agent_settings(settings)?;
        self.auto_retry_enabled = enabled;
        Ok(())
    }

    /// Enable or disable Ultracode multi-agent orchestration mode for this session.
    pub fn set_ultracode_enabled(&mut self, enabled: bool) -> Result<()> {
        if self.queue.snapshot().running {
            anyhow::bail!("cannot set ultracode mode while the session is running");
        }
        if self.ultracode_enabled == enabled {
            return Ok(());
        }
        let settings = AgentSettings {
            auto_compaction_enabled: self.auto_compaction_enabled,
            auto_retry_enabled: self.auto_retry_enabled,
            ultracode_enabled: enabled,
        };
        self.persist_agent_settings(settings)?;
        self.ultracode_enabled = enabled;
        Ok(())
    }

    /// Select the transport for subsequent provider requests.
    ///
    /// The choice applies to the next request; an active turn keeps the
    /// transport it started with.
    pub fn set_preferred_transport(&mut self, transport: PreferredTransport) {
        self.request_options.transport = Some(transport);
    }

    /// Enable or disable Vanora's install-telemetry attribution for subsequent
    /// provider requests.
    ///
    /// Enabling attributes a request identity without attribution; disabling
    /// removes only Vanora's attribution, so a caller-supplied one stays. An
    /// active turn keeps the identity it started with.
    pub fn set_install_telemetry(&mut self, enabled: bool) {
        crate::runtime::provider::request::apply_install_telemetry_attribution(
            &mut self.request_options.identity,
            enabled,
        );
    }

    /// Set reasoning effort for subsequent provider requests.
    ///
    /// When the session is idle this persists and applies the selection
    /// immediately. While a run is active the selection is validated and
    /// stored on the shared pending-switch slot; the agent applies it at the
    /// next turn boundary before building its provider request.
    pub fn set_thinking_selection(&mut self, selection: ThinkingSelection) -> Result<()> {
        if self.queue.snapshot().running {
            return self.pending_switch.request_thinking(selection);
        }

        self.pending_switch.clear_thinking();
        self.refresh_request_model()?;
        let selection = session_model::selection_to_store(&self.provider, selection);
        if self.thinking_selection.requested() == selection {
            self.apply_thinking_selection(selection);
            return Ok(());
        }
        if let Some(data) = thinking_selection_entry(selection) {
            append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "thinking_level_change",
                data,
            )?;
        }
        self.apply_thinking_selection(selection);
        Ok(())
    }

    /// Report Pi-shaped context usage for the next request.
    ///
    /// A new conversation starts at zero. The system and tool prefix is part of
    /// the estimate once the conversation has messages.
    ///
    /// After a compaction the last assistant usage describes the context from
    /// before the checkpoint, so `tokens` and `percent` stay `null` until a
    /// later assistant response reports usage, matching Pi's `getContextUsage`.
    pub fn context_usage(&self) -> Option<Value> {
        let context_window = self.provider.context_window();
        if context_window == 0 {
            return None;
        }
        if self.messages.is_empty() {
            return Some(serde_json::json!({
                "tokens": 0,
                "contextWindow": context_window,
                "percent": 0.0,
            }));
        }
        let identity = self.provider.history_identity();
        if let Some(index) = agent::context_checkpoint_index(&self.messages, identity) {
            let has_post_compaction_usage = self.messages[index.saturating_add(1)..]
                .iter()
                .any(|message| provider::estimate::assistant_context_tokens(message).is_some());
            if !has_post_compaction_usage {
                return Some(serde_json::json!({
                    "tokens": Value::Null,
                    "contextWindow": context_window,
                    "percent": Value::Null,
                }));
            }
        }
        let tools_revision = self.tools_revision();
        let mut cache = self
            .context_usage_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cache.as_ref()
            && cached.context_window == context_window
            && cached.tools_revision == tools_revision
            && cached.messages_len == self.messages.len()
            && cached.identity.0 == identity.0
            && cached.identity.1 == identity.1
            && cached.identity.2 == identity.2
            && excluded_matches(&cached.excluded, &self.retry_excluded_messages)
        {
            return Some(cached.value.clone());
        }
        #[cfg(test)]
        self.context_usage_computations
            .fetch_add(1, Ordering::Relaxed);
        let context =
            agent::context_projection(&self.messages, identity, &self.retry_excluded_messages);
        let mut tool_specs = self.model_tool_specs().ok()?;
        let system_prompt = agent::model_system_prompt(
            &self.system_prompt_with_skills(),
            &mut tool_specs,
            &self.provider,
        );
        let tokens = provider::estimate::estimate_context_tokens(
            &context,
            &system_prompt,
            &tool_specs.specs,
        );
        let percent = tokens as f64 / context_window as f64 * 100.0;
        let value = serde_json::json!({
            "tokens": tokens,
            "contextWindow": context_window,
            "percent": percent,
        });
        let mut excluded = self
            .retry_excluded_messages
            .iter()
            .copied()
            .collect::<Vec<_>>();
        excluded.sort_unstable();
        *cache = Some(ContextUsageCache {
            identity: (
                identity.0.to_owned(),
                identity.1.to_owned(),
                identity.2.to_owned(),
            ),
            context_window,
            tools_revision,
            messages_len: self.messages.len(),
            excluded,
            value: value.clone(),
        });
        Some(value)
    }

    pub(crate) fn tools_revision(&self) -> ToolsRevision {
        let allowed_tools = self
            .session_allowed_tools
            .iter()
            .fold(0_u64, |combined, name| {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                name.hash(&mut hasher);
                combined ^ hasher.finish()
            });
        ToolsRevision {
            mcp_definitions: self.mcp.definitions().len(),
            mcp_deferred: self.mcp.has_deferred_tools(),
            plugin_tools: self.plugins.tools().count(),
            allowed_tools,
            codemode_mode: self.subagent_config.codemode_mode,
            web_search_enabled: self.permission.web_search.enabled(),
            codemode_inline_budget: self.subagent_config.codemode_inline_budget,
            plan_active: self.permission.plan.is_active(),
            goal_active: self.goal.active().is_some(),
        }
    }

    pub(crate) fn invalidate_context_usage(&self) {
        *self
            .context_usage_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    #[cfg(test)]
    pub(crate) fn context_usage_computation_count(&self) -> usize {
        self.context_usage_computations.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn persist_pending_for_test(&self) -> Result<()> {
        self.save_pending_session()
    }

    pub(crate) fn save_pending_session(&self) -> Result<()> {
        let Some(persistence) = &self.persistence else {
            return Ok(());
        };
        let (entry_count, active_leaf) = {
            let snapshot = self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (snapshot.entries.len(), snapshot.active_leaf)
        };
        let was_persisted = persistence.is_persisted();
        crate::runtime::persistence::persist_pending_snapshot(
            &persistence.store,
            &persistence.persisted,
            &self.read_snapshot,
        )?;
        if !was_persisted && persistence.is_persisted() {
            persistence.remember_index(entry_count, active_leaf);
        }
        Ok(())
    }

    /// A future that reads what the account's plan has left, so a frontend can show it as soon as
    /// the session opens. `None` when the session's provider reports its quota only with its
    /// responses, or not at all. The future owns what it needs and can run on its own task.
    pub fn plan_quota_fetch(
        &self,
    ) -> Option<futures_util::future::BoxFuture<'static, Option<PlanQuota>>> {
        self.provider.plan_quota_fetch()
    }

    /// What a side question (`/btw`) needs to ask about this conversation, captured now and
    /// usable while a turn runs: the session's model, and the system prompt and tools its
    /// requests carry, so the question reuses the conversation's cached prompt.
    pub fn side_question_source(&self) -> Result<SideQuestionSource> {
        // A prompt stores its system prompt with what plugins appended; until one has run, the
        // stored prompt is the bare base, so the skills and the subagent catalog are added here.
        let with_skills = self.system_prompt_with_skills();
        let base = if self.subagent_config.system_prompt.starts_with(&with_skills) {
            self.subagent_config.system_prompt.clone()
        } else {
            with_skills
        };
        let mut tools = self.model_tool_specs()?;
        let base = agent::model_system_prompt_for_mode(
            &base,
            &mut tools,
            &self.provider,
            self.ultracode_enabled,
        );
        let mut system_prompt = active_system_prompt_with_ultracode(
            &base,
            &self.permission,
            self.access_review(),
            self.ultracode_enabled,
        );
        // The order follows the agent loop, whose cached prompt this reuses.
        if let Some(goal_context) = self.goal.request_context() {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(&goal_context);
        }
        agent::Environment {
            working_directory: &self.tool_dir,
            workspace: &self.tool_workspace,
            permissions: &self.permission,
            executor: self.command_executor.as_ref(),
            offers_shell: tools.offers_shell(),
            resource_review: self.supports_sandbox_review(),
        }
        .append_to(&mut system_prompt);
        let reader = self
            .session_read_handle()
            .context("the session has no reader for its conversation")?;
        Ok(SideQuestionSource {
            provider: self.provider.clone(),
            system_prompt,
            tools: tools.specs,
            request_options: self.request_options.clone(),
            reader,
        })
    }

    /// What an automatic title is asked for with, while the session wants one: it has no name,
    /// and the reader has not sent a message yet, so the one about to be sent is the first.
    pub fn session_title_source(&self) -> Option<crate::runtime::SessionTitleSource> {
        if self.session_name().is_some()
            || self.messages.iter().any(|message| {
                matches!(
                    message,
                    crate::runtime::model::Message::User(_)
                        | crate::runtime::model::Message::UserAt { .. }
                        | crate::runtime::model::Message::UserWithImages { .. }
                )
            })
        {
            return None;
        }
        let name = self.session_name_control_handle();
        Some(crate::runtime::SessionTitleSource {
            provider: self.provider.clone(),
            request_options: self.request_options.clone(),
            session_id: name.session_id(),
            persistence: self.persistence.clone(),
            name,
        })
    }

    /// Records the tokens an automatic title took beside the conversation, so they count toward
    /// the session's usage and spend. No request sends it to the model.
    pub fn record_session_title(&mut self, title: &crate::runtime::SessionTitle) -> Result<()> {
        append_session_entry(
            self.persistence.as_ref(),
            &self.read_snapshot,
            crate::runtime::session_read::MODEL_USAGE_ENTRY_KIND,
            title.usage_entry(),
        )?;
        Ok(())
    }

    /// Records an answered side question beside the conversation: its tokens count toward the
    /// session's usage and spend, and its text is kept for `/btw`'s history. No request sends it
    /// to the model.
    pub fn record_side_question(&mut self, answer: &SideAnswer) -> Result<()> {
        append_session_entry(
            self.persistence.as_ref(),
            &self.read_snapshot,
            crate::runtime::session_read::MODEL_USAGE_ENTRY_KIND,
            serde_json::json!({
                "provider": answer.provider,
                "modelId": answer.model,
                "reason": crate::runtime::side_question::SIDE_QUESTION_USAGE_REASON,
                "usage": answer.usage,
                "question": answer.question,
                "answer": answer.text,
            }),
        )?;
        Ok(())
    }

    /// The side questions this session recorded on its active branch, oldest first.
    pub fn side_question_history(&self) -> Vec<SideQuestionRecord> {
        if let Some(persistence) = &self.persistence
            && persistence.is_persisted()
        {
            return crate::runtime::side_question::side_question_history_indexed(
                &persistence.store,
                persistence.id,
            );
        }
        let snapshot = self
            .read_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        crate::runtime::side_question::side_question_history(&snapshot)
    }

    /// Session statistics with the current context estimate attached.
    pub fn session_stats(&self) -> SessionStatsSnapshot {
        let mut stats = if let Some(persistence) = &self.persistence
            && persistence.is_persisted()
            && let Ok(index) = persistence.store.load_index(persistence.id)
        {
            let mut stats = index.stats.clone();
            stats.session_id = Some(persistence.id.to_string());
            stats
        } else {
            let snapshot = self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let session_id = self.persistence.as_ref().map(|p| p.id);
            compute_session_stats(&snapshot, session_id)
        };
        stats.context_usage = self.context_usage();
        stats
    }

    /// Return this conversation's persistent ID, if it was created or resumed
    /// with a session store.
    pub fn session_id(&self) -> Option<SessionId> {
        self.persistence.as_ref().map(|persistence| persistence.id)
    }

    /// Return this session's optional display name.
    pub fn session_name(&self) -> Option<String> {
        self.session_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .name
            .clone()
    }

    /// Set this session's display name and persist it when this session has a
    /// session store.
    pub fn set_session_name(&self, name: &str) -> Result<()> {
        self.session_name_control_handle().set(name)
    }

    /// Set or clear a Pi-compatible label on an entry in the active branch.
    ///
    /// The label change is appended as a `label` entry and persisted when this
    /// session has a store. Passing `None` (or an empty label) clears the
    /// resolved label, matching Pi's `appendLabelChange`.
    pub fn set_entry_label(&mut self, target: EntryId, label: Option<String>) -> Result<()> {
        self.set_entry_label_with_result(target, label).map(|_| ())
    }

    /// Set an entry label and return the persisted receipt for frontends.
    pub fn set_entry_label_with_result(
        &mut self,
        target: EntryId,
        label: Option<String>,
    ) -> Result<crate::protocol::EntryLabelResult> {
        let on_active_branch = if let Some(persistence) = &self.persistence
            && persistence.is_persisted()
        {
            let index = persistence.store.load_index(persistence.id)?;
            index.by_id.get(&target).is_some_and(|&target_idx| {
                index
                    .active_branch_indices()
                    .is_ok_and(|branch| branch.contains(&target_idx))
            })
        } else {
            let snapshot = self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            snapshot
                .active_branch()?
                .iter()
                .any(|entry| entry.id == target)
        };
        if !on_active_branch {
            anyhow::bail!("session entry {target} is not on the active branch");
        }

        let mut data = serde_json::json!({ "targetId": target.to_string() });
        let label = label.filter(|label| !label.is_empty());
        if let Some(label) = &label {
            data["label"] = Value::String(label.clone());
        }
        let entry = append_session_entry(
            self.persistence.as_ref(),
            &self.read_snapshot,
            "label",
            data,
        )?;
        Ok(crate::protocol::EntryLabelResult {
            entry_id: target.to_string(),
            label_timestamp: label
                .as_ref()
                .and_then(|_| pi_iso_timestamp(entry.created_at_ms)),
            label,
        })
    }

    /// Return cloneable control for a frontend that may change the session
    /// name while the agent is borrowed by an active operation.
    pub fn session_name_control_handle(&self) -> SessionNameHandle {
        SessionNameHandle {
            state: Arc::clone(&self.session_name),
            read_snapshot: Arc::clone(&self.read_snapshot),
        }
    }

    pub(crate) fn sync_session_name_state(&self, name: Option<String>) {
        let mut state = self
            .session_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.name = name;
        state.persistence = self
            .persistence
            .as_ref()
            .map(|persistence| (persistence.store.clone(), persistence.id));
    }

    /// Return a reader for the latest session state. The returned handle
    /// remains usable while the agent runs, including when history is in memory.
    pub fn session_read_handle(&self) -> Option<SessionReadHandle> {
        let source = self
            .persistence
            .as_ref()
            .filter(|persistence| persistence.is_persisted())
            .map(|persistence| SessionReadSource::Persistent {
                store: persistence.store.clone(),
                id: persistence.id,
            })
            .unwrap_or_else(|| SessionReadSource::Memory {
                snapshot: Arc::clone(&self.read_snapshot),
                id: self.persistence.as_ref().map(|persistence| persistence.id),
                saved: self
                    .persistence
                    .as_ref()
                    .map(|persistence| Arc::clone(&persistence.persisted)),
                store: self
                    .persistence
                    .as_ref()
                    .map(|persistence| persistence.store.clone()),
            });
        Some(SessionReadHandle {
            interrupted_goal_entry: self.interrupted_goal_entry.clone(),
            selection: Some(self.thinking_selection.clone()),
            sandbox_capabilities: Arc::clone(&self.sandbox_capabilities),
            source,
            working_directory: self.tool_dir.clone(),
            compaction_active: Arc::clone(&self.compaction_active),
            image_auto_resize: self.auto_resize_images.clone(),
        })
    }

    /// Return cloneable control for cancelling a pending retry delay.
    pub fn retry_control_handle(&self) -> RetryControlHandle {
        self.retry_control.clone()
    }

    /// Multi-user room coordination state shared with the server worker and
    /// interaction channel.
    pub fn multi_user_context(&self) -> Arc<crate::runtime::multi_user::MultiUserContext> {
        Arc::clone(&self.multi_user)
    }

    /// Shared output redactor used to scrub host secrets in multi-user mode.
    pub fn secret_redactor(&self) -> Arc<crate::runtime::privacy::SecretRedactor> {
        Arc::clone(&self.redactor)
    }

    /// Register a literal host secret (for example a server bearer token or
    /// grant secret) so multi-user output scrubbing always redacts it.
    pub fn register_redacted_secret(&self, secret: impl AsRef<str>) {
        self.redactor.register_secret(secret.as_ref());
    }

    /// Read the execution host's current sandbox report, including any
    /// permission update made while a turn owns the session.
    pub fn sandbox_capabilities(&self) -> Option<serde_json::Value> {
        self.sandbox_capabilities
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn supports_sandbox_review(&self) -> bool {
        self.interaction
            .as_ref()
            .is_some_and(InteractionClient::supports_sandbox_review)
    }

    fn access_review(&self) -> AccessReview {
        AccessReview::new(
            self.interaction.as_ref(),
            self.permission.effective_axes().auto_review,
        )
    }

    pub(super) fn publish_sandbox_capabilities(&self) {
        if let Some(control) = &self.live_permissions {
            control.publish_if_current(&self.permission);
            return;
        }
        *self
            .sandbox_capabilities
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = self
            .permission
            .sandbox_capabilities(self.supports_sandbox_review());
    }

    /// Propagate the current multi-user privacy enforcement flag to permissions,
    /// tool filesystem, and command executor.
    pub(crate) fn sync_multi_user_privacy(&mut self) {
        let enforced = self.multi_user.is_privacy_enforced();
        if enforced != self.permission.multi_user_privacy {
            self.permission
                .revoke_session_grants(&mut self.session_allowed_tools);
        }
        self.permission.multi_user_privacy = enforced;
        self.tool_workspace.set_privacy_filter(enforced);
        self.command_executor.set_strip_sensitive_env(enforced);
        self.publish_sandbox_capabilities();
    }

    /// Attach a frontend that can answer `ask` and permission requests.
    /// Without one, those requests fail closed and are returned to the model
    /// as tool errors.
    pub fn set_interaction_client(&mut self, client: InteractionClient) {
        self.interaction = Some(
            client
                .attach_queue(self.queue.clone())
                .with_multi_user(Arc::clone(&self.multi_user), Arc::clone(&self.redactor)),
        );
        self.publish_sandbox_capabilities();
    }

    /// Detach the interaction frontend. Any subsequent user or permission
    /// request fails closed.
    pub fn clear_interaction_client(&mut self) {
        self.interaction = None;
        self.publish_sandbox_capabilities();
    }

    /// Replace the filesystem used by the built-in read, write, and edit tools.
    ///
    /// The configured tool directory is still used as the process working
    /// directory for bash and as the parent scope for native subagents. The
    /// supplied workspace must refer to the same logical working directory.
    pub fn set_tool_workspace(&mut self, mut workspace: ToolWorkspace) {
        self.computer_use.stop();
        self.revoke_browser();
        workspace.set_skill_catalog(self.queue.prompt_resources().skills);
        self.tool_workspace = workspace;
        self.invalidate_context_usage();
        self.permission
            .revoke_session_grants(&mut self.session_allowed_tools);
    }

    /// Let built-in text tools read the connected editor's unsaved buffers.
    /// File writes still pass through the configured workspace filesystem.
    pub fn set_editor_buffers(&mut self, editor: Arc<dyn crate::runtime::EditorBuffers>) {
        self.tool_workspace.set_editor_buffers(editor);
    }

    /// Add native roots explicitly selected by the frontend. Relative tool
    /// paths and sandboxed shell commands continue to start in the primary root.
    pub fn set_additional_workspace_directories(&mut self, roots: Vec<PathBuf>) -> Result<()> {
        let mut canonical = Vec::new();
        for root in roots {
            anyhow::ensure!(
                root.is_absolute(),
                "additional workspace paths must be absolute"
            );
            let root = root.canonicalize()?;
            anyhow::ensure!(
                root.is_dir(),
                "additional workspace paths must be directories"
            );
            if root != self.tool_dir && !canonical.contains(&root) {
                canonical.push(root);
            }
        }
        let stored = if let Some(persistence) = &self.persistence
            && persistence.is_persisted()
        {
            crate::runtime::persistence::session_additional_workspace_directories_indexed(
                &persistence.store,
                persistence.id,
            )?
        } else {
            let snapshot = self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::runtime::session_additional_workspace_directories(&snapshot)?
        };
        if stored != canonical {
            append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "workspace_additional_directories",
                serde_json::to_value(&canonical)?,
            )?;
        }
        let canonical = Arc::<[PathBuf]>::from(canonical);
        self.tool_workspace
            .set_additional_roots(Arc::clone(&canonical))?;
        self.permission.additional_workspace_roots = canonical;
        Ok(())
    }

    /// Limit model tool use to the named tools for this session. An empty list disables tools.
    pub fn set_tool_allowlist(&mut self, tools: std::collections::HashSet<String>) {
        self.permission.resources.enabled = false;
        if self.permission.resources.active() {
            self.permission
                .revoke_session_grants(&mut self.session_allowed_tools);
            self.publish_sandbox_capabilities();
        }
        self.tool_allowlist = Some(crate::runtime::tools::normalize_tool_names(tools));
        self.invalidate_context_usage();
    }

    /// Select the tools available to a delegated run.
    pub fn configure_host_task_tools(&mut self) {
        self.host_task_desktop_workspace = None;
        self.permission
            .host_task_checkout
            .get_or_insert_with(|| self.tool_dir.clone());
        self.sync_command_executor();
        self.tool_workspace.disable_lsp();
        self.subagent_catalog.clear();
        self.set_tool_allowlist(
            [
                "read",
                "grep",
                "find",
                "ls",
                "edit",
                "write",
                "ask",
                "todo",
                "bash",
                "ps",
                "write_stdin",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        );
    }

    /// Allow configured test desktops for the original workspace of a legacy copy-based task.
    pub fn configure_host_task_computer_use(&mut self, workspace: &Path) {
        self.configure_host_task_desktop(workspace, false);
    }

    /// Allow configured test desktops only for the exact directory of an owner in-place task.
    pub fn configure_in_place_host_task_computer_use(&mut self, directory: &Path) {
        self.configure_host_task_desktop(directory, true);
    }

    fn configure_host_task_desktop(&mut self, directory: &Path, in_place: bool) {
        let Some(checkout) = &self.host_task_checkout else {
            return;
        };
        let Some(tools) = self.tool_allowlist.as_mut() else {
            return;
        };
        let checkout = dunce::simplified(checkout);
        let registered = dunce::simplified(directory);
        let workspace = dunce::canonicalize(registered).ok().filter(|original| {
            original.as_path() == registered
                && if in_place {
                    registered == checkout && registered == dunce::simplified(&self.tool_dir)
                } else {
                    registered != checkout && checkout.starts_with(registered)
                }
        });
        self.host_task_desktop_workspace = workspace;
        if self.host_task_desktop_workspace.is_some() {
            tools.insert(crate::runtime::computer_use::TOOL_NAME.to_owned());
        } else {
            tools.remove(crate::runtime::computer_use::TOOL_NAME);
        }
        self.invalidate_context_usage();
    }

    /// Whether the session is executing a delegated Host task.
    pub fn is_host_task(&self) -> bool {
        self.permission.host_task_checkout.is_some()
    }

    /// Stop persistent Host task command sessions before returning file changes.
    pub async fn settle_host_task_processes(&self) -> Result<()> {
        self.command_executor.settle_sessions().await
    }

    /// Give a local session's model read-only access to the current
    /// conversation and saved history across working directories. Hosted or
    /// shared runtimes should leave this disabled.
    /// Search results become part of the current conversation.
    pub fn enable_session_search(&mut self) {
        self.session_search_enabled = true;
        self.invalidate_context_usage();
    }

    /// Replace the executor used by `bash` and `write_stdin`.
    ///
    /// The executor may run processes locally or through a headless runtime.
    /// Pi's bash output formatting remains in the shared core.
    pub fn set_tool_command_executor(&mut self, executor: Arc<dyn ToolCommandExecutor>) {
        if !Arc::ptr_eq(&self.command_executor, &executor)
            || self.permission.sandbox_active != executor.confinement().is_sandboxed()
            || self.permission.sandbox_refusal.as_deref() != executor.sandbox_refusal()
        {
            self.computer_use.stop();
            self.revoke_browser();
            self.permission
                .revoke_session_grants(&mut self.session_allowed_tools);
        }
        executor.set_strip_sensitive_env(self.multi_user.is_privacy_enforced());
        self.command_executor = Arc::clone(&executor);
        *self
            .command_executor_handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = executor;
        self.command_executor_settings = self.permission.effective_axes().into();
        update_command_confinement(&mut self.permission, self.command_executor.as_ref());
        self.publish_sandbox_capabilities();
    }

    /// Rebuild the command executor for the session's effective sandbox settings.
    pub(crate) fn rebuild_command_executor(&mut self) {
        let project_environment = project_environment_variables(self.project.as_ref());
        self.command_executor_settings = rebuild_command_executor_for_session(
            &self.tool_dir,
            self.host_task_checkout.as_deref(),
            self.workspace_trusted,
            project_environment,
            &mut self.command_executor,
            &self.command_executor_handle,
            &mut self.permission,
            self.command_executor_settings,
        );
        self.sync_multi_user_privacy();
    }

    /// Retry a sandbox that could not start. Adopt a working sandbox or an
    /// updated refusal, never an unconfined executor. Replacing the executor
    /// revokes session approvals.
    pub(crate) async fn adopt_available_sandbox(&mut self) {
        if !self.command_executor.awaits_sandbox() {
            return;
        }
        let settings: CommandSandboxSettings = self.permission.effective_axes().into();
        if settings.mode == SandboxMode::DangerFullAccess {
            return;
        }
        // A platform sandbox probe can block while it starts a restricted process.
        let directory = self
            .host_task_checkout
            .clone()
            .unwrap_or_else(|| self.tool_dir.clone());
        let workspace_trusted = self.workspace_trusted;
        let managed = self.permission.managed_host_checkout;
        let project_environment = project_environment_variables(self.project.as_ref());
        let Ok(executor) = tokio::task::spawn_blocking(move || {
            build_command_executor(
                &directory,
                settings,
                workspace_trusted,
                managed,
                project_environment,
            )
        })
        .await
        else {
            return;
        };
        if should_adopt_sandbox_retry(self.command_executor.as_ref(), executor.as_ref()) {
            self.command_executor.reset_sessions();
            self.set_tool_command_executor(executor);
        }
    }

    /// Rebuild the executor only when the effective sandbox settings changed.
    pub(crate) fn sync_command_executor(&mut self) {
        self.sync_browser_permissions();
        if executor_needs_update(
            self.command_executor.as_ref(),
            self.command_executor_settings,
            self.permission.effective_axes().into(),
        ) {
            self.rebuild_command_executor();
        }
        let access = self.permission.tool_file_access();
        self.tool_workspace
            .set_file_access(access.read_outside, access.write_outside);
        self.sync_multi_user_privacy();
    }

    /// Return the current plan-mode state.
    pub fn plan_state(&self) -> &PlanState {
        &self.permission.plan
    }

    /// Return the current permission preset label.
    pub fn permission_preset(&self) -> PermissionPreset {
        self.permission.preset
    }

    /// The sandbox mode chosen for this session.
    pub fn sandbox_mode(&self) -> crate::runtime::permissions::SandboxMode {
        self.permission.effective_sandbox_mode()
    }

    /// Whether the current tool command executor enforces a sandbox.
    pub fn sandbox_active(&self) -> bool {
        self.command_executor.confinement().is_sandboxed()
    }

    /// The approval policy chosen for this session.
    pub fn approval_policy(&self) -> crate::runtime::permissions::ApprovalPolicy {
        self.permission.axes.approval
    }

    /// Whether calls that leave the confinement go to automatic review.
    pub fn auto_review(&self) -> bool {
        self.permission.axes.auto_review
    }

    /// The axes in force, with plan mode already applied.
    pub fn permission_axes(&self) -> crate::runtime::permissions::PermissionAxes {
        self.permission.effective_axes()
    }

    /// Share live permission controls for the duration of the next operation.
    pub fn begin_live_permissions(&mut self) -> SessionPermissionControl {
        debug_assert!(self.live_permissions.is_none());
        let control = SessionPermissionControl {
            command_executor_handle: Arc::clone(&self.command_executor_handle),
            sandbox_capabilities: Arc::clone(&self.sandbox_capabilities),
            sandbox_review: self.supports_sandbox_review(),
            state: Arc::new(Mutex::new(ActivePermissionState {
                permission: self.permission.clone(),
                changed: false,
                closed: false,
            })),
            persistence: self.persistence.clone(),
            read_snapshot: Arc::clone(&self.read_snapshot),
            computer_use: self.computer_use.clone(),
        };
        self.live_permissions = Some(control.clone());
        control
    }

    /// Reconcile settings even if the operation exited before its next tool call.
    pub fn finish_live_permissions(&mut self) {
        if let Some(control) = self.live_permissions.take() {
            control.refresh_inner(&mut self.permission, &mut self.session_allowed_tools, true);
            self.permission_mode = crate::runtime::tools::permission_mode_for(&self.permission);
            self.sync_command_executor();
        }
    }

    /// Apply a frontend-requested permission preset change.
    pub fn set_permission_preset(&mut self, preset: PermissionPreset) -> Result<()> {
        self.set_permission_axes(preset.axes())
    }

    /// Apply axes chosen individually, keeping the preset label truthful.
    ///
    /// The axes are saved with the session so a resume does not silently fall
    /// back to the preset the caller started with.
    pub fn set_permission_axes(
        &mut self,
        axes: crate::runtime::permissions::PermissionAxes,
    ) -> Result<()> {
        let effective = axes.for_host();
        if self.permission.axes == effective {
            return Ok(());
        }
        append_session_entry(
            self.persistence.as_ref(),
            &self.read_snapshot,
            "permission_state",
            serde_json::to_value(axes)?,
        )
        .context("could not persist permission axes")?;

        let previous_axes = self.permission.effective_axes();
        self.permission.set_axes(effective);
        self.permission_mode = crate::runtime::tools::permission_mode_for(&self.permission);
        if self.permission.effective_axes() != previous_axes {
            self.computer_use.stop();
            self.revoke_browser();
            self.permission
                .revoke_session_grants(&mut self.session_allowed_tools);
        }
        self.sync_command_executor();
        Ok(())
    }

    /// Apply a frontend-requested plan-mode mutation outside a model turn.
    ///
    /// `/plan` toggles read-only planning; `/plan on` enters it and `/plan off`
    /// leaves it. Submitting a `<proposed_plan>...</proposed_plan>` block in
    /// plan mode is the path that presents a plan for approval, so this method
    /// never silently adopts a plan.
    pub fn apply_plan_action(&mut self, input: &serde_json::Value) -> Result<PlanState> {
        let action = input
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let plan_text = input
            .get("plan")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|plan| !plan.is_empty())
            .map(str::to_owned);
        let previous_plan = self.permission.plan.clone();
        let previous_preset = self.permission.preset;
        let previous_mode = self.permission_mode;
        match action {
            "on" | "enter" | "start" => {
                if !self.permission.plan.is_active() {
                    self.permission.enter_plan();
                }
                if let Some(plan) = plan_text {
                    self.permission.plan.set_plan(plan);
                }
            }
            "off" | "exit" | "stop" => {
                if self.permission.plan.is_active() {
                    self.permission.leave_plan_on_host();
                }
            }
            "toggle" => {
                if self.permission.plan.is_active() {
                    self.permission.leave_plan_on_host();
                } else {
                    self.permission.enter_plan();
                }
            }
            "set" | "update" => {
                if !self.permission.plan.is_active() {
                    bail!("plan mode is not active; run /plan on first");
                }
                let plan = plan_text.context("plan text must not be empty")?;
                self.permission.plan.set_plan(plan);
            }
            "status" | "" => {}
            other => {
                bail!("unknown plan action {other:?}; expected on, off, toggle, set, or status")
            }
        }
        self.permission_mode = crate::runtime::tools::permission_mode_for(&self.permission);
        if self.permission.plan != previous_plan
            && let Err(error) = append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "plan_state",
                serde_json::to_value(&self.permission.plan)?,
            )
        {
            self.permission.plan = previous_plan;
            self.permission.preset = previous_preset;
            self.permission_mode = previous_mode;
            self.sync_command_executor();
            return Err(error.context("could not persist plan state"));
        }
        if self.permission.plan.is_active() != previous_plan.is_active() {
            self.computer_use.stop();
            self.revoke_browser();
            self.permission
                .revoke_session_grants(&mut self.session_allowed_tools);
        }
        self.sync_command_executor();
        Ok(self.permission.plan.clone())
    }

    /// Return the serializable current goal state.
    pub fn goal_state(&self) -> &GoalState {
        &self.goal
    }

    /// Apply a user-requested goal action and persist its result.
    pub fn apply_goal_action(&mut self, input: &serde_json::Value) -> Result<GoalActionResult> {
        self.goal.policy = GoalPolicy {
            persisted: self.persistence.is_some(),
            token_budget_cap: self
                .settings
                .as_ref()
                .and_then(|settings| settings.max_goal_token_budget),
        };
        let files = self
            .tool_workspace
            .local_root()
            .map(crate::runtime::goal_files::GoalFiles::new);
        let already_active = self.goal.active().is_some();
        let mut result = self.goal.apply_session_action(
            input,
            files.as_ref(),
            self.permission.plan.is_active(),
            &mut |state| {
                append_session_entry_with_trigger(
                    self.persistence.as_ref(),
                    &self.read_snapshot,
                    "goal_state",
                    serde_json::to_value(state)?,
                    true,
                )?;
                Ok(())
            },
        )?;
        if already_active
            && input["action"] == "resume"
            && let Some(active) = result.goal.active()
        {
            result.message = format!("Continuing goal #{}: {}", active.id, active.title);
        }
        Ok(result)
    }

    /// Return this conversation's serializable TODO list.
    pub fn todo_state(&self) -> &TodoState {
        &self.todos
    }

    /// Whether dropping and reopening an idle persisted agent would lose
    /// live work, session tool approvals, or runtime-only provider options.
    pub fn has_nonpersistent_runtime_state(&self) -> bool {
        !self.session_allowed_tools.is_empty()
            || self.pending_switch.has_pending()
            || self.background_subagents.active_count() != 0
            || self.queue.has_background_activity()
            || self.subagent_config.team.is_joined()
            || self.request_options.model_speed == Some(ModelSpeed::Fast)
            || self.mcp.has_live_connections()
            || (self.plugins_started && !self.plugins.is_empty())
    }

    /// Return cloneable queue, cancellation, and idle controls for this
    /// session. A frontend can retain this handle while another task owns the
    /// mutable `AgentSession` and runs prompts.
    pub fn queue_handle(&self) -> AgentQueueHandle {
        self.queue.clone()
    }

    /// A handle on this session's subagent runs for a frontend: read, watch,
    /// steer and stop them. It stays usable while the session runs a turn, and
    /// follows the session when it switches with `/new` or a resume.
    pub fn subagent_control(&self) -> crate::runtime::subagent_runtime::SubagentControl {
        let snapshot = Arc::clone(&self.read_snapshot);
        let team = Some(crate::runtime::subagent_runtime::TeamAccess {
            membership: self.subagent_config.team.clone(),
            store: self
                .persistence
                .as_ref()
                .map(|persistence| persistence.store.clone()),
        });
        crate::runtime::subagent_runtime::SubagentControl::new(
            self.background_subagents.clone(),
            Arc::new(move || {
                snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .id
                    .to_string()
            }),
        )
        .with_workflows(self.workflows.handle())
        .with_processes(Arc::clone(&self.command_executor_handle))
        .with_team(team)
    }

    /// Send steering input to a running background subagent task.
    pub fn message_subagent_run(
        &self,
        task_id: &str,
        message: impl Into<String>,
    ) -> Result<BackgroundSubagentMessageOutcome> {
        self.background_subagents
            .message(task_id, message, PromptBehavior::Steer)
    }

    /// Have each prompt wait up to `limit` for the background agents and
    /// workflows it started, and report their results before it ends. Without
    /// this, their results start a later turn, which a session that ends with
    /// its prompts does not have.
    pub fn wait_for_background_agents(&self, limit: std::time::Duration) {
        self.background_subagents.set_completion_wait(limit);
    }

    /// Stop this session's subagents before it is dropped, and wait until
    /// their work is saved. This takes some seconds at most.
    pub async fn shut_down_subagents(&self) {
        self.background_subagents.shut_down().await;
    }

    /// Return the session's current subagent runs, including live and finished
    /// delegate and batch runs.
    pub fn subagent_runs(
        &self,
    ) -> Vec<crate::runtime::subagent_runtime::BackgroundSubagentSnapshot> {
        self.background_subagents.runs()
    }

    /// Subscribe to run-level subagent updates for a fleet or sidebar view.
    pub fn subscribe_subagent_runs(
        &self,
    ) -> tokio::sync::watch::Receiver<
        Vec<crate::runtime::subagent_runtime::BackgroundSubagentSnapshot>,
    > {
        self.background_subagents.subscribe()
    }

    /// The other members of the team this session joined; none while it joined no team.
    pub fn team_sessions(&self) -> Vec<crate::runtime::team::TeamSession> {
        self.team_snapshot().sessions
    }

    /// Send a message to another member of this session's team, joining the workspace's team
    /// first when the session is in none, so the reply finds its way back.
    ///
    /// The reader sends these from the team commands and the sidebar. The mailbox lives in
    /// Vanora's own data directory, not in a project, so the workspace's file-access policy,
    /// which governs what the agent may write, does not apply to it.
    pub fn send_team_message(&self, target: &str, message: &str, mode: &str) -> Result<()> {
        let session_id = self
            .session_id()
            .map(|id| id.to_string())
            .context("team messaging requires a persisted session")?;
        let root = self.subagent_config.team.ensure_joined(&session_id)?;
        crate::runtime::team::send(&root, &session_id, target, message, mode)
    }

    /// The shared task board of this session's team; empty while it joined no team.
    pub fn team_tasks(&self) -> Vec<crate::runtime::team::TeamTask> {
        self.team_snapshot().tasks
    }

    /// Read the team view for the connected Core host: the team this session joined, its other
    /// members and its board.
    pub fn team_snapshot(&self) -> crate::runtime::team::TeamSnapshot {
        self.session_id()
            .and_then(|id| {
                crate::runtime::team::snapshot(&self.subagent_config.team, &id.to_string()).ok()
            })
            .unwrap_or_default()
    }

    /// Join the team named `team`, or the workspace's team without a name. Returns its name.
    pub fn join_team(&self, team: Option<&str>) -> Result<String> {
        let session_id = self
            .session_id()
            .map(|id| id.to_string())
            .context("joining a team requires a persisted session")?;
        self.subagent_config
            .team
            .join(&session_id, team)
            .map(|(team, _)| team)
    }

    /// Leave the team this session is in. Returns the team it left.
    pub fn leave_team(&self) -> Option<String> {
        self.subagent_config.team.leave()
    }

    /// Queue a team message and return a receipt for the caller.
    pub fn team_message_receipt(&self, target: &str, message: &str, mode: &str) -> Result<String> {
        self.send_team_message(target, message, mode)?;
        Ok(format!("Queued a message for team session {target}."))
    }

    /// Return the outcome of steering a background task.
    pub fn subagent_message_receipt(
        &self,
        task_id: &str,
        message: impl Into<String>,
    ) -> Result<String> {
        Ok(match self.message_subagent_run(task_id, message)? {
            BackgroundSubagentMessageOutcome::Accepted => "Subagent message queued.".to_owned(),
            BackgroundSubagentMessageOutcome::NotRunning(status) => {
                format!("Subagent task is {status:?}.")
            }
            BackgroundSubagentMessageOutcome::Interrupted => {
                "Subagent task was interrupted.".to_owned()
            }
        })
    }

    /// Return the current session's workflow runs for the `/workflows` view.
    pub fn workflow_runs(&self) -> Vec<crate::runtime::workflow::WorkflowRunSnapshot> {
        crate::runtime::workflow::workflow_runs(&self.workflows)
    }

    /// Request cancellation of an active workflow run in this session.
    pub fn stop_workflow(&self, run_id: &str) -> Result<bool> {
        self.workflows.handle().stop(run_id)
    }

    /// Return read-only snapshots of background shell processes started in this session.
    pub fn background_processes(&self) -> Vec<crate::protocol::BackgroundProcessSnapshot> {
        self.command_executor.background_processes()
    }

    /// Request termination of a background shell process in this session.
    pub fn stop_background_process(&self, session_id: &str) -> Result<bool> {
        self.command_executor.stop_background_session(session_id)
    }

    /// Whether settled background runs should be reported to the parent queue.
    pub fn subagent_notify_parent(&self) -> bool {
        self.settings
            .as_ref()
            .is_some_and(|settings| settings.subagent_notify_parent)
    }

    /// Return a cloneable slot for model/thinking switches requested while a
    /// run owns the mutable session. The agent applies them at its next turn
    /// boundary before building a provider request.
    pub fn pending_switch_handle(&self) -> PendingSwitchHandle {
        self.pending_switch.clone()
    }

    /// Configure resources for future user prompts and queued commands.
    pub fn set_prompt_templates(&mut self, templates: Arc<PromptTemplates>) {
        self.queue.set_prompt_templates(templates);
    }

    /// Configure the skill commands and catalog used by the headless agent.
    pub fn set_skill_catalog(&mut self, skills: Arc<SkillCatalog>) {
        self.tool_workspace.set_skill_catalog(Arc::clone(&skills));
        self.queue.set_skill_catalog(skills);
        self.invalidate_context_usage();
    }

    pub(crate) fn system_prompt_with_skills(&self) -> String {
        let mut prompt = self.system_prompt.clone();
        if self.tool_workspace.has_local_skill_reader() {
            self.queue
                .prompt_resources()
                .skills
                .append_to_system_prompt(&mut prompt);
        }
        if !self.subagent_catalog.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(&self.subagent_catalog);
        }
        prompt
    }

    /// Re-read AGENTS.md/CLAUDE.md context files and rebuild the base system
    /// prompt with the same construction-time inputs.
    ///
    /// Provider settings, model selection, session history, and persistence are
    /// left untouched. Returns whether the rebuilt prompt changed. Skill
    /// commands remain appended by the next prompt through the normal prompt
    /// composition path.
    pub fn reload_context_files(&mut self) -> Result<bool> {
        if !self.context_files_enabled {
            return Ok(false);
        }
        let context_files = context_files::load_context_files(
            self.workspace_trusted.then_some(self.tool_dir.as_path()),
            &self.context_agent_dir,
            self.host_task_checkout.as_deref(),
        );
        let system_prompt = agent::build_system_prompt(
            self.custom_system_prompt.as_deref(),
            &self.append_system_prompt,
            &context_files,
        );
        self.subagent_config.plugin_subagent_paths = self
            .plugins
            .subagent_paths()
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        let subagent_catalog = match crate::runtime::subagents::discover_agent_catalog_with_origins(
            &self.subagent_config.agent_user_dir,
            &self.subagent_config.agent_project_dir,
            AgentScope::Both,
            &self.subagent_config.plugin_subagent_paths,
        ) {
            Ok((definitions, origins, _)) => {
                let definitions = definitions.into_values().collect::<Vec<_>>();
                available_subagents_prompt_with_origins(&definitions, &origins)
            }
            Err(error) => {
                log::warn!("vanora: could not list subagents for the system prompt: {error:#}");
                String::new()
            }
        };
        if system_prompt == self.system_prompt && subagent_catalog == self.subagent_catalog {
            return Ok(false);
        }
        self.subagent_catalog = subagent_catalog;
        self.system_prompt = system_prompt.clone();
        self.subagent_config.system_prompt = system_prompt;
        self.invalidate_context_usage();
        Ok(true)
    }

    /// Number of normalized records retained in this in-memory conversation.
    pub fn message_count(&self) -> usize {
        self.messages.len()
    }
}

#[cfg(test)]
mod sandbox_startup_tests;
