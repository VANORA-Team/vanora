//! Stdio MCP server frontend (`vanora --mode mcp`).
//!
//! Bridges [`crate::runtime::mcp_server`] to [`AgentSession`]: enforces the startup
//! sandbox and workspace-directory ceiling, maintains an in-process pool of live
//! sessions for fast multi-turn `vanora_reply` calls, and rehydrates saved
//! sessions from [`SessionStore`] with an exclusive writer lock when needed.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    env,
    future::Future,
    io::{self, Read},
    path::{Path, PathBuf},
    pin::Pin,
    process::ExitCode,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::runtime::{
    AgentEvent, AgentSession, McpConfig, McpServerConfig, PermissionMode, SessionId, SessionStore,
    ThinkingSelection,
    mcp_server::{
        DEFAULT_MAX_CONCURRENCY, MCP_SERVER_DEPTH_ENV, McpAgentBackend, McpCallContext,
        McpLogLevel, McpSessionMode, McpSessionOutcome, McpToolOutcome, VanoraReplyRequest,
        VanoraToolRequest, sandbox_exceeds_ceiling, serve_stdio,
    },
    permissions::{ApprovalPolicy, PermissionPreset, SandboxMode},
    session_working_directory,
    workspace_trust::WorkspaceTrustStore,
};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use tokio::{
    io::{AsyncWriteExt, BufReader},
    sync::Mutex as AsyncMutex,
};

use crate::cli::{
    Args, RunConfigMode, RuntimeArgs, assistant_message_text, build_run_config,
    headless_core::{HeadlessCore, HeadlessResources},
    headless_prompts::{PromptClient, RunEvents},
    load_workspace_settings, refresh_model_catalog_for_run_config, restore_session_model_selection,
    user_config_dir, workspace_resource_options,
};
use crate::runtime::{
    PromptTemplates, RunConfig, SessionDefaults, SkillCatalog, plugins::PluginManager,
};

const MAX_HOT_SESSIONS: usize = 16;

/// Nobody can answer a tool call's questions or approvals, so they fail closed,
/// and nothing follows a run the session would start by itself.
const TOOL_CALL_FRONTEND: crate::server::SessionFrontend = crate::server::SessionFrontend {
    interactive: false,
    background_input: false,
    sandbox_review: false,
};

const MCP_HEADLESS_INSTRUCTIONS: &str = "Running inside a non-interactive MCP tool call. Do not \
call the `ask` tool; when a requirement is ambiguous or blocked by permissions, state the \
question or blocker clearly in your final response so the caller can follow up via `vanora_reply`.";

pub(super) async fn run(args: Args) -> Result<ExitCode> {
    ensure!(
        args.runtime.session.is_none()
            && !args.continue_recent
            && args.name.is_none()
            && args.images.is_empty()
            && args.prompt.is_empty()
            && !args.print,
        "MCP clients send tool requests over stdin"
    );
    let raw_root = args.runtime.tool_dir();
    let root_dir = raw_root
        .canonicalize()
        .with_context(|| format!("working directory does not exist: {}", raw_root.display()))?;
    ensure!(
        root_dir.is_dir(),
        "working directory is not a directory: {}",
        root_dir.display()
    );
    let max_sandbox = resolve_ceiling_sandbox(&args.runtime)?;
    let user_dir = user_config_dir()?;
    let (settings, _) = load_workspace_settings(&root_dir, &user_dir)?;
    let store = settings
        .session_store()
        .context("locate the session store")?;

    let backend: Arc<dyn McpAgentBackend> = Arc::new(CliMcpBackend {
        runtime: args.runtime,
        root_dir,
        max_sandbox,
        store,
        nested_mcp_depth: env::var_os(MCP_SERVER_DEPTH_ENV).is_some_and(|value| !value.is_empty()),
        pool: Mutex::new(SessionPool::default()),
        core: AsyncMutex::new(None),
    });

    let stdin = spawn_stdin_reader();
    serve_stdio(backend, BufReader::new(stdin), tokio::io::stdout())
        .await
        .context("serve Model Context Protocol")?;
    Ok(ExitCode::SUCCESS)
}

