//! In-process QuickJS backend.
//!
//! S1 loads one plugin, collects its registrations, and executes tools,
//! commands, and event handlers. Session action bridges (`ctx.tools`,
//! `ctx.session`, `ctx.fs`, ...) are added by later slices.

use std::{
    collections::HashSet,
    fs,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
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
    current_actions: ActionBridge,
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
        let entry_path = root.join(entry);
        let source = fs::read_to_string(&entry_path).map_err(|error| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.name.clone(),
                format!("cannot read {}: {error}", entry_path.display()),
            )
        })?;
        if source.len() > MAX_SOURCE_BYTES {
            return Err(PluginError::for_plugin(
                PluginErrorCode::ResourceLimit,
                manifest.name.clone(),
                format!("entry source exceeds {MAX_SOURCE_BYTES} bytes"),
            ));
        }

        let plugin = PluginId::from(manifest.name.clone());
        let interrupt = Arc::new(AtomicBool::new(false));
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
        let (sender, receiver) = mpsc::channel();
        let worker_interrupt = Arc::clone(&interrupt);
        let thread = thread::Builder::new()
            .name(format!("vanora-plugin-{}", manifest.name))
            .spawn(move || worker_loop(receiver, worker_interrupt))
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
            current_actions,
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
        *self
            .current_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            actions.map(|actions| (actions, permissions));
        let result = self.execute_tool_inner(name, args, cwd, session_id).await;
        *self
            .current_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        result
    }

    async fn execute_tool_inner(
        &self,
        name: &str,
        args: Value,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<ToolResult> {
        let (reply, response) = oneshot::channel();
        self.sender
            .send(Command::ExecuteTool {
                name: name.to_owned(),
                args,
                cwd: cwd.to_path_buf(),
                session_id: session_id.to_owned(),
                reply,
            })
            .map_err(|_| self.worker_gone())?;
        self.wait_for(response, TOOL_TIMEOUT, "tool execution")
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
        *self
            .current_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            actions.map(|actions| (actions, permissions));
        let result = self
            .execute_command_inner(name, args, cwd, session_id)
            .await;
        *self
            .current_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        result
    }

    async fn execute_command_inner(
        &self,
        name: &str,
        args: &str,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<CommandOutcome> {
        let (reply, response) = oneshot::channel();
        self.sender
            .send(Command::Run {
                name: name.to_owned(),
                args: args.to_owned(),
                cwd: cwd.to_path_buf(),
                session_id: session_id.to_owned(),
                reply,
            })
            .map_err(|_| self.worker_gone())?;
        self.wait_for(response, COMMAND_TIMEOUT, "command execution")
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
        *self
            .current_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            actions.map(|actions| (actions, permissions));
        let result = self.dispatch_inner(event, payload, cwd, session_id).await;
        *self
            .current_actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        result
    }

    async fn dispatch_inner(
        &self,
        event: PluginEventName,
        payload: Value,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<Value> {
        let (reply, response) = oneshot::channel();
        self.sender
            .send(Command::Dispatch {
                event: event_name(event).to_owned(),
                payload,
                cwd: cwd.to_path_buf(),
                session_id: session_id.to_owned(),
                reply,
            })
            .map_err(|_| self.worker_gone())?;
        self.wait_for(response, EVENT_TIMEOUT, "event dispatch")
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
    ) -> PluginResult<T> {
        match timeout(deadline, response).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(self.worker_gone()),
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
        reply: oneshot::Sender<PluginResult<Registrations>>,
    },
    ExecuteTool {
        name: String,
        args: Value,
        cwd: PathBuf,
        session_id: String,
        reply: oneshot::Sender<PluginResult<ToolResult>>,
    },
    Run {
        name: String,
        args: String,
        cwd: PathBuf,
        session_id: String,
        reply: oneshot::Sender<PluginResult<CommandOutcome>>,
    },
    Dispatch {
        event: String,
        payload: Value,
        cwd: PathBuf,
        session_id: String,
        reply: oneshot::Sender<PluginResult<Value>>,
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

fn worker_loop(receiver: mpsc::Receiver<Command>, interrupt: Arc<AtomicBool>) {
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
        interrupt.store(false, Ordering::Release);
        runtime.block_on(handle_command(command, &mut state, &interrupt));
    }
}

async fn handle_command(
    command: Command,
    state: &mut Option<WorkerState>,
    interrupt: &Arc<AtomicBool>,
) {
    match command {
        Command::Load {
            manifest,
            root,
            source,
            action_sender,
            current_actions,
            reply,
        } => {
            let result = load_state(
                &manifest,
                &root,
                &source,
                interrupt,
                &action_sender,
                &current_actions,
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
            name,
            args,
            cwd,
            session_id,
            reply,
        } => {
            let result = match state.as_ref() {
                Some(state) => execute_tool(state, &name, args, &cwd, &session_id).await,
                None => Err(PluginError::new(
                    PluginErrorCode::InvalidState,
                    "plugin is not loaded",
                )),
            };
            let _ = reply.send(result);
        }
        Command::Run {
            name,
            args,
            cwd,
            session_id,
            reply,
        } => {
            let result = match state.as_ref() {
                Some(state) => execute_command(state, &name, &args, &cwd, &session_id).await,
                None => Err(PluginError::new(
                    PluginErrorCode::InvalidState,
                    "plugin is not loaded",
                )),
            };
            let _ = reply.send(result);
        }
        Command::Dispatch {
            event,
            payload,
            cwd,
            session_id,
            reply,
        } => {
            let result = match state.as_ref() {
                Some(state) => dispatch(state, &event, payload, &cwd, &session_id).await,
                None => Err(PluginError::new(
                    PluginErrorCode::InvalidState,
                    "plugin is not loaded",
                )),
            };
            let _ = reply.send(result);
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
            let action = Function::new(
                ctx.clone(),
                move |method: String, params_json: String| -> String {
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
                    match response.recv() {
                        Ok(Ok(value)) => json!({ "ok": true, "value": value }).to_string(),
                        Ok(Err(error)) => json!({
                            "ok": false,
                            "error": error.to_string()
                        })
                        .to_string(),
                        Err(_) => json!({
                            "ok": false,
                            "error": "plugin action worker exited"
                        })
                        .to_string(),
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
            let fs_write = Function::new(
                ctx.clone(),
                move |path: String, content: String, cwd: String| {
                    write_plugin_file(&path, &content, &cwd, fs_enabled)
                },
            )
            .map_err(|error| format!("create fs bridge: {error}"))?;
            let fs_read = Function::new(ctx.clone(), move |path: String, cwd: String| {
                read_plugin_file(&path, &cwd, fs_enabled)
            })
            .map_err(|error| format!("create fs read bridge: {error}"))?;
            let fs_list = Function::new(ctx.clone(), move |path: String, cwd: String| {
                list_plugin_file(&path, &cwd, fs_enabled)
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

fn read_plugin_file(path: &str, cwd: &str, enabled: bool) -> String {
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

fn list_plugin_file(path: &str, cwd: &str, enabled: bool) -> String {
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

fn resolve_plugin_path(path: &str, cwd: &str) -> Result<PathBuf, String> {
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
    let cwd = PathBuf::from(cwd)
        .canonicalize()
        .map_err(|error| format!("cannot resolve session cwd: {error}"))?;
    let target = cwd.join(path);
    let target = target
        .canonicalize()
        .map_err(|error| format!("cannot resolve {}: {error}", target.display()))?;
    if !target.starts_with(&cwd) {
        return Err("path escapes the session working directory".to_owned());
    }
    Ok(target)
}

fn write_plugin_file(path: &str, content: &str, cwd: &str, enabled: bool) -> String {
    let result = (|| -> Result<String, String> {
        if !enabled {
            return Err("permission_denied: plugin did not request fs permission".to_owned());
        }
        if content.len() > 16 * 1024 * 1024 {
            return Err("file exceeds the 16 MiB plugin limit".to_owned());
        }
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
        let cwd = PathBuf::from(cwd)
            .canonicalize()
            .map_err(|error| format!("cannot resolve session cwd: {error}"))?;
        let target = cwd.join(path);
        if let Some(parent) = target.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        let parent = target
            .parent()
            .ok_or_else(|| "target has no parent".to_owned())?
            .canonicalize()
            .map_err(|error| format!("cannot resolve target parent: {error}"))?;
        if !parent.starts_with(&cwd) {
            return Err("path escapes the session working directory".to_owned());
        }
        fs::write(&target, content)
            .map_err(|error| format!("cannot write {}: {error}", target.display()))?;
        Ok(target.to_string_lossy().into_owned())
    })();
    match result {
        Ok(path) => json!({ "ok": true, "path": path }).to_string(),
        Err(error) => json!({ "ok": false, "error": error }).to_string(),
    }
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
            let promise = ctx
                .eval_promise(source)
                .map_err(|error| error.to_string())?;
            let outer = promise
                .into_future::<rquickjs::Value>()
                .await
                .catch(&ctx)
                .map_err(|error| error.throw(&ctx).to_string())?;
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
                    .map_err(|error| error.throw(&ctx).to_string())?
            } else {
                value
            };
            value.get::<String>().map_err(|error| error.to_string())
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
}
