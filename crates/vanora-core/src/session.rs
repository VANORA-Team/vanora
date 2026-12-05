//! The `AgentSession` runtime: construction, settings, context usage,
//! plan/goal state, and the system prompt and sandbox executor it runs with.

use super::*;

/// A headless conversation runtime. Frontends own presentation and send prompts
/// through this object; conversation state remains in the shared core.
pub struct AgentSession {
    pub(crate) provider: provider::ProviderClient,
    /// Credential kind resolved for the session's provider, such as `oauth` or
    /// `api_key`. `None` when nothing records it, such as an explicit API key.
    pub(crate) credential_type: Option<String>,
    pub(crate) tool_dir: PathBuf,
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
    /// Sandbox mode the current command executor was built for, so plan-mode
    /// transitions rebuild it only when the effective mode changes.
    pub(crate) command_executor_sandbox_mode: SandboxMode,
    pub(crate) messages: Vec<model::Message>,
    /// The last context estimate, kept so repeated stat reads during a turn do
    /// not rebuild the tool loadout and system prompt.
    pub(crate) context_usage_cache: Mutex<Option<ContextUsageCache>>,
    #[cfg(test)]
    pub(crate) context_usage_computations: AtomicUsize,
    pub(crate) read_snapshot: Arc<Mutex<vanora_session::SessionSnapshot>>,
    pub(crate) compaction_active: Arc<AtomicBool>,
    pub(crate) retry_excluded_messages: std::collections::HashSet<usize>,
    pub(crate) persistence: Option<Persistence>,
    pub(crate) exclusive_writer: Option<Arc<vanora_session::SessionWriter>>,
    pub(crate) session_search_enabled: bool,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) initial_permission_axes: crate::permissions::PermissionAxes,
    pub(crate) permission: SessionPermissions,
    pub(crate) live_permissions: Option<SessionPermissionControl>,
    pub(crate) tool_execution_mode: ToolExecutionMode,
    pub(crate) interaction: Option<InteractionClient>,
    pub(crate) goal: GoalState,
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
    /// Prompt and tool loadout declared on the previous turn, used to emit
    /// mid-conversation updates when either changes.
    pub(crate) mid_convo_state: agent::MidConvoState,
    pub(crate) request_options: ProviderRequestOptions,
    pub(crate) configured_reasoning: Option<ThinkingLevel>,
    pub(crate) thinking_selection: ThinkingSelection,
    pub(crate) scoped_models: Vec<ScopedModel>,
    pub(crate) auto_compaction_enabled: bool,
    pub(crate) auto_retry_enabled: bool,
    /// Runtime-toggleable model image resizing; shared so a setting update can
    /// take effect without rebuilding the session.
    pub(crate) auto_resize_images: ImageAutoResizeHandle,
    pub(crate) retry_policy: agent::RetryPolicy,
    pub(crate) compaction_settings: agent::CompactionSettings,
    pub(crate) retry_control: RetryControlHandle,
    pub(crate) bash_control: BashControlHandle,
    pub(crate) computer_use: crate::ComputerUseControl,
    pub(crate) browser: Option<crate::browser::BrowserOwner>,
    pub(crate) queue: AgentQueueHandle,
    pub(crate) pending_switch: PendingSwitchHandle,
    pub(crate) mcp: mcp::McpClientManager,
    pub(crate) plugins: Arc<plugins::PluginManager>,
    pub(crate) plugins_started: bool,
    pub(crate) plugin_auto_turns: Arc<std::sync::atomic::AtomicU32>,
    pub(crate) settings: Option<Arc<VanoraSettings>>,
    pub(crate) workspace_resource_options:
        Option<crate::workspace_resources::WorkspaceResourceOptions>,
    /// Multi-user room coordination state shared with the interaction channel
    /// and server worker.
    pub(crate) multi_user: Arc<crate::multi_user::MultiUserContext>,
    /// Output and payload redactor seeded with host environment secrets and
    /// active credentials.
    pub(crate) redactor: Arc<crate::privacy::SecretRedactor>,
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

/// Result returned after a frontend (not model) goal mutation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalActionResult {
    /// User-facing message produced by the goal state machine.
    pub message: String,
    /// Complete goal state after the mutation.
    pub goal: GoalState,
    /// Full editable text returned by an explicit objective read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objective_text: Option<String>,
}

impl GoalActionResult {
    /// An editor read only returns the text. Later progress updates can grow the
    /// goal snapshot without reducing the size of the objective the editor can open.
    pub fn into_rpc_data(self) -> Value {
        match self.objective_text {
            Some(text) => serde_json::json!({ "objectiveText": text }),
            None => serde_json::json!(self),
        }
    }
}

/// Goal actions that can start automatic work when their resulting goal is active.
pub fn goal_action_starts_run(input: &Value) -> bool {
    matches!(
        input.get("action").and_then(Value::as_str),
        Some("set" | "replace" | "edit" | "resume")
    )
}

type GoalReply = Box<dyn FnOnce(Result<GoalActionResult>) -> Result<()> + Send>;

/// Goal commands serviced by the foreground run while it waits for model or tool work.
#[derive(Default)]
pub struct SessionGoalControl {
    files: Option<crate::goal_files::GoalFiles>,
    pending: Mutex<std::collections::VecDeque<(Value, GoalReply)>>,
    ready: tokio::sync::Notify,
    revision: std::sync::atomic::AtomicU64,
    stopped_automatic: AtomicBool,
    request: Mutex<Option<(u64, Option<u64>)>>,
    objective_update: Mutex<Option<(u64, String)>>,
}

impl SessionGoalControl {
    /// Reply after the session has applied the action, or when the run ends early.
    pub fn submit(
        &self,
        input: Value,
        reply: impl FnOnce(Result<GoalActionResult>) -> Result<()> + Send + 'static,
    ) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back((input, Box::new(reply)));
        self.ready.notify_one();
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    pub(crate) fn begin_request(&self, goal: &GoalState) {
        *self
            .request
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((self.revision(), goal.active().map(|goal| goal.id)));
    }

    pub(crate) fn current_request(&self) -> bool {
        self.request
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none_or(|(revision, _)| revision == self.revision())
    }

    pub(crate) fn request_goal_id(&self) -> Option<Option<u64>> {
        self.request
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map(|(_, id)| id)
    }

    pub(crate) fn stopped_automatic(&self) -> bool {
        self.stopped_automatic.load(Ordering::Relaxed)
    }