/// Forward blocking stdin reads from a detached OS thread so dropping the Tokio
/// runtime on disconnect never blocks waiting for `tokio::io::stdin` workers.
fn spawn_stdin_reader() -> tokio::io::DuplexStream {
    let (mut writer, reader) = tokio::io::duplex(64 * 1024);
    let handle = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("vanora-mcp-stdin".into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut locked = stdin.lock();
            let mut buffer = [0_u8; 8 * 1024];
            loop {
                match locked.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        if handle.block_on(writer.write_all(&buffer[..count])).is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = handle.block_on(writer.shutdown());
        })
        .expect("spawn MCP stdin reader thread");
    reader
}

fn resolve_ceiling_sandbox(args: &RuntimeArgs) -> Result<SandboxMode> {
    if let Some(explicit) = args.sandbox_mode.as_deref() {
        return explicit.parse().map_err(|error| anyhow::anyhow!("{error}"));
    }
    if let Some(preset) = args.permission_preset.as_deref() {
        let preset: PermissionPreset =
            preset.parse().map_err(|error| anyhow::anyhow!("{error}"))?;
        return Ok(preset.sandbox_mode());
    }
    Ok(match args.permission_mode {
        PermissionMode::Allow => SandboxMode::DangerFullAccess,
        PermissionMode::Ask => SandboxMode::WorkspaceWrite,
        PermissionMode::ReadOnly => SandboxMode::ReadOnly,
    })
}

struct CliMcpBackend {
    runtime: RuntimeArgs,
    root_dir: PathBuf,
    max_sandbox: SandboxMode,
    store: SessionStore,
    nested_mcp_depth: bool,
    pool: Mutex<SessionPool>,
    /// The Core this server's conversations run in, started with the first.
    core: AsyncMutex<Option<Arc<HeadlessCore>>>,
}

#[derive(Default)]
struct SessionPool {
    sessions: HashMap<SessionId, Arc<LiveMcpSession>>,
    lru: VecDeque<SessionId>,
    rehydrating: HashSet<SessionId>,
}

impl SessionPool {
    fn touch(&mut self, id: SessionId) {
        self.lru.retain(|entry| *entry != id);
        self.lru.push_back(id);
    }

    /// Insert a busy session and return any evicted idle sessions for async cleanup.
    fn insert_busy(&mut self, session: Arc<LiveMcpSession>) -> Vec<Arc<LiveMcpSession>> {
        let id = session.id;
        self.sessions.insert(id, session);
        self.touch(id);
        let mut evicted = Vec::new();
        while self.sessions.len() > MAX_HOT_SESSIONS {
            let Some(pos) = self.lru.iter().position(|candidate| {
                *candidate != id
                    && self
                        .sessions
                        .get(candidate)
                        .is_some_and(|entry| entry.try_begin_close())
            }) else {
                break;
            };
            if let Some(victim_id) = self.lru.remove(pos)
                && let Some(victim) = self.sessions.remove(&victim_id)
            {
                evicted.push(victim);
            }
        }
        evicted
    }

    fn drain_all(&mut self) -> Vec<Arc<LiveMcpSession>> {
        self.lru.clear();
        self.rehydrating.clear();
        self.sessions.drain().map(|(_, session)| session).collect()
    }
}

struct LiveMcpSession {
    id: SessionId,
    cwd: PathBuf,
    busy: AtomicBool,
    closed: AtomicBool,
    client: AsyncMutex<Option<PromptClient>>,
    /// The Core the conversation runs in, and the ID it is addressed by there.
    core: Arc<HeadlessCore>,
    core_id: String,
}

impl LiveMcpSession {
    fn new_busy(id: SessionId, cwd: PathBuf, served: ServedConversation) -> Arc<Self> {
        Arc::new(Self {
            id,
            cwd,
            busy: AtomicBool::new(true),
            closed: AtomicBool::new(false),
            client: AsyncMutex::new(Some(served.client)),
            core: served.core,
            core_id: served.core_id,
        })
    }

    fn try_acquire_turn(self: &Arc<Self>) -> Option<TurnLease> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        if self.closed.load(Ordering::Acquire) {
            self.busy.store(false, Ordering::Release);
            return None;
        }
        Some(TurnLease(Arc::clone(self)))
    }

    fn try_begin_close(&self) -> bool {
        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.closed.store(true, Ordering::Release);
        true
    }

    /// End the conversation's run, if any, and release it: closing it in the
    /// Core shuts its plugins down and frees its session file.
    async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(client) = self.client.lock().await.take() {
            let _ = client.close().await;
            let _ = self.core.close(&self.core_id).await;
        }
    }
}

