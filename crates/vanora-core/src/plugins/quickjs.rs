//! In-process QuickJS backend.
//!
//! S1 loads one plugin, collects its registrations, and executes tools,
//! commands, and event handlers. Session action bridges (`ctx.tools`,
//! `ctx.session`, `ctx.fs`, ...) are added by later slices.

use std::{
    collections::HashSet,
    fs,
    io::Read as _,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use rquickjs::{AsyncContext, AsyncRuntime, CatchResultExt, Function};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{sync::oneshot, time::timeout};

use super::{
    CommandOutcome, PluginActions, PluginCommandSpec, PluginError, PluginErrorCode,
    PluginEventName, PluginId, PluginManifest, PluginPermissions, PluginResult, PluginRuntime,
    PluginToolSpec,
};
use crate::tools::ToolResult;

const PRELUDE: &str = include_str!("prelude.js");
type ActionBridge = Arc<Mutex<Option<(Arc<PluginActions>, PluginPermissions)>>>;
type CwdBridge = Arc<Mutex<Option<PathBuf>>>;

const MAX_SOURCE_BYTES: usize = 1024 * 1024;
const MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;
const STACK_LIMIT_BYTES: usize = 512 * 1024;
const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(not(test))]
const EVENT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
const EVENT_TIMEOUT: Duration = Duration::from_millis(200);
const TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const ACTION_POLL_INTERVAL: Duration = Duration::from_millis(50);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(test)]
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// A loaded in-process QuickJS plugin.
pub(crate) struct QuickJsHost {
    plugin: PluginId,
    sender: mpsc::Sender<Command>,
    thread: Option<thread::JoinHandle<()>>,
    tools: Vec<PluginToolSpec>,
    commands: Vec<PluginCommandSpec>,
    events: Vec<PluginEventName>,
    interrupt: Arc<AtomicBool>,
    active_call_id: Arc<AtomicU64>,
    next_call_id: AtomicU64,
    current_actions: ActionBridge,
    current_cwd: CwdBridge,
    pending_drain: Mutex<Option<oneshot::Receiver<()>>>,
    tainted: Mutex<Option<String>>,
    command_lock: tokio::sync::Mutex<()>,
}