    pub(crate) fn take_objective_update(&self, goal: &GoalState) -> Option<String> {
        let (id, title) = self
            .objective_update
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()?;
        let current = goal
            .active()
            .filter(|current| current.id == id && current.title == title)?;
        Some(format!(
            "The user updated the current goal objective. Use the revised objective for the remaining work.\n{}",
            crate::goal::goal_context(current)
        ))
    }

    pub(crate) async fn while_running<T>(
        control: Option<&Self>,
        mut work: futures_util::future::BoxFuture<'_, T>,
        mut handle: impl FnMut(&Self) -> Result<()>,
    ) -> Result<T> {
        let Some(control) = control else {
            return Ok(work.await);
        };
        loop {
            tokio::select! {
                biased;
                () = control.ready.notified() => handle(control)?,
                output = &mut work => return Ok(output),
            }
        }
    }

    pub(crate) fn apply_pending(
        &self,
        goal: &mut GoalState,
        todos: &TodoState,
        persist: &mut dyn FnMut(&GoalState) -> Result<()>,
        sink: &mut dyn FnMut(AgentEvent) -> Result<()>,
    ) -> Result<()> {
        loop {
            let next = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front();
            let Some((input, reply)) = next else {
                return Ok(());
            };
            let previous = goal.current().cloned();
            let result = goal.apply_user_action(&input, self.files.as_ref(), persist);
            let current = goal.current();
            if result.is_ok() && previous.as_ref() != current {
                self.revision.fetch_add(1, Ordering::Relaxed);
                self.stopped_automatic
                    .store(goal.active().is_none(), Ordering::Relaxed);
                if let (Some(previous), Some(current)) = (previous, goal.active())
                    && previous.id == current.id
                    && previous.title != current.title
                {
                    *self
                        .objective_update
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some((current.id, current.title.clone()));
                }
            }
            let published = match &result {
                Ok(updated) if updated.objective_text.is_none() => {
                    sink(AgentEvent::GoalTodoStateChanged {
                        goal: updated.goal.clone(),
                        todos: todos.clone(),
                    })
                }
                _ => Ok(()),
            };
            reply(result)?;
            published?;
        }
    }
}

impl Drop for SessionGoalControl {
    fn drop(&mut self) {
        // A cancelled or failed run may exit before its next model boundary.
        for (_, reply) in self
            .pending
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
        {
            let _ = reply(Err(anyhow::anyhow!(
                "turn ended before the goal command was applied"
            )));
        }
    }
}

impl AgentSession {
    /// Accept goal commands for the lifetime of this foreground run.
    pub fn begin_live_goals(&mut self) -> Arc<SessionGoalControl> {
        let control = Arc::new(SessionGoalControl {
            files: self
                .tool_workspace
                .local_root()
                .map(crate::goal_files::GoalFiles::new),
            pending: Default::default(),
            ready: Default::default(),
            revision: Default::default(),
            objective_update: Default::default(),
            stopped_automatic: Default::default(),
            request: Default::default(),
        });
        self.live_goals = Arc::downgrade(&control);
        control
    }
}

/// Apply permission settings while an operation owns the session.
#[derive(Clone)]
pub struct SessionPermissionControl {
    state: Arc<Mutex<ActivePermissionState>>,
    persistence: Option<Persistence>,
    read_snapshot: Arc<Mutex<vanora_session::SessionSnapshot>>,
    computer_use: crate::ComputerUseControl,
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
        update: impl FnOnce(crate::permissions::PermissionAxes) -> crate::permissions::PermissionAxes,
    ) -> Result<(PermissionPreset, crate::permissions::PermissionAxes)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            bail!("the session operation has already finished");
        }
        let mut permission = state.permission.clone();
        let axes = update(permission.effective_axes());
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
            }
            state.permission = permission.clone();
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
        state.permission = permission.clone();
        changed
    }
}

pub(crate) fn plan_system_prompt(base: &str, active: bool) -> String {
    if !active {
        return base.to_owned();
    }
    format!(
        "{base}\n\n<plan_mode>\nPlan mode is active. Investigate and produce a complete implementation plan. Do not edit files, run side-effecting commands, or change external state. When the plan is complete, call exit_plan_mode with the full plan so the user can approve, keep planning, or reject it.\n</plan_mode>"
    )
}

/// Composes the prompt a turn actually sends: the session prompt, plan mode,
/// and the permissions in force right now.
///
/// The permissions block is rebuilt every turn so it can distinguish sandboxed,
/// unconfined, and refused shell commands as the executor changes.
pub(crate) fn active_system_prompt(
    base: &str,
    permissions: &crate::permissions::SessionPermissions,
) -> String {
    let with_plan = plan_system_prompt(base, permissions.plan.is_active());
    let boundary = session_boundary(permissions);
    // The renderer keys confinement off `sandbox_active`, so a session whose
    // sandbox exists but is bypassed must report it as inactive here rather
    // than leaving two sources of truth to disagree.
    let sandbox_active = boundary == crate::permissions::Boundary::InsideSandbox;
    let context = permissions
        .context(boundary)
        .with_sandbox_active(sandbox_active);
    format!(
        "{with_plan}\n\n<permissions instructions>\n{}\n</permissions instructions>",
        crate::permissions::render_permissions_instructions(&context).trim_end()
    )
}

/// The boundary a foreground turn's shell commands will actually run under.
///
/// A session's reported boundary records whether an OS sandbox is running.
/// A failed restricted configuration may refuse shell execution entirely;
/// absence of a sandbox need not mean commands can run locally.
pub(crate) fn session_boundary(
    permissions: &crate::permissions::SessionPermissions,
) -> crate::permissions::Boundary {
    use crate::permissions::{Boundary, SandboxMode};
    let sandboxed = permissions.effective_sandbox_mode() != SandboxMode::DangerFullAccess;
    if sandboxed && permissions.sandbox_active {
        Boundary::InsideSandbox
    } else {
        Boundary::SandboxUnavailable
    }
}

pub(crate) fn build_command_executor(
    tool_dir: &Path,
    sandbox_mode: SandboxMode,
    workspace_trusted: bool,
) -> Arc<dyn ToolCommandExecutor> {
    match sandbox_mode {
        SandboxMode::DangerFullAccess => Arc::new(LocalToolCommandExecutor::default()),
        SandboxMode::ReadOnly if crate::sandbox::MACOS_SANDBOX_DISABLED => {
            crate::sandbox::refuse_read_only_shell_on_macos()
        }
        SandboxMode::WorkspaceWrite if crate::sandbox::MACOS_SANDBOX_DISABLED => {
            Arc::new(LocalToolCommandExecutor::default())
        }
        _ => command_executor_from_config(
            SandboxExecutorConfig::from_environment(tool_dir, workspace_trusted),
            sandbox_mode,
        ),
    }
}