/// A conversation this server built, served in its Core.
struct ServedConversation {
    client: PromptClient,
    core: Arc<HeadlessCore>,
    core_id: String,
}

struct TurnLease(Arc<LiveMcpSession>);

impl Drop for TurnLease {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

struct RehydrateGuard<'a> {
    pool: &'a Mutex<SessionPool>,
    id: SessionId,
}

impl Drop for RehydrateGuard<'_> {
    fn drop(&mut self) {
        self.pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rehydrating
            .remove(&self.id);
    }
}

impl McpAgentBackend for CliMcpBackend {
    fn max_sandbox_mode(&self) -> SandboxMode {
        self.max_sandbox
    }

    fn max_concurrency(&self) -> usize {
        DEFAULT_MAX_CONCURRENCY
    }

    fn start_session(
        &self,
        request: VanoraToolRequest,
        context: McpCallContext,
    ) -> Pin<Box<dyn Future<Output = McpToolOutcome> + Send + '_>> {
        Box::pin(async move {
            if request.prompt.trim().is_empty() {
                return Err("`prompt` must not be empty".to_owned());
            }
            let cwd = resolve_session_cwd(&self.root_dir, request.cwd.as_deref())?;
            let sandbox = request.sandbox.unwrap_or(self.max_sandbox);
            if sandbox_exceeds_ceiling(sandbox, self.max_sandbox) {
                return Err(format!(
                    "requested sandbox `{sandbox}` exceeds this MCP server's `{}` ceiling",
                    self.max_sandbox
                ));
            }
            let mode = request.mode.unwrap_or_default();
            let opened = self
                .open_new_session(
                    cwd,
                    sandbox,
                    mode,
                    request.model.as_deref(),
                    request.developer_instructions.as_deref(),
                )
                .await
                .map_err(|error| format!("{error:#}"))?;
            let served = self
                .serve(opened.agent, opened.config)
                .await
                .map_err(|error| format!("{error:#}"))?;

            let (live, evicted) = {
                let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
                let live = LiveMcpSession::new_busy(opened.id, opened.cwd, served);
                let evicted = pool.insert_busy(Arc::clone(&live));
                (live, evicted)
            };
            let lease = TurnLease(Arc::clone(&live));
            for victim in evicted {
                tokio::spawn(async move { victim.close().await });
            }

            let result = execute_turn(&live, request.prompt, &context).await;
            drop(lease);
            result
        })
    }

    fn reply_session(
        &self,
        request: VanoraReplyRequest,
        context: McpCallContext,
    ) -> Pin<Box<dyn Future<Output = McpToolOutcome> + Send + '_>> {
        Box::pin(async move {
            if request.prompt.trim().is_empty() {
                return Err("`prompt` must not be empty".to_owned());
            }
            let id: SessionId = request
                .session_id
                .trim()
                .parse()
                .map_err(|_| format!("invalid sessionId {:?}", request.session_id))?;

            enum Lookup {
                Hot(TurnLease),
                Busy,
                Cold,
            }

            let lookup = {
                let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(existing) = pool.sessions.get(&id).cloned() {
                    match existing.try_acquire_turn() {
                        Some(lease) => {
                            pool.touch(id);
                            Lookup::Hot(lease)
                        }
                        None => Lookup::Busy,
                    }
                } else if !pool.rehydrating.insert(id) {
                    Lookup::Busy
                } else {
                    Lookup::Cold
                }
            };

            let lease = match lookup {
                Lookup::Hot(lease) => lease,
                Lookup::Busy => {
                    return Err(format!("session {id} is already running a turn"));
                }
                Lookup::Cold => {
                    let _rehydrating = RehydrateGuard {
                        pool: &self.pool,
                        id,
                    };
                    if self.runtime.no_session {
                        return Err(format!(
                            "session {id} was not found in this `--no-session` MCP server"
                        ));
                    }
                    let opened = self
                        .rehydrate_session(id)
                        .await
                        .map_err(|error| format!("{error:#}"))?;
                    let served = self
                        .serve(opened.agent, opened.config)
                        .await
                        .map_err(|error| format!("{error:#}"))?;
                    let (live, evicted) = {
                        let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
                        let live = LiveMcpSession::new_busy(opened.id, opened.cwd, served);
                        let evicted = pool.insert_busy(Arc::clone(&live));
                        (live, evicted)
                    };
                    for victim in evicted {
                        tokio::spawn(async move { victim.close().await });
                    }
                    TurnLease(live)
                }
            };

            execute_turn(&lease.0, request.prompt, &context).await
        })
    }

    fn shutdown(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let sessions = self
                .pool
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .drain_all();
            for session in sessions {
                session.close().await;
            }
            let core = self.core.lock().await.take();
            if let Some(core) = core.and_then(Arc::into_inner) {
                let _ = core.stop().await;
            }
        })
    }
}