impl QuickJsHost {
    /// Load a plugin from its manifest and root directory.
    pub(crate) async fn load(manifest: &PluginManifest, root: &Path) -> PluginResult<Self> {
        if manifest.api_version != 1 {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.name.clone(),
                format!("unsupported apiVersion {}", manifest.api_version),
            ));
        }
        let entry = match &manifest.runtime {
            Some(PluginRuntime::InProcessQuickJs { entry }) => entry,
            Some(PluginRuntime::Process { .. }) => {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::UnsupportedRuntime,
                    manifest.name.clone(),
                    "process runtime cannot be loaded by the QuickJS host",
                ));
            }
            None => {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::UnsupportedRuntime,
                    manifest.name.clone(),
                    "runtime is required for a code plugin",
                ));
            }
        };
        validate_entry(entry, &manifest.name)?;
        let canonical_root = fs::canonicalize(root).map_err(|error| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.name.clone(),
                format!("cannot resolve plugin root {}: {error}", root.display()),
            )
        })?;
        let entry_path = root.join(entry);
        let canonical_entry = fs::canonicalize(&entry_path).map_err(|error| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.name.clone(),
                format!("cannot read {}: {error}", entry_path.display()),
            )
        })?;
        if !canonical_entry.starts_with(&canonical_root) {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.name.clone(),
                "runtime.entry must stay inside the plugin root",
            ));
        }
        let file = fs::File::open(&canonical_entry).map_err(|error| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.name.clone(),
                format!("cannot read {}: {error}", entry_path.display()),
            )
        })?;
        let metadata = file.metadata().map_err(|error| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.name.clone(),
                format!("cannot stat {}: {error}", entry_path.display()),
            )
        })?;
        if !metadata.is_file() {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.name.clone(),
                "runtime.entry must be a regular file",
            ));
        }
        let mut bytes = Vec::new();
        file.take((MAX_SOURCE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| {
                PluginError::for_plugin(
                    PluginErrorCode::Io,
                    manifest.name.clone(),
                    format!("cannot read {}: {error}", entry_path.display()),
                )
            })?;
        if bytes.len() > MAX_SOURCE_BYTES {
            return Err(PluginError::for_plugin(
                PluginErrorCode::ResourceLimit,
                manifest.name.clone(),
                format!("entry source exceeds {MAX_SOURCE_BYTES} bytes"),
            ));
        }
        let source = String::from_utf8(bytes).map_err(|error| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.name.clone(),
                format!("cannot read {}: {error}", entry_path.display()),
            )
        })?;

        let plugin = PluginId::from(manifest.name.clone());
        let interrupt = Arc::new(AtomicBool::new(false));
        let active_call_id = Arc::new(AtomicU64::new(0));
        let (action_sender, action_receiver) = mpsc::channel();
        thread::Builder::new()
            .name(format!("vanora-plugin-actions-{}", manifest.name))
            .spawn(move || action_loop(action_receiver))
            .map_err(|error| {
                PluginError::for_plugin(
                    PluginErrorCode::Runtime,
                    manifest.name.clone(),
                    format!("cannot spawn plugin action worker: {error}"),
                )
            })?;
        let current_actions = Arc::new(Mutex::new(None));
        let current_cwd = Arc::new(Mutex::new(None));
        let (sender, receiver) = mpsc::channel();
        let worker_interrupt = Arc::clone(&interrupt);
        let worker_active_call_id = Arc::clone(&active_call_id);
        let thread = thread::Builder::new()
            .name(format!("vanora-plugin-{}", manifest.name))
            .spawn(move || worker_loop(receiver, worker_interrupt, worker_active_call_id))
            .map_err(|error| {
                PluginError::for_plugin(
                    PluginErrorCode::Runtime,
                    manifest.name.clone(),
                    format!("cannot spawn plugin worker: {error}"),
                )
            })?;

        let (reply, response) = oneshot::channel();
        sender
            .send(Command::Load {
                manifest: manifest.clone(),
                root: root.to_path_buf(),
                source,
                action_sender,
                current_actions: Arc::clone(&current_actions),
                current_cwd: Arc::clone(&current_cwd),
                reply,
            })
            .map_err(|_| {
                PluginError::for_plugin(
                    PluginErrorCode::Runtime,
                    manifest.name.clone(),
                    "plugin worker exited during load",
                )
            })?;
        let registrations = match timeout(LOAD_TIMEOUT, response).await {
            Ok(Ok(result)) => result?,
            Ok(Err(_)) => {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::Runtime,
                    manifest.name.clone(),
                    "plugin worker exited during load",
                ));
            }
            Err(_) => {
                interrupt.store(true, Ordering::Release);
                return Err(PluginError::for_plugin(
                    PluginErrorCode::Timeout,
                    manifest.name.clone(),
                    "plugin load timed out",
                ));
            }
        };

        Ok(Self {
            plugin,
            sender,
            thread: Some(thread),
            tools: registrations.tools,
            commands: registrations.commands,
            events: registrations.events,
            interrupt,
            active_call_id,
            next_call_id: AtomicU64::new(1),
            current_actions,
            current_cwd,
            pending_drain: Mutex::new(None),
            tainted: Mutex::new(None),
            command_lock: tokio::sync::Mutex::new(()),
        })
    }

    #[cfg(test)]
    pub(crate) fn plugin(&self) -> &PluginId {
        &self.plugin
    }

    pub(crate) fn tools(&self) -> &[PluginToolSpec] {
        &self.tools
    }

    pub(crate) fn commands(&self) -> &[PluginCommandSpec] {
        &self.commands
    }

    pub(crate) fn events(&self) -> &[PluginEventName] {
        &self.events
    }

    async fn prepare_invocation(
        &self,
        cwd: &Path,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<(u64, oneshot::Sender<()>, InvocationGuard<'_>)> {
        if let Some(message) = self
            .tainted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return Err(PluginError::for_plugin(
                PluginErrorCode::Timeout,
                self.plugin.clone(),
                message,
            ));
        }
        let pending = self
            .pending_drain
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(done_rx) = pending {
            self.interrupt.store(true, Ordering::Release);
            if timeout(DRAIN_TIMEOUT, done_rx).await.is_err() {
                let message = "plugin worker did not stop after a previous interrupted call";
                *self
                    .tainted
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message.to_owned());
                return Err(PluginError::for_plugin(
                    PluginErrorCode::Timeout,
                    self.plugin.clone(),
                    message,
                ));
            }
        }
        let call_id = self.next_call_id.fetch_add(1, Ordering::Relaxed);
        let (done_tx, done_rx) = oneshot::channel();
        self.interrupt.store(false, Ordering::Release);
        self.active_call_id.store(call_id, Ordering::Release);
        *self
            .current_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            actions.map(|actions| (actions, permissions));
        *self
            .current_cwd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cwd.to_path_buf());
        Ok((
            call_id,
            done_tx,
            InvocationGuard {
                host: self,
                call_id,
                done_rx: Some(done_rx),
                completed: false,
            },
        ))
    }

    pub(crate) async fn execute_tool_with_actions(
        &self,
        name: &str,
        args: Value,
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<ToolResult> {
        let _guard = self.command_lock.lock().await;
        let (call_id, done_tx, mut invocation) =
            self.prepare_invocation(cwd, actions, permissions).await?;
        let (reply, response) = oneshot::channel();
        if self
            .sender
            .send(Command::ExecuteTool {
                call_id,
                name: name.to_owned(),
                args,
                cwd: cwd.to_path_buf(),
                session_id: session_id.to_owned(),
                reply,
                done: done_tx,
            })
            .is_err()
        {
            invocation.mark_completed();
            return Err(self.worker_gone());
        }
        self.wait_for(response, TOOL_TIMEOUT, "tool execution", &mut invocation)
            .await
    }

    pub(crate) async fn execute_command_with_actions(
        &self,
        name: &str,
        args: &str,
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<CommandOutcome> {
        let _guard = self.command_lock.lock().await;
        let (call_id, done_tx, mut invocation) =
            self.prepare_invocation(cwd, actions, permissions).await?;
        let (reply, response) = oneshot::channel();
        if self
            .sender
            .send(Command::Run {
                call_id,
                name: name.to_owned(),
                args: args.to_owned(),
                cwd: cwd.to_path_buf(),
                session_id: session_id.to_owned(),
                reply,
                done: done_tx,
            })
            .is_err()
        {
            invocation.mark_completed();
            return Err(self.worker_gone());
        }
        self.wait_for(
            response,
            COMMAND_TIMEOUT,
            "command execution",
            &mut invocation,
        )
        .await
    }

    pub(crate) async fn dispatch_with_actions(
        &self,
        event: PluginEventName,
        payload: Value,
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<Value> {
        let _guard = self.command_lock.lock().await;
        let (call_id, done_tx, mut invocation) =
            self.prepare_invocation(cwd, actions, permissions).await?;
        let (reply, response) = oneshot::channel();
        if self
            .sender
            .send(Command::Dispatch {
                call_id,
                event: event_name(event).to_owned(),
                payload,
                cwd: cwd.to_path_buf(),
                session_id: session_id.to_owned(),
                reply,
                done: done_tx,
            })
            .is_err()
        {
            invocation.mark_completed();
            return Err(self.worker_gone());
        }
        self.wait_for(response, EVENT_TIMEOUT, "event dispatch", &mut invocation)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn execute_tool(
        &self,
        name: &str,
        args: Value,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<ToolResult> {
        self.execute_tool_with_actions(
            name,
            args,
            cwd,
            session_id,
            None,
            PluginPermissions::default(),
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn execute_command(
        &self,
        name: &str,
        args: &str,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<CommandOutcome> {
        self.execute_command_with_actions(
            name,
            args,
            cwd,
            session_id,
            None,
            PluginPermissions::default(),
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn dispatch(
        &self,
        event: PluginEventName,
        payload: Value,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<Value> {
        self.dispatch_with_actions(
            event,
            payload,
            cwd,
            session_id,
            None,
            PluginPermissions::default(),
        )
        .await
    }

    async fn wait_for<T>(
        &self,
        response: oneshot::Receiver<PluginResult<T>>,
        deadline: Duration,
        operation: &str,
        invocation: &mut InvocationGuard<'_>,
    ) -> PluginResult<T> {
        match timeout(deadline, response).await {
            Ok(Ok(result)) => {
                invocation.mark_completed();
                result
            }
            Ok(Err(_)) => {
                invocation.mark_completed();
                Err(self.worker_gone())
            }
            Err(_) => {
                self.interrupt.store(true, Ordering::Release);
                Err(PluginError::for_plugin(
                    PluginErrorCode::Timeout,
                    self.plugin.clone(),
                    format!("plugin {operation} timed out after {}s", deadline.as_secs()),
                ))
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn shutdown(&mut self) {
        self.interrupt.store(true, Ordering::Release);
        let (reply, response) = oneshot::channel();
        if self.sender.send(Command::Shutdown { reply }).is_ok() {
            let _ = timeout(SHUTDOWN_TIMEOUT, response).await;
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    fn worker_gone(&self) -> PluginError {
        PluginError::for_plugin(
            PluginErrorCode::Runtime,
            self.plugin.clone(),
            "plugin worker is not available",
        )
    }
}

struct InvocationGuard<'a> {
    host: &'a QuickJsHost,
    call_id: u64,
    done_rx: Option<oneshot::Receiver<()>>,
    completed: bool,
}

impl InvocationGuard<'_> {
    fn mark_completed(&mut self) {
        self.completed = true;
    }
}

impl Drop for InvocationGuard<'_> {
    fn drop(&mut self) {
        *self
            .host
            .current_cwd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .host
            .current_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let _ = self.host.active_call_id.compare_exchange(
            self.call_id,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        if !self.completed {
            self.host.interrupt.store(true, Ordering::Release);
            if let Some(done_rx) = self.done_rx.take() {
                *self
                    .host
                    .pending_drain
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(done_rx);
            }
        }
    }
}

impl Drop for QuickJsHost {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.interrupt.store(true, Ordering::Release);
            let (reply, _response) = oneshot::channel();
            let _ = self.sender.send(Command::Shutdown { reply });
        }
    }
}

fn validate_entry(entry: &Path, plugin: &str) -> PluginResult<()> {
    if entry.is_absolute()
        || entry
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(PluginError::for_plugin(
            PluginErrorCode::InvalidManifest,
            plugin,
            "runtime.entry must be a relative path inside the plugin root",
        ));
    }
    Ok(())
}

fn event_name(event: PluginEventName) -> &'static str {
    match event {
        PluginEventName::SessionStart => "session_start",
        PluginEventName::SessionShutdown => "session_shutdown",
        PluginEventName::Input => "input",
        PluginEventName::BeforeAgentStart => "before_agent_start",
        PluginEventName::ToolCall => "tool_call",
        PluginEventName::ToolResult => "tool_result",
        PluginEventName::AgentStart => "agent_start",
        PluginEventName::AgentEnd => "agent_end",
        PluginEventName::AgentSettled => "agent_settled",
        PluginEventName::TurnStart => "turn_start",
        PluginEventName::TurnEnd => "turn_end",
        PluginEventName::MessageStart => "message_start",
        PluginEventName::MessageUpdate => "message_update",
        PluginEventName::MessageEnd => "message_end",
        PluginEventName::ToolExecutionStart => "tool_execution_start",
        PluginEventName::ToolExecutionUpdate => "tool_execution_update",
        PluginEventName::ToolExecutionEnd => "tool_execution_end",
    }
}

fn event_from_str(name: &str) -> Option<PluginEventName> {
    Some(match name {
        "session_start" => PluginEventName::SessionStart,
        "session_shutdown" => PluginEventName::SessionShutdown,
        "input" => PluginEventName::Input,
        "before_agent_start" => PluginEventName::BeforeAgentStart,
        "tool_call" => PluginEventName::ToolCall,
        "tool_result" => PluginEventName::ToolResult,
        "agent_start" => PluginEventName::AgentStart,
        "agent_end" => PluginEventName::AgentEnd,
        "agent_settled" => PluginEventName::AgentSettled,
        "turn_start" => PluginEventName::TurnStart,
        "turn_end" => PluginEventName::TurnEnd,
        "message_start" => PluginEventName::MessageStart,
        "message_update" => PluginEventName::MessageUpdate,
        "message_end" => PluginEventName::MessageEnd,
        "tool_execution_start" => PluginEventName::ToolExecutionStart,
        "tool_execution_update" => PluginEventName::ToolExecutionUpdate,
        "tool_execution_end" => PluginEventName::ToolExecutionEnd,
        _ => return None,
    })
}

struct ActionRequest {
    actions: Arc<PluginActions>,
    permissions: PluginPermissions,
    method: String,
    params: Value,
    reply: std::sync::mpsc::Sender<PluginResult<Value>>,
}

fn action_loop(receiver: mpsc::Receiver<ActionRequest>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => return,
    };
    while let Ok(request) = receiver.recv() {
        let result = runtime.block_on(request.actions.call(
            &request.method,
            request.params,
            &request.permissions,
        ));
        let _ = request.reply.send(result);
    }
}

enum Command {
    Load {
        manifest: PluginManifest,
        root: PathBuf,
        source: String,
        action_sender: mpsc::Sender<ActionRequest>,
        current_actions: ActionBridge,
        current_cwd: CwdBridge,
        reply: oneshot::Sender<PluginResult<Registrations>>,
    },
    ExecuteTool {
        call_id: u64,
        name: String,
        args: Value,
        cwd: PathBuf,
        session_id: String,
        reply: oneshot::Sender<PluginResult<ToolResult>>,
        done: oneshot::Sender<()>,
    },
    Run {
        call_id: u64,
        name: String,
        args: String,
        cwd: PathBuf,
        session_id: String,
        reply: oneshot::Sender<PluginResult<CommandOutcome>>,
        done: oneshot::Sender<()>,
    },
    Dispatch {
        call_id: u64,
        event: String,
        payload: Value,
        cwd: PathBuf,
        session_id: String,
        reply: oneshot::Sender<PluginResult<Value>>,
        done: oneshot::Sender<()>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

struct Registrations {
    tools: Vec<PluginToolSpec>,
    commands: Vec<PluginCommandSpec>,
    events: Vec<PluginEventName>,
}

struct WorkerState {
    context: AsyncContext,
    _runtime: AsyncRuntime,
    plugin: PluginId,
}

fn worker_loop(
    receiver: mpsc::Receiver<Command>,
    interrupt: Arc<AtomicBool>,
    active_call_id: Arc<AtomicU64>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => return,
    };
    let mut state: Option<WorkerState> = None;
    while let Ok(command) = receiver.recv() {
        if matches!(command, Command::Shutdown { .. }) {
            if let Command::Shutdown { reply } = command {
                let _ = reply.send(());
            }
            return;
        }
        runtime.block_on(handle_command(
            command,
            &mut state,
            &interrupt,
            &active_call_id,
        ));
    }
}

async fn handle_command(
    command: Command,
    state: &mut Option<WorkerState>,
    interrupt: &Arc<AtomicBool>,
    active_call_id: &Arc<AtomicU64>,
) {
    match command {
        Command::Load {
            manifest,
            root,
            source,
            action_sender,
            current_actions,
            current_cwd,
            reply,
        } => {
            interrupt.store(false, Ordering::Release);
            let result = load_state(
                &manifest,
                &root,
                &source,
                interrupt,
                &action_sender,
                &current_actions,
                &current_cwd,
            )
            .await;
            match result {
                Ok(loaded) => {
                    let registrations = Registrations {
                        tools: loaded.tools.clone(),
                        commands: loaded.commands.clone(),
                        events: loaded.events.clone(),
                    };
                    *state = Some(loaded.state);
                    let _ = reply.send(Ok(registrations));
                }
                Err(error) => {
                    let _ = reply.send(Err(error));
                }
            }
        }
        Command::ExecuteTool {
            call_id,
            name,
            args,
            cwd,
            session_id,
            reply,
            done,
        } => {
            if active_call_id.load(Ordering::Acquire) == call_id {
                let result = match state.as_ref() {
                    Some(state) => execute_tool(state, &name, args, &cwd, &session_id).await,
                    None => Err(PluginError::new(
                        PluginErrorCode::InvalidState,
                        "plugin is not loaded",
                    )),
                };
                let _ = reply.send(result);
            }
            let _ = done.send(());
        }
        Command::Run {
            call_id,
            name,
            args,
            cwd,
            session_id,
            reply,
            done,
        } => {
            if active_call_id.load(Ordering::Acquire) == call_id {
                let result = match state.as_ref() {
                    Some(state) => execute_command(state, &name, &args, &cwd, &session_id).await,
                    None => Err(PluginError::new(
                        PluginErrorCode::InvalidState,
                        "plugin is not loaded",
                    )),
                };
                let _ = reply.send(result);
            }
            let _ = done.send(());
        }
        Command::Dispatch {
            call_id,
            event,
            payload,
            cwd,
            session_id,
            reply,
            done,
        } => {
            if active_call_id.load(Ordering::Acquire) == call_id {
                let result = match state.as_ref() {
                    Some(state) => dispatch(state, &event, payload, &cwd, &session_id).await,
                    None => Err(PluginError::new(
                        PluginErrorCode::InvalidState,
                        "plugin is not loaded",
                    )),
                };
                let _ = reply.send(result);
            }
            let _ = done.send(());
        }
        Command::Shutdown { .. } => {}
    }
}

struct Loaded {
    state: WorkerState,
    tools: Vec<PluginToolSpec>,
    commands: Vec<PluginCommandSpec>,
    events: Vec<PluginEventName>,
}

async fn load_state(
    manifest: &PluginManifest,
    root: &Path,
    source: &str,
    interrupt: &Arc<AtomicBool>,
    action_sender: &mpsc::Sender<ActionRequest>,
    current_actions: &ActionBridge,
    current_cwd: &CwdBridge,
) -> PluginResult<Loaded> {
    let plugin = PluginId::from(manifest.name.clone());
    let runtime = AsyncRuntime::new().map_err(|error| {
        PluginError::for_plugin(
            PluginErrorCode::Runtime,
            manifest.name.clone(),
            format!("create QuickJS runtime: {error}"),
        )
    })?;
    runtime.set_memory_limit(MEMORY_LIMIT_BYTES).await;
    runtime.set_max_stack_size(STACK_LIMIT_BYTES).await;
    let interrupt_handler = Arc::clone(interrupt);
    runtime
        .set_interrupt_handler(Some(Box::new(move || {
            interrupt_handler.load(Ordering::Acquire)
        })))
        .await;
    let context = AsyncContext::full(&runtime).await.map_err(|error| {
        PluginError::for_plugin(
            PluginErrorCode::Runtime,
            manifest.name.clone(),
            format!("create QuickJS context: {error}"),
        )
    })?;

    let meta = json!({
        "name": manifest.name,
        "version": manifest.version,
        "root": root.to_string_lossy(),
    });
    let meta_source = format!("globalThis.__vanoraPluginMeta = {meta};");
    let wrapped = wrapped_entry(source);
    let plugin_name = manifest.name.clone();
    let fs_enabled = manifest.permissions.fs;
    context
        .async_with(async move |ctx| {
            let log = Function::new(ctx.clone(), move |level: String, message: String| {
                eprintln!("vanora plugin {plugin_name}: [{level}] {message}");
            })
            .map_err(|error| format!("create log bridge: {error}"))?;
            ctx.globals()
                .set("__vanoraLog", log)
                .map_err(|error| format!("install log bridge: {error}"))?;
            let action_sender = action_sender.clone();
            let action_current_actions = Arc::clone(current_actions);
            let action_interrupt = Arc::clone(interrupt);
            let action = Function::new(
                ctx.clone(),
                move |method: String, params_json: String| -> String {
                    if action_interrupt.load(Ordering::Acquire) {
                        return json!({
                            "ok": false,
                            "error": "plugin invocation interrupted"
                        })
                        .to_string();
                    }
                    let current = action_current_actions
                        .lock()
                        .ok()
                        .and_then(|guard| guard.clone());
                    let Some((actions, permissions)) = current else {
                        return json!({
                            "ok": false,
                            "error": "no active plugin action context"
                        })
                        .to_string();
                    };
                    let params = serde_json::from_str(&params_json).unwrap_or_else(|_| json!({}));
                    let (reply, response) = std::sync::mpsc::channel();
                    if action_sender
                        .send(ActionRequest {
                            actions,
                            permissions,
                            method,
                            params,
                            reply,
                        })
                        .is_err()
                    {
                        return json!({
                            "ok": false,
                            "error": "plugin action worker is not available"
                        })
                        .to_string();
                    }
                    loop {
                        match response.recv_timeout(ACTION_POLL_INTERVAL) {
                            Ok(Ok(value)) => {
                                break json!({ "ok": true, "value": value }).to_string();
                            }
                            Ok(Err(error)) => {
                                break json!({
                                    "ok": false,
                                    "error": error.to_string()
                                })
                                .to_string();
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                if action_interrupt.load(Ordering::Acquire) {
                                    break json!({
                                        "ok": false,
                                        "error": "plugin action interrupted"
                                    })
                                    .to_string();
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                break json!({
                                    "ok": false,
                                    "error": "plugin action worker exited"
                                })
                                .to_string();
                            }
                        }
                    }
                },
            )
            .map_err(|error| format!("create action bridge: {error}"))?;
            ctx.globals()
                .set("__vanoraAction", action)
                .map_err(|error| format!("install action bridge: {error}"))?;
            let abort_current_actions = Arc::clone(current_actions);
            let aborted = Function::new(ctx.clone(), move || -> bool {
                abort_current_actions
                    .lock()
                    .ok()
                    .and_then(|guard| guard.clone())
                    .is_some_and(|(actions, _permissions)| actions.cancellation.is_cancelled())
            })
            .map_err(|error| format!("create abort bridge: {error}"))?;
            ctx.globals()
                .set("__vanoraAborted", aborted)
                .map_err(|error| format!("install abort bridge: {error}"))?;
            let write_actions = Arc::clone(current_actions);
            let write_cwd = Arc::clone(current_cwd);
            let fs_write = Function::new(
                ctx.clone(),
                move |path: String, content: String, cwd: String| {
                    let active_actions = write_actions.lock().ok().and_then(|guard| guard.clone());
                    let authoritative_cwd = active_actions
                        .as_ref()
                        .and_then(|(actions, _)| actions.workspace.local_root())
                        .or_else(|| write_cwd.lock().ok().and_then(|guard| guard.clone()))
                        .unwrap_or_else(|| PathBuf::from(&cwd));
                    let session_permissions = active_actions
                        .as_ref()
                        .map(|(actions, _)| &actions.permissions);
                    write_plugin_file(
                        &path,
                        &content,
                        &authoritative_cwd,
                        fs_enabled,
                        session_permissions,
                    )
                },
            )
            .map_err(|error| format!("create fs bridge: {error}"))?;
            let read_actions = Arc::clone(current_actions);
            let read_cwd = Arc::clone(current_cwd);
            let fs_read = Function::new(ctx.clone(), move |path: String, cwd: String| {
                let authoritative_cwd = read_actions
                    .lock()
                    .ok()
                    .and_then(|guard| guard.clone())
                    .and_then(|(actions, _)| actions.workspace.local_root())
                    .or_else(|| read_cwd.lock().ok().and_then(|guard| guard.clone()))
                    .unwrap_or_else(|| PathBuf::from(&cwd));
                read_plugin_file(&path, &authoritative_cwd, fs_enabled)
            })
            .map_err(|error| format!("create fs read bridge: {error}"))?;
            let list_actions = Arc::clone(current_actions);
            let list_cwd = Arc::clone(current_cwd);
            let fs_list = Function::new(ctx.clone(), move |path: String, cwd: String| {
                let authoritative_cwd = list_actions
                    .lock()
                    .ok()
                    .and_then(|guard| guard.clone())
                    .and_then(|(actions, _)| actions.workspace.local_root())
                    .or_else(|| list_cwd.lock().ok().and_then(|guard| guard.clone()))
                    .unwrap_or_else(|| PathBuf::from(&cwd));
                list_plugin_file(&path, &authoritative_cwd, fs_enabled)
            })
            .map_err(|error| format!("create fs list bridge: {error}"))?;
            ctx.globals()
                .set("__vanoraFsWrite", fs_write)
                .map_err(|error| format!("install fs bridge: {error}"))?;
            ctx.globals()
                .set("__vanoraFsRead", fs_read)
                .map_err(|error| format!("install fs read bridge: {error}"))?;
            ctx.globals()
                .set("__vanoraFsList", fs_list)
                .map_err(|error| format!("install fs list bridge: {error}"))?;
            ctx.eval::<(), _>(meta_source)
                .map_err(|error| format!("install plugin metadata: {error}"))?;
            ctx.eval::<(), _>(PRELUDE)
                .map_err(|error| format!("install plugin prelude: {error}"))?;
            ctx.eval::<(), _>(wrapped)
                .map_err(|error| format!("install plugin entry: {error}"))?;
            Ok::<(), String>(())
        })
        .await
        .map_err(|error| {
            PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.name.clone(),
                format!("initialize plugin: {error}"),
            )
        })?;

    let raw = eval_string(&context, "__vanoraRun()").await?;
    let parsed: RawRegistrations = serde_json::from_str(&raw).map_err(|error| {
        PluginError::for_plugin(
            PluginErrorCode::InvalidManifest,
            manifest.name.clone(),
            format!("invalid registrations: {error}"),
        )
    })?;
    let tools = convert_tools(parsed.tools, &plugin)?;
    let commands = convert_commands(parsed.commands, &plugin)?;
    let events = convert_events(parsed.events, &plugin)?;

    Ok(Loaded {
        state: WorkerState {
            context,
            _runtime: runtime,
            plugin,
        },
        tools,
        commands,
        events,
    })
}

fn read_plugin_file(path: &str, cwd: &Path, enabled: bool) -> String {
    let result = (|| -> Result<String, String> {
        if !enabled {
            return Err("permission_denied: plugin did not request fs permission".to_owned());
        }
        let target = resolve_plugin_path(path, cwd)?;
        let metadata = fs::metadata(&target)
            .map_err(|error| format!("cannot stat {}: {error}", target.display()))?;
        if !metadata.is_file() {
            return Err("path is not a regular file".to_owned());
        }
        if metadata.len() > 16 * 1024 * 1024 {
            return Err("file exceeds the 16 MiB plugin limit".to_owned());
        }
        let content = fs::read_to_string(&target)
            .map_err(|error| format!("cannot read {}: {error}", target.display()))?;
        Ok(content)
    })();
    match result {
        Ok(content) => json!({ "ok": true, "content": content }).to_string(),
        Err(error) => json!({ "ok": false, "error": error }).to_string(),
    }
}

fn list_plugin_file(path: &str, cwd: &Path, enabled: bool) -> String {
    let result = (|| -> Result<Vec<Value>, String> {
        if !enabled {
            return Err("permission_denied: plugin did not request fs permission".to_owned());
        }
        let target = resolve_plugin_path(path, cwd)?;
        let metadata = fs::metadata(&target)
            .map_err(|error| format!("cannot stat {}: {error}", target.display()))?;
        if !metadata.is_dir() {
            return Err("path is not a directory".to_owned());
        }
        let mut entries = Vec::new();
        for entry in fs::read_dir(&target)
            .map_err(|error| format!("cannot list {}: {error}", target.display()))?
        {
            let entry = entry.map_err(|error| format!("cannot read directory entry: {error}"))?;
            let file_type = entry
                .file_type()
                .map_err(|error| format!("cannot stat directory entry: {error}"))?;
            entries.push(json!({
                "name": entry.file_name().to_string_lossy(),
                "path": entry.path().to_string_lossy(),
                "isDir": file_type.is_dir(),
            }));
            if entries.len() >= 1000 {
                break;
            }
        }
        entries.sort_by(|left, right| {
            left.get("name")
                .and_then(Value::as_str)
                .cmp(&right.get("name").and_then(Value::as_str))
        });
        Ok(entries)
    })();
    match result {
        Ok(entries) => json!({ "ok": true, "entries": entries }).to_string(),
        Err(error) => json!({ "ok": false, "error": error }).to_string(),
    }
}

fn resolve_plugin_path(path: &str, cwd: &Path) -> Result<PathBuf, String> {
    if path.is_empty() {
        return Err("path must not be empty".to_owned());
    }
    let path = PathBuf::from(path);
    if path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("path must be relative to the session working directory".to_owned());
    }
    let cwd = cwd
        .canonicalize()
        .map_err(|error| format!("cannot resolve session cwd: {error}"))?;
    let target = cwd.join(path);
    let target = target
        .canonicalize()
        .map_err(|error| format!("cannot resolve {}: {error}", target.display()))?;
    if !target.starts_with(&cwd) {
        return Err("path escapes the session working directory".to_owned());
    }
    if crate::permissions::is_protected_path(&target) {
        return Err("permission_denied: path is protected by permission policy".to_owned());
    }
    Ok(target)
}

fn is_forbidden_plugin_write_component(component: &std::ffi::OsStr) -> bool {
    let lower = component.to_string_lossy().to_ascii_lowercase();
    lower == ".git" || lower == ".vanora" || lower.starts_with(".env")
}

fn check_plugin_write_relative(relative: &Path) -> Result<(), String> {
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err("path must be relative to the session working directory".to_owned());
        };
        if is_forbidden_plugin_write_component(name) {
            return Err(
                "permission_denied: cannot write to protected path (.git, .env*, or .vanora)"
                    .to_owned(),
            );
        }
    }
    Ok(())
}

fn write_plugin_file(
    path: &str,
    content: &str,
    cwd: &Path,
    enabled: bool,
    session_permissions: Option<&crate::permissions::SessionPermissions>,
) -> String {
    let result = (|| -> Result<String, String> {
        if !enabled {
            return Err("permission_denied: plugin did not request fs permission".to_owned());
        }
        if content.len() > 16 * 1024 * 1024 {
            return Err("file exceeds the 16 MiB plugin limit".to_owned());
        }
        if path.is_empty() || path.contains('\0') {
            return Err("path must not be empty".to_owned());
        }
        // Lexically normalize the path and verify it stays strictly within cwd
        // and does not target `.git`, `.env*`, or `.vanora` before touching
        // the filesystem.
        let mut normalized_parts = Vec::new();
        for component in Path::new(path).components() {
            match component {
                Component::Normal(part) => normalized_parts.push(part.to_os_string()),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err("path must be relative to the session working directory".to_owned());
                }
            }
        }
        if normalized_parts.is_empty() {
            return Err("path must name a file inside the session working directory".to_owned());
        }
        let relative = normalized_parts.iter().collect::<PathBuf>();
        check_plugin_write_relative(&relative)?;
        if crate::permissions::is_protected_path(&relative) {
            return Err(
                "permission_denied: cannot write to protected path (.git, .env*, or .vanora)"
                    .to_owned(),
            );
        }

        if let Some(permissions) = session_permissions {
            if permissions.plan.is_active() {
                return Err("permission_denied: file writes are disabled in plan mode".to_owned());
            }
            if permissions.effective_sandbox_mode() == crate::permissions::SandboxMode::ReadOnly {
                return Err(
                    "permission_denied: file writes are disabled in read-only mode".to_owned(),
                );
            }
            let rel_str = relative.to_string_lossy().replace('\\', "/");
            let write_input = json!({ "path": rel_str });
            let decision = crate::permissions::decide(
                &crate::permissions::PermissionCall::new("write", &write_input),
                &permissions.context(crate::permissions::Boundary::InsideSandbox),
            );
            if !decision.is_allowed() {
                return Err(format!("permission_denied: {}", decision.reason));
            }
        }

        let canonical_cwd = cwd
            .canonicalize()
            .map_err(|error| format!("cannot resolve session cwd: {error}"))?;
        let (file_name, parent_parts) = normalized_parts
            .split_last()
            .ok_or_else(|| "path must name a file".to_owned())?;

        // Walk ancestor directories component-by-component before creating any
        // missing directories so a symlink ancestor cannot direct directory
        // creation outside `cwd` or into protected folders.
        let mut current = canonical_cwd.clone();
        for part in parent_parts {
            current.push(part);
            match fs::symlink_metadata(&current) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        let resolved = current.canonicalize().map_err(|error| {
                            format!("cannot resolve parent {}: {error}", current.display())
                        })?;
                        if !resolved.starts_with(&canonical_cwd) {
                            return Err("path escapes the session working directory".to_owned());
                        }
                        if let Ok(resolved_rel) = resolved.strip_prefix(&canonical_cwd) {
                            check_plugin_write_relative(resolved_rel)?;
                        }
                        if !resolved.is_dir() {
                            return Err("parent path is not a directory".to_owned());
                        }
                        current = resolved;
                    } else if !meta.is_dir() {
                        return Err("parent path is not a directory".to_owned());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match fs::create_dir(&current) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(err) => {
                            return Err(format!("cannot create {}: {err}", current.display()));
                        }
                    }
                    let meta = fs::symlink_metadata(&current)
                        .map_err(|err| format!("cannot inspect {}: {err}", current.display()))?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err("parent path changed to a non-directory or symlink".to_owned());
                    }
                    let resolved = current
                        .canonicalize()
                        .map_err(|err| format!("cannot resolve {}: {err}", current.display()))?;
                    if !resolved.starts_with(&canonical_cwd) {
                        return Err("path escapes the session working directory".to_owned());
                    }
                    if let Ok(resolved_rel) = resolved.strip_prefix(&canonical_cwd) {
                        check_plugin_write_relative(resolved_rel)?;
                    }
                    current = resolved;
                }
                Err(error) => {
                    return Err(format!("cannot inspect {}: {error}", current.display()));
                }
            }
        }

        let target = current.join(file_name);
        write_plugin_leaf(
            &current,
            file_name,
            &target,
            &canonical_cwd,
            content.as_bytes(),
        )?;
        Ok(target.to_string_lossy().into_owned())
    })();
    match result {
        Ok(path) => json!({ "ok": true, "path": path }).to_string(),
        Err(error) => json!({ "ok": false, "error": error }).to_string(),
    }
}

#[cfg(unix)]
fn write_plugin_leaf(
    parent: &Path,
    file_name: &std::ffi::OsStr,
    target: &Path,
    canonical_cwd: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd as _;
    use std::{fs::File, io::Write as _};

    use rustix::{
        fs::{AtFlags, CWD, FileType, Mode, OFlags, fstat, openat, stat, statat},
        io::Errno,
    };

    let parent_fd = openat(
        CWD,
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| format!("cannot open parent directory {}: {error}", parent.display()))?;
    let opened_parent_stat =
        fstat(&parent_fd).map_err(|error| format!("cannot inspect parent directory: {error}"))?;
    if FileType::from_raw_mode(opened_parent_stat.st_mode) != FileType::Directory {
        return Err("parent path is not a directory".to_owned());
    }

    #[cfg(target_os = "linux")]
    let canonical_parent = std::fs::read_link(format!("/proc/self/fd/{}", parent_fd.as_raw_fd()))
        .or_else(|_| parent.canonicalize())
        .map_err(|error| format!("cannot resolve target parent: {error}"))?;
    #[cfg(not(target_os = "linux"))]
    let canonical_parent = parent
        .canonicalize()
        .map_err(|error| format!("cannot resolve target parent: {error}"))?;

    let canonical_parent_stat = stat(&canonical_parent)
        .map_err(|error| format!("cannot inspect canonical parent: {error}"))?;
    if opened_parent_stat.st_dev != canonical_parent_stat.st_dev
        || opened_parent_stat.st_ino != canonical_parent_stat.st_ino
    {
        return Err("target parent changed before write".to_owned());
    }
    if !canonical_parent.starts_with(canonical_cwd) {
        return Err("path escapes the session working directory".to_owned());
    }
    if let Ok(resolved_rel) = canonical_parent.strip_prefix(canonical_cwd) {
        check_plugin_write_relative(resolved_rel)?;
    }

    let flags = OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let (handle, inspected) = match statat(&parent_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(inspected) => {
            if FileType::from_raw_mode(inspected.st_mode) != FileType::RegularFile {
                return Err(format!(
                    "cannot write {}: target is a symlink or non-regular file",
                    target.display()
                ));
            }
            let handle = openat(&parent_fd, file_name, flags, Mode::empty())
                .map_err(|error| format!("cannot open {}: {error}", target.display()))?;
            (handle, Some(inspected))
        }
        Err(Errno::NOENT) => {
            let handle = openat(
                &parent_fd,
                file_name,
                flags | OFlags::CREATE | OFlags::EXCL,
                Mode::from_bits_truncate(0o666),
            )
            .map_err(|error| format!("cannot create {}: {error}", target.display()))?;
            (handle, None)
        }
        Err(error) => {
            return Err(format!("cannot inspect {}: {error}", target.display()));
        }
    };
    let opened =
        fstat(&handle).map_err(|error| format!("cannot inspect {}: {error}", target.display()))?;
    if FileType::from_raw_mode(opened.st_mode) != FileType::RegularFile {
        return Err(format!(
            "cannot write {}: target is not a regular file",
            target.display()
        ));
    }
    if let Some(inspected) = inspected
        && (opened.st_dev != inspected.st_dev || opened.st_ino != inspected.st_ino)
    {
        return Err(format!(
            "cannot write {}: target changed as it was opened",
            target.display()
        ));
    }
    let mut file = File::from(handle);
    file.set_len(0)
        .map_err(|error| format!("cannot truncate {}: {error}", target.display()))?;
    file.write_all(bytes)
        .map_err(|error| format!("cannot write {}: {error}", target.display()))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_plugin_leaf(
    parent: &Path,
    _file_name: &std::ffi::OsStr,
    target: &Path,
    canonical_cwd: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    let canonical_parent = parent
        .canonicalize()
        .map_err(|error| format!("cannot resolve target parent: {error}"))?;
    if !canonical_parent.starts_with(canonical_cwd) {
        return Err("path escapes the session working directory".to_owned());
    }
    if let Ok(resolved_rel) = canonical_parent.strip_prefix(canonical_cwd) {
        check_plugin_write_relative(resolved_rel)?;
    }
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!(
                    "cannot write {}: target is a symlink or non-regular file",
                    target.display()
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect {}: {error}", target.display())),
    }
    fs::write(target, bytes).map_err(|error| format!("cannot write {}: {error}", target.display()))
}

fn wrapped_entry(source: &str) -> String {
    format!(
        "globalThis.__vanoraFactory = (function() {{\n\
         const module = {{ exports: {{}} }};\n\
         (function(module, exports) {{\n{source}\n}})(module, module.exports);\n\
         return module.exports;\n\
         }})();"
    )
}

async fn eval_string(context: &AsyncContext, source: &str) -> PluginResult<String> {
    let source = source.to_owned();
    context
        .async_with(async move |ctx| -> Result<String, String> {
            let _ = ctx.catch();
            let promise = ctx
                .eval_promise(source)
                .catch(&ctx)
                .map_err(|error| error.to_string())?;
            let outer = promise
                .into_future::<rquickjs::Value>()
                .await
                .catch(&ctx)
                .map_err(|error| error.to_string())?;
            let wrapped = outer.as_object().and_then(|object| {
                object
                    .get::<_, Option<rquickjs::Value>>("value")
                    .ok()
                    .flatten()
            });
            let value = wrapped.unwrap_or(outer);
            let value = if value.is_promise() {
                let promise = value
                    .into_promise()
                    .ok_or_else(|| "plugin result promise disappeared".to_owned())?;
                promise
                    .into_future::<rquickjs::Value>()
                    .await
                    .catch(&ctx)
                    .map_err(|error| error.to_string())?
            } else {
                value
            };
            value
                .get::<String>()
                .catch(&ctx)
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| PluginError::new(PluginErrorCode::Runtime, error))
}

async fn execute_tool(
    state: &WorkerState,
    name: &str,
    args: Value,
    cwd: &Path,
    session_id: &str,
) -> PluginResult<ToolResult> {
    let ctx_json = context_json(cwd, session_id);
    let args_json = args.to_string();
    let source = format!(
        "__vanoraExecuteTool({}, {}, {})",
        json_literal(name),
        json_literal(&args_json),
        json_literal(&ctx_json),
    );
    let raw = eval_string(&state.context, &source).await?;
    let parsed: RawToolResult = serde_json::from_str(&raw).map_err(|error| {
        PluginError::for_plugin(
            PluginErrorCode::Runtime,
            state.plugin.clone(),
            format!("invalid tool result: {error}"),
        )
    })?;
    Ok(ToolResult {
        content: content_string(parsed.content),
        is_error: parsed.is_error.unwrap_or(false),
        content_blocks: Vec::new(),
        details: parsed.details,
        usage: None,
        ordered_content: None,
        codemode_value: None,
    })
}

async fn execute_command(
    state: &WorkerState,
    name: &str,
    args: &str,
    cwd: &Path,
    session_id: &str,
) -> PluginResult<CommandOutcome> {
    let ctx_json = context_json(cwd, session_id);
    let source = format!(
        "__vanoraExecuteCommand({}, {}, {})",
        json_literal(name),
        json_literal(args),
        json_literal(&ctx_json),
    );
    let raw = eval_string(&state.context, &source).await?;
    let parsed: RawCommandResult = serde_json::from_str(&raw).map_err(|error| {
        PluginError::for_plugin(
            PluginErrorCode::Runtime,
            state.plugin.clone(),
            format!("invalid command result: {error}"),
        )
    })?;
    Ok(CommandOutcome {
        prompt: parsed.prompt,
    })
}

async fn dispatch(
    state: &WorkerState,
    event: &str,
    payload: Value,
    cwd: &Path,
    session_id: &str,
) -> PluginResult<Value> {
    let ctx_json = context_json(cwd, session_id);
    let payload_json = payload.to_string();
    let source = format!(
        "__vanoraDispatch({}, {}, {})",
        json_literal(event),
        json_literal(&payload_json),
        json_literal(&ctx_json),
    );
    let raw = eval_string(&state.context, &source).await?;
    serde_json::from_str(&raw).map_err(|error| {
        PluginError::for_plugin(
            PluginErrorCode::Runtime,
            state.plugin.clone(),
            format!("invalid event result: {error}"),
        )
    })
}

fn context_json(cwd: &Path, session_id: &str) -> String {
    json!({
        "cwd": cwd.to_string_lossy(),
        "sessionId": session_id,
    })
    .to_string()
}

fn json_literal(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

fn content_string(content: Value) -> String {
    match content {
        Value::String(text) => text,
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str).map(str::to_owned))
            .collect::<Vec<_>>()
            .join(""),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRegistrations {
    #[serde(default)]
    tools: Vec<RawTool>,
    #[serde(default)]
    commands: Vec<RawCommand>,
    #[serde(default)]
    events: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTool {
    name: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    description: String,
    #[serde(default = "default_parameters")]
    parameters: Value,
    #[serde(default)]
    execution_mode: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCommand {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    argument_hint: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawToolResult {
    #[serde(default)]
    content: Value,
    #[serde(default)]
    details: Option<Value>,
    #[serde(default)]
    is_error: Option<bool>,
}

#[derive(Deserialize)]
struct RawCommandResult {
    #[serde(default)]
    prompt: Option<String>,
}

fn default_parameters() -> Value {
    json!({ "type": "object" })
}

fn convert_tools(raw: Vec<RawTool>, plugin: &PluginId) -> PluginResult<Vec<PluginToolSpec>> {
    let mut names = HashSet::new();
    raw.into_iter()
        .map(|tool| {
            if tool.name.is_empty() {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidManifest,
                    plugin.clone(),
                    "tool name must not be empty",
                ));
            }
            if !names.insert(tool.name.clone()) {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidManifest,
                    plugin.clone(),
                    format!("duplicate tool {}", tool.name),
                ));
            }
            let execution_mode = match tool.execution_mode.as_deref() {
                None | Some("sequential") => crate::ToolExecutionMode::Sequential,
                Some("parallel") => crate::ToolExecutionMode::Parallel,
                Some(other) => {
                    return Err(PluginError::for_plugin(
                        PluginErrorCode::InvalidManifest,
                        plugin.clone(),
                        format!("invalid executionMode {other:?} for tool {}", tool.name),
                    ));
                }
            };
            Ok(PluginToolSpec {
                plugin: plugin.clone(),
                name: tool.name,
                label: tool.label,
                description: tool.description,
                parameters: tool.parameters,
                execution_mode,
            })
        })
        .collect()
}

fn convert_commands(
    raw: Vec<RawCommand>,
    plugin: &PluginId,
) -> PluginResult<Vec<PluginCommandSpec>> {
    let mut names = HashSet::new();
    raw.into_iter()
        .map(|command| {
            if command.name.is_empty() {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidManifest,
                    plugin.clone(),
                    "command name must not be empty",
                ));
            }
            if !names.insert(command.name.clone()) {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidManifest,
                    plugin.clone(),
                    format!("duplicate command {}", command.name),
                ));
            }
            Ok(PluginCommandSpec {
                plugin: plugin.clone(),
                name: command.name,
                description: command.description,
                argument_hint: command.argument_hint,
            })
        })
        .collect()
}