fn command_executor_from_config(
    config: anyhow::Result<SandboxExecutorConfig>,
    sandbox_mode: SandboxMode,
) -> Arc<dyn ToolCommandExecutor> {
    let mut config = match config {
        Ok(config) => config,
        // Only valid settings can explicitly opt out of confinement.
        Err(error) => return crate::sandbox::refuse_unconfined_commands(error),
    };
    if let Err(error) = config.settings.validate_network_configuration() {
        return crate::sandbox::refuse_unconfined_commands(error);
    }
    if !config.settings.enabled {
        if let Err(error) = config
            .settings
            .validate_settings_location(&config.settings_file, &config.workspace_root)
        {
            return crate::sandbox::refuse_unconfined_commands(error);
        }
        return Arc::new(LocalToolCommandExecutor::default());
    }
    config.settings.mode = sandbox_mode;
    match SandboxCommandExecutor::with_config(config) {
        Ok(executor) => Arc::new(executor),
        Err(error) => crate::sandbox::refuse_unconfined_commands(error),
    }
}

fn update_command_confinement(
    permission: &mut SessionPermissions,
    executor: &dyn ToolCommandExecutor,
) {
    permission.sandbox_active = executor.confinement().is_sandboxed();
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

/// Replace a command executor so it matches the session's effective sandbox.
///
/// Existing processes are terminated before the executor is swapped, and the
/// returned mode records what the new executor was built for.
pub(crate) fn rebuild_command_executor_for_session(
    tool_dir: &Path,
    host_task_checkout: Option<&Path>,
    workspace_trusted: bool,
    command_executor: &mut Arc<dyn ToolCommandExecutor>,
    permission: &mut SessionPermissions,
) -> SandboxMode {
    let sandbox_mode = permission.effective_sandbox_mode();
    // A permission change updates the executor's mode in place, so commands already
    // running keep the confinement they started with instead of being killed.
    if !command_executor.set_sandbox_mode(sandbox_mode) {
        let executor = build_command_executor(
            host_task_checkout.unwrap_or(tool_dir),
            sandbox_mode,
            workspace_trusted,
        );
        // A plan-mode transition or a change between restricted modes must not
        // silently turn a refusal into unconfined execution.
        if !would_drop_sandbox_refusal(command_executor.as_ref(), executor.as_ref(), sandbox_mode) {
            command_executor.reset_sessions();
            *command_executor = executor;
        }
    }
    update_command_confinement(permission, command_executor.as_ref());
    sandbox_mode
}

pub(crate) struct SessionToolRuntime {
    pub(crate) workspace: ToolWorkspace,
    pub(crate) command_executor: Arc<dyn ToolCommandExecutor>,
    pub(crate) permissions: SessionPermissions,
}

impl SessionToolRuntime {
    pub(crate) fn new(
        tool_dir: &Path,
        host_task_checkout: Option<&Path>,
        axes: crate::permissions::PermissionAxes,
        workspace_trusted: bool,
    ) -> Result<Self> {
        let workspace =
            ToolWorkspace::local_for_session(tool_dir, workspace_trusted, host_task_checkout)?;
        let rules = if workspace_trusted {
            PermissionRules::load_project(tool_dir)?
        } else {
            PermissionRules::load_user()?
        };
        let command_executor = build_command_executor(
            host_task_checkout.unwrap_or(tool_dir),
            axes.sandbox_mode,
            workspace_trusted,
        );
        let mut permissions = SessionPermissions::from_axes(axes, rules, false);
        update_command_confinement(&mut permissions, command_executor.as_ref());
        permissions.host_task_checkout = host_task_checkout.map(Path::to_path_buf);
        let access = permissions.tool_file_access();
        workspace.set_file_access(access.read_outside, access.write_outside);
        Ok(Self {
            workspace,
            command_executor,
            permissions,
        })
    }
}

impl AgentSession {
    /// Construct a new in-memory conversation using explicit credentials and settings.
    pub fn new(config: impl Into<SessionStartConfig>) -> Result<Self> {
        let SessionStartConfig {
            runtime: mut config,
            defaults,
            host_task_checkout,
        } = config.into();
        let configured_reasoning = config.request_options.reasoning;
        let thinking_selection = normalized_thinking_selection(
            config.thinking_selection,
            model_record_for_identity(config.provider.id(), &config.model)?.as_ref(),
        );
        apply_thinking_selection(
            &mut config.request_options,
            thinking_selection,
            configured_reasoning,
        );
        let tool_dir = config.tool_dir.canonicalize().with_context(|| {
            format!(
                "tool directory does not exist: {}",
                config.tool_dir.display()
            )
        })?;
        let host_task_checkout = host_task_checkout
            .map(|checkout| {
                checkout
                    .canonicalize()
                    .context("resolve Host task checkout")
            })
            .transpose()?;
        if let Some(checkout) = &host_task_checkout {
            anyhow::ensure!(
                tool_dir.starts_with(checkout),
                "working directory must be within the Host task checkout"
            );
        }
        let SessionToolRuntime {
            workspace: tool_workspace,
            command_executor,
            permissions: permission,
        } = SessionToolRuntime::new(
            &tool_dir,
            host_task_checkout.as_deref(),
            permission_axes_for_config(&config),
            config.workspace_trusted,
        )?;
        let legacy_permission_mode = crate::tools::permission_mode_for(&permission);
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
        let subagent_catalog = match crate::subagents::discover_agents_with_extras(
            &subagent_config.agent_user_dir,
            &subagent_config.agent_project_dir,
            AgentScope::Both,
            &subagent_config.plugin_subagent_paths,
        ) {
            Ok(definitions) => available_subagents_prompt(&definitions),
            Err(error) => {
                eprintln!("vanora: could not list subagents for the system prompt: {error:#}");
                String::new()
            }
        };
        subagent_config.system_prompt = system_prompt.clone();
        subagent_config.codemode_mode = defaults.codemode_mode;
        subagent_config.codemode_inline_budget = defaults.codemode_inline_budget;
        let provider = subagent_config.provider_client(None)?;
        let credential_type = session_credential_type(
            config.provider.id(),
            config.api_key_override.is_some(),
            None,
        )?;
        let read_snapshot = Arc::new(Mutex::new(empty_session_snapshot(session_metadata(
            &provider, defaults, None, &tool_dir,
        ))));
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
        let computer_use = crate::ComputerUseControl::default();
        // The session joins no team until it is asked to; its registration carries its workspace
        // and its name.
        subagent_config.team = crate::team::TeamMembership::new(
            crate::team::base_dir(&config.agent_user_dir),
            tool_dir.clone(),
            SessionNameHandle {
                state: Arc::clone(&session_name),
                read_snapshot: Arc::clone(&read_snapshot),
            },
            queue.clone(),
            Some(computer_use.clone()),
        );
        let multi_user = Arc::new(crate::multi_user::MultiUserContext::new());
        let redactor = Arc::new(crate::privacy::SecretRedactor::with_host_env_secrets());
        if let Some(api_key) = config.api_key_override.as_ref() {
            redactor.register_secret(api_key.as_str());
        }
        let session = Self {
            provider,
            credential_type,
            tool_dir,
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
            command_executor_sandbox_mode: permission.effective_sandbox_mode(),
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
            initial_permission_axes: permission.axes,
            live_permissions: None,
            permission,
            tool_execution_mode: config.tool_execution_mode,
            interaction: None,
            goal: GoalState::default(),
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
            request_options: config.request_options,
            configured_reasoning,
            thinking_selection,
            scoped_models: config.scoped_models,
            auto_compaction_enabled: defaults.auto_compaction_enabled,
            auto_retry_enabled: defaults.auto_retry_enabled,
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
            pending_switch: PendingSwitchHandle::default(),
            mcp,
            plugins: Arc::clone(&plugins),
            plugins_started: false,
            plugin_auto_turns: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            settings: None,
            workspace_resource_options: None,
            multi_user,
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
    pub fn computer_use_control(&self) -> crate::ComputerUseControl {
        self.computer_use.clone()
    }

    /// Cloneable team membership handle used to inspect team state and resolve peers.
    pub fn team_membership(&self) -> crate::team::TeamMembership {
        self.subagent_config.team.clone()
    }

    /// Enable a managed browser for the local TUI session that owns this handle.
    pub fn enable_browser_control(&mut self) -> crate::BrowserControl {
        let control = self
            .browser
            .get_or_insert_with(|| crate::browser::BrowserOwner(crate::BrowserControl::default()))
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
        if let Ok(definitions) = crate::subagents::discover_agents_with_extras(
            &self.subagent_config.agent_user_dir,
            &self.subagent_config.agent_project_dir,
            AgentScope::Both,
            &self.subagent_config.plugin_subagent_paths,
        ) {
            self.subagent_catalog = available_subagents_prompt(&definitions);
        }
        self.plugins = plugins;
        self.plugins_started = false;
        self.invalidate_context_usage();
    }

    /// Install settings used by plugin `ctx.settings.get` and subagent roles.
    pub fn set_settings(&mut self, settings: Arc<VanoraSettings>) {
        self.subagent_config.subagent_models = settings.subagents.clone();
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
    pub fn set_action_review_mode(&mut self, mode: crate::ActionReviewMode) {
        let mut settings = self.permission.action_review.settings();
        settings.mode = mode;
        self.permission.action_review.configure(settings);
        self.invalidate_context_usage();
    }

    /// Return recent necessity reviews in reverse completion order.
    pub fn recent_action_reviews(&self) -> Vec<crate::ActionReviewRecord> {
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

    pub(crate) fn compact_tool_catalog(&self) -> bool {
        self.settings
            .as_ref()
            .is_none_or(|settings| !settings.full_tool_catalog)
    }

    pub(super) fn model_tool_specs(&self) -> Result<Vec<model::ToolSpec>> {
        let mut catalog = agent::ModelToolCatalog::new(
            &self.mcp,
            Some(self.plugins.as_ref()),
            self.tool_allowlist.as_ref(),
            self.subagent_config.codemode_mode,
            self.session_search_enabled && self.persistence.is_some(),
            self.compact_tool_catalog(),
        )?;
        catalog.restrict_to_workspace(&self.tool_workspace);
        if !self.permission.action_review.enabled() {
            catalog.remove(crate::action_review::TOOL_NAME);
        }
        if !self.permission.web_search.enabled() {
            catalog.disable_web_search();
        }
        Ok(catalog.visible(
            &self.messages,
            &self.mcp,
            self.subagent_config.codemode_inline_budget,
            self.permission.plan.is_active(),
            self.goal.active().is_some(),
            |id| self.command_executor.session_available(id),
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
        let thinking = match self.thinking_selection {
            ThinkingSelection::Unspecified => None,
            ThinkingSelection::Off => Some("off".to_owned()),
            ThinkingSelection::Level(level) => Some(format!("{level:?}").to_lowercase()),
        };
        let image_resize = self.image_resize_options().cloned();
        let messages = self
            .messages
            .iter()
            .filter_map(|message| serde_json::to_value(message).ok())
            .collect::<Vec<_>>();

        let sample_provider = self.provider.clone();
        let sample_base_options = self.provider.side_request_options(&self.request_options);
        let sample_cancel = cancellation.clone();
        let llm_sampler: plugins::SamplingCallback = Arc::new(move |req| {
            let provider = sample_provider.clone();
            let mut options = sample_base_options.clone();
            let cancel = sample_cancel.clone();
            Box::pin(async move {
                options.session_id = None;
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
        let subagent_perm = crate::tools::ChildPermission::inherit(&self.permission);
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
            let perm = subagent_perm.clone();
            let interaction = subagent_interaction.clone();
            let allowed = subagent_allowed.clone();
            let cfg = subagent_cfg.clone();
            let bg = subagent_bg.clone();
            let queue = subagent_queue.clone();
            let cancel = subagent_cancel.clone();
            Box::pin(async move {
                let normalized_input = if req.get("tasks").is_some() || req.get("task").is_some() {
                    let mut obj = req.as_object().cloned().unwrap_or_default();
                    obj.entry("background".to_owned())
                        .or_insert(Value::Bool(false));
                    Value::Object(obj)
                } else {
                    let agent_name = req
                        .get("agent")
                        .or_else(|| req.get("role"))
                        .and_then(Value::as_str)
                        .unwrap_or("explorer");
                    let prompt_str =
                        req.get("prompt").and_then(Value::as_str).ok_or_else(|| {
                            plugins::PluginError::new(
                                plugins::PluginErrorCode::InvalidParams,
                                "spawn-subagent request must include 'prompt' or 'task'",
                            )
                        })?;
                    serde_json::json!({
                        "agent": agent_name,
                        "task": prompt_str,
                        "background": false,
                        "agentScope": "both",
                    })
                };
                let call = model::ToolCall {
                    id: "plugin-subagent".to_owned(),
                    name: "agent".to_owned(),
                    input: normalized_input,
                    arguments_error: None,
                };
                let (result, _) = crate::tools::execute_subagent_nested(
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
            session_messages: Arc::new(Mutex::new(messages)),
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
        let session_id = self
            .persistence
            .as_ref()
            .map(|persistence| persistence.id.to_string())
            .unwrap_or_else(|| {
                self.read_snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .id
                    .to_string()
            });
        self.request_options.session_id = Some(session_id.clone());
        self.subagent_config.request_options.session_id = Some(session_id);
    }

    pub(crate) fn apply_thinking_selection(&mut self, selection: ThinkingSelection) {
        self.thinking_selection = selection;
        apply_thinking_selection(
            &mut self.request_options,
            selection,
            self.configured_reasoning,
        );
        self.subagent_config.request_options.reasoning = self.request_options.reasoning;
    }

    pub(crate) fn persist_current_thinking_selection(&self) -> Result<()> {
        let Some(data) = thinking_selection_entry(self.thinking_selection) else {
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
        self.thinking_selection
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

    pub(crate) fn image_resize_options(&self) -> Option<&crate::ModelImageResizeOptions> {
        if self.auto_resize_images() {
            self.provider.model_image_resize()
        } else {
            None
        }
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
        };
        self.persist_agent_settings(settings)?;
        self.auto_retry_enabled = enabled;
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
        crate::provider::request::apply_install_telemetry_attribution(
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
            self.pending_switch.request_thinking(selection);
            return Ok(());
        }

        self.pending_switch.clear_thinking();
        let selection =
            normalized_thinking_selection(selection, self.current_model_record()?.as_ref());
        if self.thinking_selection == selection {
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
        let tool_specs = self.model_tool_specs().ok()?;
        let system_prompt =
            agent::model_system_prompt(&self.system_prompt_with_skills(), &tool_specs);
        let tokens =
            provider::estimate::estimate_context_tokens(&context, &system_prompt, &tool_specs);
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
        crate::persistence::persist_pending_snapshot(
            &persistence.store,
            &persistence.persisted,
            &self.read_snapshot,
        )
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
        let tools = self.model_tool_specs()?;
        let base = agent::model_system_prompt(&base, &tools);
        let mut system_prompt = active_system_prompt(&base, &self.permission);
        if let Some(goal) = self.goal.active() {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(&crate::goal::goal_context(goal));
        }
        let reader = self
            .session_read_handle()
            .context("the session has no reader for its conversation")?;
        Ok(SideQuestionSource {
            provider: self.provider.clone(),
            system_prompt,
            tools,
            request_options: self.request_options.clone(),
            reader,
        })
    }

    /// What an automatic title is asked for with, while the session wants one: it has no name,
    /// and the reader has not sent a message yet, so the one about to be sent is the first.
    pub fn session_title_source(&self) -> Option<crate::SessionTitleSource> {
        if self.session_name().is_some()
            || self.messages.iter().any(|message| {
                matches!(
                    message,
                    crate::model::Message::User(_)
                        | crate::model::Message::UserAt { .. }
                        | crate::model::Message::UserWithImages { .. }
                )
            })
        {
            return None;
        }
        let name = self.session_name_control_handle();
        Some(crate::SessionTitleSource {
            provider: self.provider.clone(),
            request_options: self.request_options.clone(),
            session_id: name.session_id(),
            persistence: self.persistence.clone(),
            name,
        })
    }

    /// Records the tokens an automatic title took beside the conversation, so they count toward
    /// the session's usage and spend. No request sends it to the model.
    pub fn record_session_title(&mut self, title: &crate::SessionTitle) -> Result<()> {
        append_session_entry(
            self.persistence.as_ref(),
            &self.read_snapshot,
            crate::session_read::MODEL_USAGE_ENTRY_KIND,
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
            crate::session_read::MODEL_USAGE_ENTRY_KIND,
            serde_json::json!({
                "provider": answer.provider,
                "modelId": answer.model,
                "reason": crate::side_question::SIDE_QUESTION_USAGE_REASON,
                "usage": answer.usage,
                "question": answer.question,
                "answer": answer.text,
            }),
        )?;
        Ok(())
    }

    /// The side questions this session recorded on its active branch, oldest first.
    pub fn side_question_history(&self) -> Vec<SideQuestionRecord> {
        let snapshot = match &self.persistence {
            Some(persistence) => persistence.snapshot(&self.read_snapshot).ok(),
            None => None,
        }
        .unwrap_or_else(|| {
            self.read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });
        crate::side_question::side_question_history(&snapshot)
    }

    /// Session statistics with the current context estimate attached.
    pub fn session_stats(&self) -> SessionStatsSnapshot {
        let (snapshot, session_id) = match &self.persistence {
            Some(persistence) => (
                persistence
                    .snapshot(&self.read_snapshot)
                    .unwrap_or_else(|_| {
                        self.read_snapshot
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone()
                    }),
                Some(persistence.id),
            ),
            None => (
                self.read_snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
                None,
            ),
        };
        let mut stats = compute_session_stats(&snapshot, session_id);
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
    ) -> Result<vanora_protocol::EntryLabelResult> {
        let snapshot = match &self.persistence {
            Some(persistence) => persistence.snapshot(&self.read_snapshot)?,
            None => self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        };
        if !snapshot
            .active_branch()?
            .iter()
            .any(|entry| entry.id == target)
        {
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
        if let Some(persistence) = &self.persistence
            && persistence.is_persisted()
        {
            *self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                persistence.store.load(persistence.id)?;
        }
        Ok(vanora_protocol::EntryLabelResult {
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
    pub fn multi_user_context(&self) -> Arc<crate::multi_user::MultiUserContext> {
        Arc::clone(&self.multi_user)
    }

    /// Shared output redactor used to scrub host secrets in multi-user mode.
    pub fn secret_redactor(&self) -> Arc<crate::privacy::SecretRedactor> {
        Arc::clone(&self.redactor)
    }

    /// Register a literal host secret (for example a server bearer token or
    /// grant secret) so multi-user output scrubbing always redacts it.
    pub fn register_redacted_secret(&self, secret: impl AsRef<str>) {
        self.redactor.register_secret(secret.as_ref());
    }

    /// Propagate the current multi-user privacy enforcement flag to permissions,
    /// tool filesystem, and command executor.
    pub(crate) fn sync_multi_user_privacy(&mut self) {
        let enforced = self.multi_user.is_privacy_enforced();
        self.permission.multi_user_privacy = enforced;
        self.tool_workspace.set_privacy_filter(enforced);
        self.command_executor.set_strip_sensitive_env(enforced);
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
    }

    /// Detach the interaction frontend. Any subsequent user or permission
    /// request fails closed.
    pub fn clear_interaction_client(&mut self) {
        self.interaction = None;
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
    pub fn set_editor_buffers(&mut self, editor: Arc<dyn crate::EditorBuffers>) {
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
        let stored = {
            let snapshot = self
                .read_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::session_additional_workspace_directories(&snapshot)?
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
        self.tool_allowlist = Some(crate::tools::normalize_shell_tool_names(tools));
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
            tools.insert(crate::computer_use::TOOL_NAME.to_owned());
        } else {
            tools.remove(crate::computer_use::TOOL_NAME);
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

    /// Give a local session's model read-only access to saved history in its
    /// working directory. Hosted or shared runtimes should leave this disabled.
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
        self.command_executor_sandbox_mode = self.permission.effective_sandbox_mode();
        update_command_confinement(&mut self.permission, self.command_executor.as_ref());
    }

    /// Rebuild the command executor for the session's effective sandbox mode.
    pub(crate) fn rebuild_command_executor(&mut self) {
        self.command_executor_sandbox_mode = rebuild_command_executor_for_session(
            &self.tool_dir,
            self.host_task_checkout.as_deref(),
            self.workspace_trusted,
            &mut self.command_executor,
            &mut self.permission,
        );
        *self
            .command_executor_handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Arc::clone(&self.command_executor);
        self.sync_multi_user_privacy();
    }

    /// Retry a sandbox that could not start. Adopt a working sandbox or an
    /// updated refusal, never an unconfined executor. Replacing the executor
    /// revokes session approvals.
    pub(crate) async fn adopt_available_sandbox(&mut self) {
        if !self.command_executor.awaits_sandbox() {
            return;
        }
        let mode = self.permission.effective_sandbox_mode();
        if mode == SandboxMode::DangerFullAccess {
            return;
        }
        // Opening the sandbox talks to the broker synchronously, and a broker
        // that is starting or stuck must not hold a runtime worker thread.
        let directory = self
            .host_task_checkout
            .clone()
            .unwrap_or_else(|| self.tool_dir.clone());
        let workspace_trusted = self.workspace_trusted;
        let Ok(executor) = tokio::task::spawn_blocking(move || {
            build_command_executor(&directory, mode, workspace_trusted)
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

    /// Rebuild the executor only when the effective sandbox mode changed.
    pub(crate) fn sync_command_executor(&mut self) {
        self.sync_browser_permissions();
        if self.command_executor_sandbox_mode != self.permission.effective_sandbox_mode() {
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
    pub fn sandbox_mode(&self) -> crate::permissions::SandboxMode {
        self.permission.effective_sandbox_mode()
    }

    /// Whether the current tool command executor enforces a sandbox.
    pub fn sandbox_active(&self) -> bool {
        self.command_executor.confinement().is_sandboxed()
    }

    /// The approval policy chosen for this session.
    pub fn approval_policy(&self) -> crate::permissions::ApprovalPolicy {
        self.permission.axes.approval
    }

    /// Whether calls that leave the confinement go to automatic review.
    pub fn auto_review(&self) -> bool {
        self.permission.axes.auto_review
    }

    /// The axes in force, with plan mode already applied.
    pub fn permission_axes(&self) -> crate::permissions::PermissionAxes {
        self.permission.effective_axes()
    }

    /// Share live permission controls for the duration of the next operation.
    pub fn begin_live_permissions(&mut self) -> SessionPermissionControl {
        debug_assert!(self.live_permissions.is_none());
        let control = SessionPermissionControl {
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
            self.permission_mode = crate::tools::permission_mode_for(&self.permission);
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
    pub fn set_permission_axes(&mut self, axes: crate::permissions::PermissionAxes) -> Result<()> {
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
        self.permission_mode = crate::tools::permission_mode_for(&self.permission);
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
    /// `/plan` enters read-only planning; `/plan off` leaves it. The
    /// `exit_plan_mode` tool is the only path that presents a plan for
    /// approval, so this method never silently adopts a plan.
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
        let previous_axes = self.permission.axes;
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
            "set" | "update" => {
                if !self.permission.plan.is_active() {
                    bail!("plan mode is not active; run /plan on first");
                }
                let plan = plan_text.context("plan text must not be empty")?;
                self.permission.plan.set_plan(plan);
            }
            "status" | "" => {}
            other => bail!("unknown plan action {other:?}; expected on, off, set, or status"),
        }
        self.permission_mode = crate::tools::permission_mode_for(&self.permission);
        if self.permission.plan != previous_plan
            && let Err(error) = append_session_entry(
                self.persistence.as_ref(),
                &self.read_snapshot,
                "plan_state",
                serde_json::to_value(&self.permission.plan)?,
            )
        {
            self.permission.plan = previous_plan;
            self.permission.set_axes(previous_axes);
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
            .map(crate::goal_files::GoalFiles::new);
        self.goal
            .apply_user_action(input, files.as_ref(), &mut |state| {
                append_session_entry_with_trigger(
                    self.persistence.as_ref(),
                    &self.read_snapshot,
                    "goal_state",
                    serde_json::to_value(state)?,
                    true,
                )?;
                Ok(())
            })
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
    pub fn subagent_control(&self) -> crate::subagent_runtime::SubagentControl {
        let snapshot = Arc::clone(&self.read_snapshot);
        let team = Some(crate::subagent_runtime::TeamAccess {
            membership: self.subagent_config.team.clone(),
            store: self
                .persistence
                .as_ref()
                .map(|persistence| persistence.store.clone()),
        });
        crate::subagent_runtime::SubagentControl::new(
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

    /// Return the session's current subagent runs, including live and finished
    /// delegate and batch runs.
    pub fn subagent_runs(&self) -> Vec<crate::subagent_runtime::BackgroundSubagentSnapshot> {
        self.background_subagents.runs()
    }

    /// Subscribe to run-level subagent updates for a fleet or sidebar view.
    pub fn subscribe_subagent_runs(
        &self,
    ) -> tokio::sync::watch::Receiver<Vec<crate::subagent_runtime::BackgroundSubagentSnapshot>>
    {
        self.background_subagents.subscribe()
    }

    /// The other members of the team this session joined; none while it joined no team.
    pub fn team_sessions(&self) -> Vec<crate::team::TeamSession> {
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
        crate::team::send(&root, &session_id, target, message, mode)
    }

    /// The shared task board of this session's team; empty while it joined no team.
    pub fn team_tasks(&self) -> Vec<crate::team::TeamTask> {
        self.team_snapshot().tasks
    }

    /// Read the team view for the connected Core host: the team this session joined, its other
    /// members and its board.
    pub fn team_snapshot(&self) -> crate::team::TeamSnapshot {
        self.session_id()
            .and_then(|id| crate::team::snapshot(&self.subagent_config.team, &id.to_string()).ok())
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
    pub fn workflow_runs(&self) -> Vec<crate::workflow::WorkflowRunSnapshot> {
        crate::workflow::workflow_runs(&self.workflows)
    }

    /// Request cancellation of an active workflow run in this session.
    pub fn stop_workflow(&self, run_id: &str) -> Result<bool> {
        self.workflows.handle().stop(run_id)
    }

    /// Return read-only snapshots of background shell processes started in this session.
    pub fn background_processes(&self) -> Vec<vanora_protocol::BackgroundProcessSnapshot> {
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
        let subagent_catalog = match crate::subagents::discover_agents_with_extras(
            &self.subagent_config.agent_user_dir,
            &self.subagent_config.agent_project_dir,
            AgentScope::Both,
            &self.subagent_config.plugin_subagent_paths,
        ) {
            Ok(definitions) => available_subagents_prompt(&definitions),
            Err(error) => {
                eprintln!("vanora: could not list subagents for the system prompt: {error:#}");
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
mod sandbox_startup_tests {
    use super::*;
    use crate::permissions::{Boundary, DecisionAction, PermissionCall, PermissionPreset, decide};
    use crate::tool_command::{
        CommandConfinement, SandboxPermissions, ToolCommandFuture, ToolCommandOutput,
        ToolCommandRequest, ToolCommandSessionStart,
    };
    use crate::tool_fs::ToolPath;

    fn config_from_json(json: &str, workspace: &Path) -> anyhow::Result<SandboxExecutorConfig> {
        Ok(SandboxExecutorConfig {
            workspace_root: workspace.to_path_buf(),
            settings: serde_json::from_str(json).context("invalid sandbox settings")?,
            settings_file: workspace.join("sandbox.json"),
            runner: None,
            git_safe_directories: Vec::new(),
        })
    }

    fn config_from_file(workspace: &Path, path: &Path) -> anyhow::Result<SandboxExecutorConfig> {
        let mut config = config_from_json(&std::fs::read_to_string(path)?, workspace)?;
        config.settings_file = path.to_owned();
        Ok(config)
    }

    #[tokio::test]
    async fn invalid_settings_or_failed_sandbox_startup_refuse_commands() {
        let workspace = tempfile::tempdir().unwrap();
        // Force startup failures without depending on the installed runtime.
        let invalid_root = Path::new("relative");
        let invalid_root_error = "sandbox workspace must be an absolute path";
        #[cfg(target_os = "linux")]
        let missing_runner = config_from_json("{}", workspace.path()).map(|mut config| {
            config.runner = Some(workspace.path().join("missing-sandbox-runner"));
            config
        });
        for (config, cause) in [
            (
                config_from_json(r#"{"network":null}"#, workspace.path()),
                "invalid sandbox settings",
            ),
            (
                config_from_json(
                    r#"{"enabled":false,"network":{"mode":"proxy-only"}}"#,
                    workspace.path(),
                ),
                "conflicts with a restricted `network.mode`",
            ),
            (config_from_json("{}", invalid_root), invalid_root_error),
            (
                config_from_json(r#"{"network":{"mode":"offline"}}"#, invalid_root),
                invalid_root_error,
            ),
            (
                config_from_json(r#"{"network":{"mode":"unrestricted"}}"#, invalid_root),
                invalid_root_error,
            ),
            #[cfg(target_os = "linux")]
            (missing_runner, "sandbox runner"),
        ] {
            let executor = command_executor_from_config(config, SandboxMode::WorkspaceWrite);
            assert!(executor.awaits_sandbox());
            let reason = executor.sandbox_refusal().expect("blocked executor");
            assert!(reason.contains("refusing unconfined commands"), "{reason}");
            assert!(reason.contains(cause), "{reason}");
            let working_directory = ToolPath::new(workspace.path().to_string_lossy().into_owned());
            let command = "echo should-not-run > sentinel";
            for sandbox_permissions in [
                SandboxPermissions::UseDefault,
                SandboxPermissions::RequireEscalated,
            ] {
                let execute_error = executor
                    .execute(ToolCommandRequest {
                        command: command.into(),
                        working_directory: working_directory.clone(),
                        timeout: None,
                        sandbox_permissions,
                    })
                    .await
                    .expect_err("a failed sandbox must not run commands");
                let start_error = executor
                    .start_session(ToolCommandSessionStart {
                        command: command.into(),
                        working_directory: working_directory.clone(),
                        initial_wait: std::time::Duration::ZERO,
                        timeout: None,
                        tty: false,
                        sandbox_permissions,
                    })
                    .await
                    .expect_err("a failed sandbox must not start a command session");
                assert_eq!(execute_error.to_string(), reason);
                assert_eq!(start_error.to_string(), reason);
                assert!(!workspace.path().join("sentinel").exists());
            }
        }
    }

    fn private_settings_fixture() -> anyhow::Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(dir)
    }

    #[tokio::test]
    async fn explicitly_disabled_sandbox_runs_local_commands() {
        let dir = private_settings_fixture().unwrap();
        let settings_file = dir.path().join("sandbox.json");
        let workspace = dir.path().join("workspace");
        std::fs::write(&settings_file, r#"{"enabled":false}"#).unwrap();
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&settings_file, std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
        std::fs::create_dir(&workspace).unwrap();
        let executor = command_executor_from_config(
            config_from_file(&workspace, &settings_file),
            SandboxMode::WorkspaceWrite,
        );
        assert_eq!(executor.confinement(), CommandConfinement::Unconfined);
        assert!(executor.sandbox_refusal().is_none());
        assert!(executor.take_sandbox_notice().is_none());
        assert!(!executor.awaits_sandbox());
        let output = executor
            .execute(ToolCommandRequest {
                command: "echo local".into(),
                working_directory: ToolPath::new(workspace.to_string_lossy().into_owned()),
                timeout: None,
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await
            .unwrap();
        assert_eq!(output.exit_code, Some(0));
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "local");
    }

    #[cfg(target_os = "linux")]
    fn assert_refused_settings(workspace: &Path, path: &Path, cause: &str) {
        let config = config_from_file(workspace, path).expect("parse the requested opt-out");
        assert!(!config.settings.enabled);
        let executor = command_executor_from_config(Ok(config), SandboxMode::WorkspaceWrite);
        let refusal = executor.sandbox_refusal().expect("must not opt out");
        assert!(
            refusal.contains("cannot trust the sandbox opt-out"),
            "{refusal}"
        );
        assert!(refusal.contains(cause), "{refusal}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_opt_out_refuses_workspace_settings_and_aliases() -> anyhow::Result<()> {
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = private_settings_fixture()?;
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace)?;
        let workspace_file = workspace.join("sandbox.json");
        fs::write(&workspace_file, r#"{"enabled":false}"#)?;
        let alias = dir.path().join("aliased-workspace");
        symlink(&workspace, &alias)?;
        for root in [&workspace, &alias] {
            assert_refused_settings(root, &workspace_file, "outside the workspace");
        }
        assert_refused_settings(
            &workspace,
            &alias.join("sandbox.json"),
            "without following links",
        );

        let global_file = dir.path().join("sandbox.json");
        symlink(&workspace_file, &global_file)?;
        assert_refused_settings(&workspace, &global_file, "without following links");
        fs::remove_file(&global_file)?;
        fs::write(&global_file, r#"{"enabled":false}"#)?;
        fs::remove_file(&workspace_file)?;
        symlink(&global_file, &workspace_file)?;
        assert_refused_settings(&workspace, &workspace_file, "outside the workspace");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_opt_out_refuses_writable_or_hard_linked_settings() -> anyhow::Result<()> {
        use std::fs::{self, Permissions};
        use std::os::unix::fs::PermissionsExt;

        let dir = private_settings_fixture()?;
        let workspace = dir.path().join("workspace");
        let config_dir = dir.path().join("global");
        fs::create_dir(&workspace)?;
        fs::create_dir(&config_dir)?;
        fs::set_permissions(&config_dir, Permissions::from_mode(0o700))?;
        let settings_file = config_dir.join("sandbox.json");
        fs::write(&settings_file, r#"{"enabled":false}"#)?;
        fs::set_permissions(&settings_file, Permissions::from_mode(0o666))?;
        assert_refused_settings(&workspace, &settings_file, "group/other write access");

        fs::set_permissions(&settings_file, Permissions::from_mode(0o644))?;
        fs::set_permissions(&config_dir, Permissions::from_mode(0o777))?;
        assert_refused_settings(&workspace, &settings_file, "is not trusted");

        fs::set_permissions(&config_dir, Permissions::from_mode(0o755))?;
        fs::hard_link(&settings_file, workspace.join("alias.json"))?;
        assert_refused_settings(&workspace, &settings_file, "without other hard links");
        Ok(())
    }

    #[test]
    fn sandbox_retry_adopts_refusal_and_recovers_only_into_confinement() {
        struct RecoveredSandbox;
        impl ToolCommandExecutor for RecoveredSandbox {
            fn confinement(&self) -> CommandConfinement {
                CommandConfinement::Sandbox(SandboxMode::WorkspaceWrite)
            }

            fn execute(&self, _: ToolCommandRequest) -> ToolCommandFuture<'_, ToolCommandOutput> {
                unreachable!("only the sandbox's reported confinement is under test")
            }
        }

        let workspace = Path::new("relative"); // Make sandbox startup fail without a host probe.
        let mode = SandboxMode::WorkspaceWrite;
        let build = |json| command_executor_from_config(config_from_json(json, workspace), mode);
        let mut blocked = build("{}");
        let changed_refusal = build(r#"{"network":null}"#);
        let local = Arc::new(LocalToolCommandExecutor::default());
        assert!(should_adopt_sandbox_retry(
            blocked.as_ref(),
            changed_refusal.as_ref()
        ));
        assert!(!should_adopt_sandbox_retry(
            blocked.as_ref(),
            local.as_ref()
        ));
        assert!(!should_adopt_sandbox_retry(
            blocked.as_ref(),
            build("{}").as_ref()
        ));
        assert!(should_adopt_sandbox_retry(
            blocked.as_ref(),
            &RecoveredSandbox
        ));
        assert!(would_drop_sandbox_refusal(
            blocked.as_ref(),
            local.as_ref(),
            SandboxMode::ReadOnly,
        ));

        let mut permission = SessionPermissions::new(
            PermissionPreset::ApproveForMe,
            PermissionRules::empty(),
            false,
        );
        update_command_confinement(&mut permission, blocked.as_ref());
        let prompt = active_system_prompt("base", &permission);
        assert!(prompt.contains("Shell commands are refused"), "{prompt}");
        assert!(!prompt.contains("Run the command directly"), "{prompt}");
        for (input, boundary) in [
            (
                serde_json::json!({"command":"echo test"}),
                Boundary::SandboxUnavailable,
            ),
            (
                serde_json::json!({"command":"echo test","sandboxPermissions":"require_escalated","justification":"test"}),
                Boundary::OutsideSandbox,
            ),
        ] {
            let decision = decide(
                &PermissionCall::new("bash", &input),
                &permission.context(boundary),
            );
            assert_eq!(decision.action, DecisionAction::Deny);
            assert_eq!(Some(decision.reason.as_str()), blocked.sandbox_refusal());
        }

        permission.set_axes(PermissionPreset::FullAccess.axes());
        assert_eq!(
            rebuild_command_executor_for_session(
                workspace,
                None,
                false,
                &mut blocked,
                &mut permission
            ),
            SandboxMode::DangerFullAccess,
        );
        assert_eq!(blocked.confinement(), CommandConfinement::Unconfined);
        assert!(permission.sandbox_refusal.is_none());
    }
}