struct OpenedMcpSession {
    id: SessionId,
    cwd: PathBuf,
    agent: AgentSession,
    /// The configuration the conversation was built with, which starts the
    /// server's Core when it is the first.
    config: RunConfig,
}

impl CliMcpBackend {
    /// Serve `agent` in this server's Core, starting the Core with the first
    /// conversation. Nobody can answer a tool call's questions or approvals,
    /// so they fail closed.
    async fn serve(&self, agent: AgentSession, config: RunConfig) -> Result<ServedConversation> {
        let mut core = self.core.lock().await;
        let (core, core_id) = match core.as_ref() {
            Some(core) => (Arc::clone(core), core.register(agent, TOOL_CALL_FRONTEND)?),
            None => {
                let resources = HeadlessResources {
                    store: self.store.clone(),
                    config,
                    templates: Arc::new(PromptTemplates::default()),
                    skills: Arc::new(SkillCatalog::default()),
                    plugins: Arc::new(PluginManager::empty()),
                    resource_options: workspace_resource_options(&self.runtime, user_config_dir()?),
                    session_defaults: SessionDefaults::default(),
                };
                let started =
                    Arc::new(HeadlessCore::start(resources, agent, TOOL_CALL_FRONTEND).await?);
                let id = started.session_id().to_owned();
                *core = Some(Arc::clone(&started));
                (started, id)
            }
        };
        let client = PromptClient::new(core.connect_to(&core_id).await?, None);
        Ok(ServedConversation {
            client,
            core,
            core_id,
        })
    }
    async fn open_new_session(
        &self,
        cwd: PathBuf,
        sandbox: SandboxMode,
        mode: McpSessionMode,
        model_override: Option<&str>,
        developer_instructions: Option<&str>,
    ) -> Result<OpenedMcpSession> {
        let user_dir = user_config_dir()?;
        let mut args = self.session_runtime_args(&cwd, Some(sandbox));
        if let Some(instructions) = developer_instructions
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            args.append_system_prompt.push(instructions.to_owned());
        }
        let trusted = self.workspace_trusted(&cwd, &user_dir)?;
        let options = workspace_resource_options(&args, user_dir.clone());
        let resources = if self.nested_mcp_depth {
            options.load_for_host_task(&cwd, trusted).await?
        } else {
            options.load_with_trust(&cwd, trusted).await?
        };
        let mut config = build_run_config(
            &args,
            &resources.settings,
            &user_dir,
            resources.trusted,
            RunConfigMode::Headless {
                load_mcp: !self.nested_mcp_depth,
            },
        )
        .await?;
        resources.configure(&mut config);
        sanitize_nested_mcp_config(&mut config.mcp, self.nested_mcp_depth);
        refresh_model_catalog_for_run_config(&config).await;

        let active_provider = config.provider.id().to_owned();
        let active_model = config.model.clone();
        let defaults = resources
            .settings
            .session_defaults_for_model(&active_provider, &active_model);
        let core_config = config.clone();
        let mut agent = if args.no_session {
            AgentSession::new(config.with_session_defaults(defaults))?
        } else {
            AgentSession::create(config.with_session_defaults(defaults), self.store.clone())?
        };
        resources.install(&mut agent);
        agent.hold_session_writer()?;
        agent.set_workspace_resource_options(options);
        agent.enable_session_search();