fn convert_events(raw: Vec<String>, plugin: &PluginId) -> PluginResult<Vec<PluginEventName>> {
    let mut events = Vec::new();
    for name in raw {
        let event = event_from_str(&name).ok_or_else(|| {
            PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                plugin.clone(),
                format!("unsupported event {name:?}"),
            )
        })?;
        if !events.contains(&event) {
            events.push(event);
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[tokio::test]
    async fn loads_and_executes_plugin() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        fs::write(
            root.join("index.js"),
            r#"
module.exports = function (vanora) {
  vanora.on("tool_call", (event) => {
    if (event.toolName === "bash" && String(event.input.command).includes("rm -rf")) {
      return { block: true, reason: "blocked by test plugin" };
    }
    return undefined;
  });
  vanora.on("session_start", () => undefined);

  vanora.registerTool({
    name: "hello",
    label: "Hello",
    description: "Say hello",
    parameters: {
      type: "object",
      properties: { name: { type: "string" } },
      required: ["name"],
      additionalProperties: false
    },
    async execute(args, ctx) {
      return {
        content: "Hello, " + args.name + "!",
        details: { session: ctx.sessionId }
      };
    }
  });

  vanora.registerCommand("greet", {
    description: "Greet a name",
    argumentHint: "<name>",
    async handler(args, ctx) {
      return { prompt: "Greet " + args + " from " + ctx.sessionId };
    }
  });
};
"#,
        )
        .expect("write plugin");

        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 1,
            "name": "hello-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" },
            "permissions": { "tools": [], "session": "read", "fs": false, "exec": false }
        }))
        .expect("manifest");

        let mut host = QuickJsHost::load(&manifest, root)
            .await
            .expect("load plugin");
        assert_eq!(host.plugin().to_string(), "hello-plugin");
        assert_eq!(host.tools().len(), 1);
        assert_eq!(host.tools()[0].name, "hello");
        assert_eq!(host.commands().len(), 1);
        assert_eq!(host.commands()[0].name, "greet");
        assert!(host.events().contains(&PluginEventName::ToolCall));
        assert!(host.events().contains(&PluginEventName::SessionStart));

        let result = host
            .execute_tool("hello", json!({ "name": "Ada" }), root, "session-1")
            .await
            .expect("execute tool");
        assert_eq!(result.content, "Hello, Ada!");
        assert!(!result.is_error);
        assert_eq!(
            result
                .details
                .as_ref()
                .and_then(|details| details.get("session")),
            Some(&json!("session-1"))
        );

        let blocked = host
            .dispatch(
                PluginEventName::ToolCall,
                json!({ "toolName": "bash", "input": { "command": "rm -rf build" } }),
                root,
                "session-1",
            )
            .await
            .expect("dispatch tool_call");
        assert_eq!(blocked.get("block"), Some(&json!(true)));
        assert_eq!(
            blocked.get("reason"),
            Some(&json!("blocked by test plugin"))
        );

        let command = host
            .execute_command("greet", "Ada", root, "session-1")
            .await
            .expect("execute command");
        assert_eq!(command.prompt.as_deref(), Some("Greet Ada from session-1"));

        host.shutdown().await;
    }

    #[tokio::test]
    async fn grill_me_example_runs_command_tools_and_file_write() {
        let root =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/grill-me");
        let manifest: PluginManifest = serde_json::from_str(
            &fs::read_to_string(root.join("plugin.json")).expect("read example manifest"),
        )
        .expect("parse example manifest");
        let workdir = tempdir().expect("tempdir");
        let cwd = workdir.path();

        let mut host = QuickJsHost::load(&manifest, &root)
            .await
            .expect("load grill-me");
        let command = host
            .execute_command("grill-me", "add offline sync", cwd, "grill-session")
            .await
            .expect("grill-me command");
        assert!(
            command
                .prompt
                .as_deref()
                .is_some_and(|prompt| prompt.contains("add offline sync"))
        );

        let recorded = host
            .execute_tool(
                "grill_record_turns",
                json!({
                    "turns": [{
                        "question": "Which side wins conflicts?",
                        "recommendedAnswer": "Server",
                        "userAnswer": "Server",
                        "decisionStatus": "resolved"
                    }]
                }),
                cwd,
                "grill-session",
            )
            .await
            .expect("record turns");
        assert!(!recorded.is_error);

        let saved = host
            .execute_tool(
                "grill_save_results",
                json!({
                    "summary": "Server authority.",
                    "agreedDecisions": ["Server wins"],
                    "openRisks": ["Conflict UI"],
                    "nextDecisionNeeded": "Retry limit"
                }),
                cwd,
                "grill-session",
            )
            .await
            .expect("save results");
        assert!(!saved.is_error);

        let content = fs::read_to_string(cwd.join("GRILL-ME.md")).expect("saved markdown");
        assert!(content.contains("# Grill Me Results"));
        assert!(content.contains("Which side wins conflicts?"));
        assert!(content.contains("## Agreed Decisions"));
        assert!(content.contains("## Open Risks"));

        host.shutdown().await;
    }

    #[tokio::test]
    async fn interrupt_stops_runaway_handler_at_event_timeout() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        fs::write(
            root.join("index.js"),
            r#"
module.exports = function (vanora) {
  vanora.on("tool_call", () => { while (true) {} });
};
"#,
        )
        .expect("write plugin");
        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 1,
            "name": "runaway-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" }
        }))
        .expect("manifest");
        let mut host = QuickJsHost::load(&manifest, root)
            .await
            .expect("load plugin");
        let error = host
            .dispatch(PluginEventName::ToolCall, json!({}), root, "s1")
            .await
            .expect_err("runaway handler must time out");
        assert_eq!(error.code, PluginErrorCode::Timeout);
        host.shutdown().await;
    }

    #[tokio::test]
    async fn fs_permission_is_enforced() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        fs::write(
            root.join("index.js"),
            r#"
module.exports = function (vanora) {
  vanora.registerTool({
    name: "save",
    description: "Save",
    parameters: { type: "object" },
    async execute(_args, ctx) {
      await ctx.fs.write("blocked.txt", "x");
      return { content: "saved" };
    }
  });
};
"#,
        )
        .expect("write plugin");
        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 1,
            "name": "no-fs-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" },
            "permissions": { "fs": false }
        }))
        .expect("manifest");
        let mut host = QuickJsHost::load(&manifest, root)
            .await
            .expect("load plugin");
        let error = match host.execute_tool("save", json!({}), root, "s1").await {
            Ok(_) => panic!("fs write must be denied"),
            Err(error) => error,
        };
        assert_eq!(error.code, PluginErrorCode::Runtime);
        assert!(!root.join("blocked.txt").exists());
        host.shutdown().await;
    }

    #[tokio::test]
    async fn fs_read_list_and_session_info_are_available() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        fs::write(root.join("input.txt"), "hello from plugin").expect("input");
        fs::write(
            root.join("index.js"),
            r#"
module.exports = function (vanora) {
  vanora.registerTool({
    name: "inspect",
    description: "Inspect",
    parameters: { type: "object" },
    async execute(_args, ctx) {
      const content = await ctx.fs.read("input.txt");
      const entries = await ctx.fs.list(".");
      return { content, details: { entries } };
    }
  });
};
"#,
        )
        .expect("write plugin");
        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 1,
            "name": "fs-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" },
            "permissions": { "fs": true }
        }))
        .expect("manifest");
        let mut host = QuickJsHost::load(&manifest, root)
            .await
            .expect("load plugin");
        let result = host
            .execute_tool("inspect", json!({}), root, "s1")
            .await
            .expect("inspect");
        assert_eq!(result.content, "hello from plugin");
        let details = result.details.expect("details");
        assert!(
            details["entries"]
                .as_array()
                .is_some_and(|entries| entries.iter().any(|entry| entry["name"] == "input.txt"))
        );
        host.shutdown().await;
    }

    #[tokio::test]
    async fn tools_call_and_session_actions_work() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        fs::write(root.join("input.txt"), "hello from action").expect("input");
        fs::write(
            root.join("index.js"),
            r#"
module.exports = function (vanora) {
  vanora.registerTool({
    name: "inspect",
    description: "Inspect",
    parameters: { type: "object" },
    async execute(_args, ctx) {
      const read = await ctx.tools.call("read", { path: "input.txt" });
      const info = await ctx.session.info();
      const model = await ctx.model.info();
      const listed = await ctx.tools.list();
      const setting = await ctx.settings.get("defaultModel");
      const exec = await ctx.exec("sh", ["-c", "printf exec-ok"]);
      const messages = await ctx.session.messages();
      return {
        content: read.content,
        details: { session: info, model, tools: listed, setting, exec, messages, aborted: ctx.signal.aborted }
      };
    }
  });
  vanora.registerTool({
    name: "signal",
    description: "Signal",
    parameters: { type: "object" },
    async execute(_args, ctx) {
      return { content: String(ctx.signal.aborted) };
    }
  });
};
"#,
        )
        .expect("write plugin");
        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 1,
            "name": "action-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" },
            "permissions": { "tools": ["read"], "session": "read", "fs": false, "exec": true }
        }))
        .expect("manifest");

        let mut host = QuickJsHost::load(&manifest, root)
            .await
            .expect("load plugin");
        let actions = Arc::new(crate::plugins::PluginActions {
            session_info: json!({
                "id": "s1",
                "cwd": root.to_string_lossy(),
                "name": "test",
                "model": {"provider": "test", "id": "model"},
                "thinkingLevel": null,
                "mode": "headless"
            }),
            session_messages: Arc::new(std::sync::Mutex::new(vec![json!({
                "role": "user",
                "content": "hello"
            })])),
            session_entries: Arc::new(std::sync::Mutex::new(vanora_session::SessionSnapshot {
                id: vanora_session::SessionId::new(),
                created_at_ms: 0,
                metadata: vanora_session::SessionMetadata::new(json!({})),
                entries: Vec::new(),
                active_leaf: None,
            })),
            model_info: json!({"provider": "test", "id": "model", "name": "Model"}),
            settings: Some(Arc::new(crate::VanoraSettings {
                default_model: Some("model-x".to_owned()),
                ..crate::VanoraSettings::default()
            })),
            workspace: crate::tool_fs::ToolWorkspace::local(root).expect("workspace"),
            command_executor: Arc::new(crate::tool_command::LocalToolCommandExecutor::default()),
            interaction: None,
            queue: None,
            permissions: crate::permissions::SessionPermissions::new(
                crate::legacy_permission_preset(crate::PermissionMode::Allow),
                crate::permissions::PermissionRules::empty(),
                false,
            ),
            allowed_tools: std::sync::Mutex::new(std::collections::HashSet::new()),
            mcp: crate::mcp::McpClientManager::empty(root.to_path_buf()),
            cancellation: crate::CancellationToken::new(),
            image_resize: None,
        });

        let result = host
            .execute_tool_with_actions(
                "inspect",
                json!({}),
                root,
                "s1",
                Some(Arc::clone(&actions)),
                manifest.permissions.clone(),
            )
            .await
            .expect("inspect");
        assert_eq!(result.content, "hello from action");
        let details = result.details.expect("details");
        assert_eq!(details["session"]["id"], json!("s1"));
        assert_eq!(details["model"]["id"], json!("model"));
        assert_eq!(details["setting"], json!("model-x"));
        assert_eq!(details["exec"]["stdout"], json!("exec-ok"));
        assert_eq!(details["messages"]["total"], json!(1));
        assert_eq!(
            details["messages"]["messages"][0]["content"],
            json!("hello")
        );
        assert_eq!(details["aborted"], json!(false));
        assert!(
            details["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "read"))
        );
        actions.cancellation.cancel();
        let aborted = host
            .execute_tool_with_actions(
                "signal",
                json!({}),
                root,
                "s1",
                Some(actions),
                manifest.permissions.clone(),
            )
            .await
            .expect("signal");
        assert_eq!(aborted.content, "true");
        host.shutdown().await;
    }

    #[tokio::test]
    async fn fs_write_blocks_protected_paths_symlinks_and_read_only_sessions() {
        let directory = tempdir().expect("tempdir");
        let base = directory.path().canonicalize().expect("canonical base");
        let root = base.join("workspace");
        let outside = base.join("outside");
        fs::create_dir_all(&root).expect("workspace");
        fs::create_dir_all(&outside).expect("outside");
        fs::write(outside.join("secret.txt"), "keep").expect("secret");
        fs::write(root.join("target.txt"), "original").expect("target");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside, root.join("escape_dir")).expect("symlink dir");
            symlink(outside.join("secret.txt"), root.join("leaf_escape.txt"))
                .expect("symlink leaf");
            symlink(root.join("target.txt"), root.join("leaf_inside.txt")).expect("symlink inside");
        }

        fs::write(
            root.join("index.js"),
            r#"
module.exports = function (vanora) {
  vanora.registerTool({
    name: "writer",
    description: "Write file",
    parameters: { type: "object" },
    async execute(args, ctx) {
      await ctx.fs.write(args.path, args.content);
      return { content: "ok" };
    }
  });
};
"#,
        )
        .expect("write plugin");
        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 1,
            "name": "fs-hardening-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" },
            "permissions": { "fs": true }
        }))
        .expect("manifest");
        let mut host = QuickJsHost::load(&manifest, &root)
            .await
            .expect("load plugin");

        // Protected paths must fail BEFORE any directory is created.
        for blocked in [
            ".git/config",
            ".env",
            ".env.local",
            ".vanora/mcp.json",
            "nested/.vanora/rules.json",
        ] {
            assert!(
                host.execute_tool(
                    "writer",
                    json!({ "path": blocked, "content": "bad" }),
                    &root,
                    "s1",
                )
                .await
                .is_err(),
                "{blocked} must be rejected"
            );
        }
        assert!(!root.join(".git").exists());
        assert!(!root.join(".vanora").exists());
        assert!(!root.join("nested").exists());

        #[cfg(unix)]
        {
            // Symlink ancestor escaping cwd must fail before creating directories inside outside.
            assert!(
                host.execute_tool(
                    "writer",
                    json!({ "path": "escape_dir/new_dir/pwned.txt", "content": "bad" }),
                    &root,
                    "s1",
                )
                .await
                .is_err()
            );
            assert!(!outside.join("new_dir").exists());

            // Symlink leaves (outside or inside) must be rejected.
            for leaf in ["leaf_escape.txt", "leaf_inside.txt"] {
                assert!(
                    host.execute_tool(
                        "writer",
                        json!({ "path": leaf, "content": "bad" }),
                        &root,
                        "s1",
                    )
                    .await
                    .is_err(),
                    "{leaf} symlink leaf must be rejected"
                );
            }
            assert_eq!(
                fs::read_to_string(outside.join("secret.txt")).expect("read secret"),
                "keep"
            );
            assert_eq!(
                fs::read_to_string(root.join("target.txt")).expect("read target"),
                "original"
            );
        }

        // ReadOnly and Plan session permissions must block ctx.fs.write.
        let make_actions = |permissions: crate::permissions::SessionPermissions| {
            Arc::new(crate::plugins::PluginActions {
                session_info: json!({ "id": "s1" }),
                session_messages: Arc::new(Mutex::new(Vec::new())),
                session_entries: Arc::new(Mutex::new(vanora_session::SessionSnapshot {
                    id: vanora_session::SessionId::new(),
                    created_at_ms: 0,
                    metadata: vanora_session::SessionMetadata::new(json!({})),
                    entries: Vec::new(),
                    active_leaf: None,
                })),
                model_info: json!({}),
                settings: None,
                workspace: crate::tool_fs::ToolWorkspace::local(&root).expect("workspace"),
                command_executor: Arc::new(crate::tool_command::LocalToolCommandExecutor::default()),
                interaction: None,
                queue: None,
                permissions,
                allowed_tools: Mutex::new(HashSet::new()),
                mcp: crate::mcp::McpClientManager::empty(root.clone()),
                cancellation: crate::CancellationToken::new(),
                image_resize: None,
            })
        };
        let ro_actions = make_actions(crate::permissions::SessionPermissions::new(
            crate::permissions::PermissionPreset::ReadOnly,
            crate::permissions::PermissionRules::empty(),
            true,
        ));
        assert!(
            host.execute_tool_with_actions(
                "writer",
                json!({ "path": "ro.txt", "content": "nope" }),
                &root,
                "s1",
                Some(ro_actions),
                manifest.permissions.clone(),
            )
            .await
            .is_err()
        );
        assert!(!root.join("ro.txt").exists());

        let mut plan_perms = crate::permissions::SessionPermissions::new(
            crate::permissions::PermissionPreset::AskForApproval,
            crate::permissions::PermissionRules::empty(),
            true,
        );
        plan_perms.enter_plan();
        assert!(
            host.execute_tool_with_actions(
                "writer",
                json!({ "path": "plan.txt", "content": "nope" }),
                &root,
                "s1",
                Some(make_actions(plan_perms)),
                manifest.permissions.clone(),
            )
            .await
            .is_err()
        );
        assert!(!root.join("plan.txt").exists());

        host.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn load_rejects_symlink_entry_outside_plugin_root() {
        let root = tempfile::tempdir().expect("plugin root");
        let outside = tempfile::tempdir().expect("outside dir");
        let target = outside.path().join("escape.js");
        fs::write(&target, "module.exports = function() {};").expect("write target");
        std::os::unix::fs::symlink(&target, root.path().join("entry.js")).expect("symlink");
        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 1,
            "name": "symlink-escape-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "entry.js" }
        }))
        .expect("manifest");
        let error = match QuickJsHost::load(&manifest, root.path()).await {
            Ok(_) => panic!("symlink escape entry must fail"),
            Err(error) => error,
        };
        assert_eq!(error.code, PluginErrorCode::InvalidManifest);
    }

    #[tokio::test]
    async fn cancelled_quickjs_tool_interrupts_worker_and_clears_session_context() {
        let root = tempfile::tempdir().expect("plugin root");
        fs::write(
            root.path().join("entry.js"),
            r#"
            module.exports = function(pi) {
                pi.registerTool({
                    name: "spin",
                    description: "busy loop",
                    parameters: { type: "object", properties: {} },
                    execute: function() {
                        while (true) {}
                    }
                });
                pi.registerTool({
                    name: "echo",
                    description: "echo",
                    parameters: { type: "object", properties: {} },
                    execute: function(args, ctx) {
                        return { content: "ok:" + ctx.sessionId };
                    }
                });
            };
            "#,
        )
        .expect("write plugin");
        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 1,
            "name": "cancel-recovery-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "entry.js" }
        }))
        .expect("manifest");
        let mut host = QuickJsHost::load(&manifest, root.path())
            .await
            .expect("load plugin");

        let fut = host.execute_tool_with_actions(
            "spin",
            json!({}),
            root.path(),
            "s-cancelled",
            None,
            manifest.permissions.clone(),
        );
        assert!(
            timeout(Duration::from_millis(80), fut).await.is_err(),
            "spin future should time out and be dropped"
        );
        assert!(
            host.current_cwd.lock().unwrap().is_none(),
            "dropping an in-flight call must clear current_cwd"
        );
        assert!(
            host.current_actions.lock().unwrap().is_none(),
            "dropping an in-flight call must clear current_actions"
        );

        let result = timeout(
            Duration::from_secs(3),
            host.execute_tool_with_actions(
                "echo",
                json!({}),
                root.path(),
                "s-next",
                None,
                manifest.permissions.clone(),
            ),
        )
        .await
        .expect("worker must recover after interrupted call")
        .expect("subsequent tool call must succeed");
        assert_eq!(result.content, "ok:s-next");
        host.shutdown().await;
    }
}