        if let Some(selector) = model_override
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            apply_model_override(&mut agent, &active_provider, &active_model, selector).await?;
        }
        if mode == McpSessionMode::Plan {
            agent.apply_plan_action(&json!({"action": "on"}))?;
        }

        let id = agent.session_id().unwrap_or_else(SessionId::new);
        Ok(OpenedMcpSession {
            id,
            cwd,
            agent,
            config: core_config,
        })
    }

    async fn rehydrate_session(&self, id: SessionId) -> Result<OpenedMcpSession> {
        let snapshot = self
            .store
            .load(id)
            .with_context(|| format!("load session {id}"))?;
        let recorded_cwd = session_working_directory(&snapshot);
        let cwd = resolve_session_cwd(&self.root_dir, recorded_cwd.as_deref())
            .map_err(|message| anyhow::anyhow!("{message}"))?;

        let user_dir = user_config_dir()?;
        let mut args = self.session_runtime_args(&cwd, None);
        args.session = Some(id.to_string());
        restore_session_model_selection(&mut args, &self.store, id)?;
        let trusted = self.workspace_trusted(&cwd, &user_dir)?;
        let options = workspace_resource_options(&args, user_dir.clone());
        let resources = if self.nested_mcp_depth {
            options.load_for_host_task(&cwd, trusted).await?
        } else {
            options.load_with_trust(&cwd, trusted).await?
        };
        let mut config = build_run_config(
            &args,
            &resources.settings,
            &user_dir,
            resources.trusted,
            RunConfigMode::Headless {
                load_mcp: !self.nested_mcp_depth,
            },
        )
        .await?;
        if args.thinking.is_none() {
            config.thinking_selection = ThinkingSelection::Unspecified;
        }
        resources.configure(&mut config);
        sanitize_nested_mcp_config(&mut config.mcp, self.nested_mcp_depth);
        refresh_model_catalog_for_run_config(&config).await;

        let core_config = config.clone();
        let mut agent = AgentSession::resume_with_exclusive_writer(config, self.store.clone(), id)?;
        // Clamp any restored session whose saved sandbox was wider than this
        // server's startup ceiling.
        if sandbox_exceeds_ceiling(agent.sandbox_mode(), self.max_sandbox) {
            let mut axes = agent.permission_axes();
            axes.sandbox_mode = self.max_sandbox;
            if self.runtime.approval_policy.is_none() && self.runtime.permission_preset.is_none() {
                axes.approval = ApprovalPolicy::Never;
            }
            agent.set_permission_axes(axes)?;
        }
        resources.install(&mut agent);
        agent.set_workspace_resource_options(options);
        agent.enable_session_search();

        Ok(OpenedMcpSession {
            id,
            cwd,
            agent,
            config: core_config,
        })
    }

    fn session_runtime_args(&self, cwd: &Path, sandbox: Option<SandboxMode>) -> RuntimeArgs {
        let mut args = self.runtime.clone();
        args.tool_dir = Some(cwd.to_path_buf());
        if let Some(sandbox) = sandbox {
            args.sandbox_mode = Some(sandbox.as_str().to_owned());
        }
        // Without a connected interaction frontend, default to `never` so
        // confined operations run unattended and unconfined calls fail fast.
        if args.approval_policy.is_none() && args.permission_preset.is_none() {
            args.approval_policy = Some(ApprovalPolicy::Never);
        }
        args.append_system_prompt
            .push(MCP_HEADLESS_INSTRUCTIONS.to_owned());
        args
    }

    fn workspace_trusted(&self, cwd: &Path, user_dir: &Path) -> Result<bool> {
        if self.runtime.trust_project {
            return Ok(true);
        }
        Ok(WorkspaceTrustStore::new(user_dir)
            .status(cwd)?
            .allows_project_resources())
    }
}

fn resolve_session_cwd(
    root_dir: &Path,
    requested: Option<&Path>,
) -> std::result::Result<PathBuf, String> {
    let candidate = match requested {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => root_dir.join(path),
        None => root_dir.to_path_buf(),
    };
    let canonical = candidate
        .canonicalize()
        .map_err(|_| format!("cwd does not exist: {}", candidate.display()))?;
    if !canonical.is_dir() {
        return Err(format!("cwd is not a directory: {}", canonical.display()));
    }
    if !canonical.starts_with(root_dir) {
        return Err(format!(
            "cwd {} is outside the MCP server root {}",
            canonical.display(),
            root_dir.display()
        ));
    }
    Ok(canonical)
}

async fn apply_model_override(
    agent: &mut AgentSession,
    active_provider: &str,
    active_model: &str,
    selector: &str,
) -> Result<()> {
    if selector == active_model || selector == format!("{active_provider}/{active_model}") {
        return Ok(());
    }
    if let Some((provider, model)) = selector.split_once('/')
        && agent.set_model(provider, model).await.is_ok()
    {
        return Ok(());
    }
    agent.set_model(active_provider, selector).await?;
    Ok(())
}

/// Prevent recursive `vanora --mode mcp` subprocess trees when the user also
/// registered Vanora itself in `~/.vanora/mcp.json` or `.vanora/mcp.json`.
fn sanitize_nested_mcp_config(mcp: &mut McpConfig, nested_depth: bool) {
    if nested_depth {
        *mcp = McpConfig::default();
        return;
    }
    let current_exe = env::current_exe()
        .ok()
        .and_then(|path| path.canonicalize().ok());
    mcp.servers
        .retain(|_, server| !is_self_mcp_server(server, current_exe.as_deref()));
    for server in mcp.servers.values_mut() {
        if server.command.is_some() {
            server
                .env
                .insert(MCP_SERVER_DEPTH_ENV.to_owned(), "1".to_owned());
        }
    }
}

fn is_self_mcp_server(server: &McpServerConfig, current_exe: Option<&Path>) -> bool {
    let Some(command) = server.command.as_deref() else {
        return false;
    };
    let command_path = Path::new(command);
    let matches_binary = command_path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("vanora") || name.eq_ignore_ascii_case("vanora.exe")
        })
        || (current_exe.is_some() && command_path.canonicalize().ok().as_deref() == current_exe);
    matches_binary && args_select_mcp_mode(&server.args)
}

fn args_select_mcp_mode(args: &[String]) -> bool {
    let mut iter = args.iter().map(String::as_str);
    while let Some(arg) = iter.next() {
        if arg.eq_ignore_ascii_case("--mode=mcp") {
            return true;
        }
        if arg == "--mode"
            && iter
                .next()
                .is_some_and(|value| value.eq_ignore_ascii_case("mcp"))
        {
            return true;
        }
    }
    false
}

async fn execute_turn(
    live: &LiveMcpSession,
    prompt: String,
    context: &McpCallContext,
) -> McpToolOutcome {
    let mut guard = live.client.lock().await;
    let Some(client) = guard.as_mut() else {
        return Err(format!("session {} is closed", live.id));
    };

    let mut observer = TurnObserver::default();
    let mut run_events = RunEvents::default();
    let session_id = live.id;
    let mut sink = |record: &serde_json::Value| -> Result<()> {
        if let Some(event) = run_events.decode(record) {
            observer.observe(&event, session_id, context);
        }
        Ok(())
    };

    let outcome = client
        .prompt_with_cancel(prompt, Vec::new(), Some(context.cancellation()), &mut sink)
        .await;

    if context.cancellation().is_cancelled() {
        return Err("request cancelled".to_owned());
    }
    if let Err(error) = outcome {
        return Err(format!("{error:#}"));
    }
    observer.finish(live.id, live.cwd.clone())
}

#[derive(Default)]
struct TurnObserver {
    streamed_step_text: String,
    final_turn_text: Option<String>,
    last_non_empty_text: Option<String>,
    stop_reason: Option<String>,
    error: Option<String>,
}

impl TurnObserver {
    fn observe(&mut self, event: &AgentEvent, session_id: SessionId, context: &McpCallContext) {
        match event {
            AgentEvent::AgentStart => {
                self.streamed_step_text.clear();
                self.final_turn_text = None;
                self.last_non_empty_text = None;
                self.stop_reason = None;
                self.error = None;
                context.report_progress(Some("agent turn started"));
            }
            AgentEvent::MessageStart { message } if message["role"] == "assistant" => {
                self.streamed_step_text.clear();
            }
            AgentEvent::TextDelta { text } => {
                self.streamed_step_text.push_str(text);
            }
            AgentEvent::MessageEnd { message } if message["role"] == "assistant" => {
                if let Some(text) = assistant_message_text(message) {
                    self.last_non_empty_text = Some(text.clone());
                    self.final_turn_text = Some(text);
                }
            }
            AgentEvent::ToolCallStart { name, .. } => {
                context.report_progress(Some(&format!("running tool `{name}`")));
                context.log(
                    McpLogLevel::Info,
                    json!({
                        "sessionId": session_id,
                        "event": "tool_start",
                        "tool": name,
                    }),
                );
            }
            AgentEvent::ToolCallEnd { name, is_error, .. } => {
                context.report_progress(Some(&format!("finished tool `{name}`")));
                context.log(
                    if *is_error {
                        McpLogLevel::Warning
                    } else {
                        McpLogLevel::Info
                    },
                    json!({
                        "sessionId": session_id,
                        "event": "tool_end",
                        "tool": name,
                        "isError": is_error,
                    }),
                );
            }
            AgentEvent::Warning { message } => {
                context.log(
                    McpLogLevel::Warning,
                    json!({
                        "sessionId": session_id,
                        "event": "warning",
                        "message": message,
                    }),
                );
            }
            AgentEvent::TurnEnd {
                stop_reason,
                error_message,
                message,
                ..
            } => {
                self.stop_reason = stop_reason.clone();
                if let Some(error) = error_message.as_deref().filter(|text| !text.is_empty()) {
                    self.error = Some(error.to_owned());
                }
                let turn_text = message
                    .as_ref()
                    .and_then(assistant_message_text)
                    .or_else(|| {
                        (!self.streamed_step_text.trim().is_empty())
                            .then(|| self.streamed_step_text.clone())
                    });
                if let Some(text) = &turn_text {
                    self.last_non_empty_text = Some(text.clone());
                }
                self.final_turn_text = turn_text;
            }
            AgentEvent::AgentError { message } => {
                self.error = Some(message.clone());
            }
            AgentEvent::AgentCancelled | AgentEvent::AgentSettled { aborted: true } => {
                self.stop_reason = Some("cancelled".to_owned());
            }
            _ => {}
        }
    }

    fn finish(self, session_id: SessionId, cwd: PathBuf) -> McpToolOutcome {
        if matches!(self.stop_reason.as_deref(), Some("error")) {
            return Err(self.error.unwrap_or_else(|| "agent turn failed".to_owned()));
        }
        if let Some(error) = self.error {
            return Err(error);
        }
        let normalized_stop = match self.stop_reason.as_deref() {
            Some("length" | "max_tokens" | "max_output_tokens") => "max_tokens",
            Some("refusal" | "content_filter") => "refusal",
            Some("max_turn_requests") => "max_turn_requests",
            Some("aborted" | "cancelled") => "cancelled",
            _ => "end_turn",
        };
        let content = self
            .final_turn_text
            .or(self.last_non_empty_text)
            .unwrap_or_default();
        Ok(McpSessionOutcome {
            session_id,
            content,
            stop_reason: normalized_stop.to_owned(),
            cwd,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_mcp_filter_removes_recursive_vanora_entries_and_marks_child_depth() {
        let mut config = McpConfig::default();
        config.servers = serde_json::from_value(json!({
            "self-loop": {"command": "/usr/local/bin/vanora", "args": ["--mode", "mcp"]},
            "filesystem": {"command": "npx", "args": ["@modelcontextprotocol/server-filesystem"]},
        }))
        .unwrap();

        sanitize_nested_mcp_config(&mut config, false);
        assert!(!config.servers.contains_key("self-loop"));
        assert_eq!(
            config.servers["filesystem"]
                .env
                .get(MCP_SERVER_DEPTH_ENV)
                .map(String::as_str),
            Some("1")
        );

        sanitize_nested_mcp_config(&mut config, true);
        assert!(config.servers.is_empty());
    }

    #[test]
    fn session_cwd_enforces_root_boundary_and_resolves_relative_subdirectories() {
        let root = tempfile::tempdir().unwrap();
        let canonical_root = root.path().canonicalize().unwrap();
        let child = canonical_root.join("crates/sub");
        std::fs::create_dir_all(&child).unwrap();

        assert_eq!(
            resolve_session_cwd(&canonical_root, None).unwrap(),
            canonical_root
        );
        assert_eq!(
            resolve_session_cwd(&canonical_root, Some(Path::new("crates/sub"))).unwrap(),
            child.canonicalize().unwrap()
        );

        let outside = tempfile::tempdir().unwrap();
        assert!(resolve_session_cwd(&canonical_root, Some(outside.path())).is_err());
        assert!(resolve_session_cwd(&canonical_root, Some(Path::new(".."))).is_err());
    }
}
