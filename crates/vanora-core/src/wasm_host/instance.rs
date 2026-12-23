//! Dedicated worker-thread Wasm plugin host with resource limits, preemptive
//! epoch deadlines, host I/O epoch pausing, and trap recovery.

use std::{
    future::Future,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use tokio::{
    runtime::{Handle as TokioHandle, Runtime as TokioRuntime},
    sync::oneshot,
};
use wasmtime::{
    Error as WasmtimeError, ResourceLimiter, Store, StoreLimitsBuilder, Trap, UpdateDeadline,
    component::{Component, HasSelf, Linker},
};

use crate::runtime::CancellationToken;
use crate::wasm_host::{
    bindings::{
        VanoraPlugin, WitContextItemMeta, WitHttpRequest, WitHttpResponse, WitPluginError,
        WitQueueMode, WitSessionCtx, vanora,
    },
    callbacks::{
        ContextItemMeta, ContextProjectionPatch, HostBridge, HostHttpRequest, NoopHostBridge,
        SessionCtx, WasmError, WasmErrorCode, WasmResult,
    },
    engine::{CacheStatus, WasmEngine},
    kv::PluginKvStore,
};

/// Default linear memory ceiling for backend plugins (`64 MiB`).
pub const DEFAULT_BACKEND_MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;

/// Default linear memory ceiling for TUI plugins (`16 MiB`).
pub const DEFAULT_TUI_MAX_MEMORY_BYTES: usize = 16 * 1024 * 1024;

/// Default Wasm table element ceiling (`10,000` elements).
pub const DEFAULT_MAX_TABLE_ELEMENTS: usize = 10_000;

/// Default maximum queued worker calls before shedding load.
pub const DEFAULT_MAX_QUEUED_CALLS: usize = 64;

/// CPU time a cancelled call still gets. A guest that returns within it keeps
/// its instance, while a trap would discard everything the guest remembers.
const CANCEL_GRACE: Duration = Duration::from_millis(500);

/// Memory, table, and queue limits enforced on a [`WasmPluginHost`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WasmResourceLimits {
    pub max_memory_bytes: usize,
    pub max_table_elements: usize,
    pub max_queued_calls: usize,
}

impl WasmResourceLimits {
    /// Standard limits for backend runtime plugins (`64 MiB` memory, `10,000` table elements).
    pub const fn backend_default() -> Self {
        Self {
            max_memory_bytes: DEFAULT_BACKEND_MAX_MEMORY_BYTES,
            max_table_elements: DEFAULT_MAX_TABLE_ELEMENTS,
            max_queued_calls: DEFAULT_MAX_QUEUED_CALLS,
        }
    }

    /// Stricter limits for TUI frontend plugins (`16 MiB` memory, `10,000` table elements).
    pub const fn tui_default() -> Self {
        Self {
            max_memory_bytes: DEFAULT_TUI_MAX_MEMORY_BYTES,
            max_table_elements: DEFAULT_MAX_TABLE_ELEMENTS,
            max_queued_calls: DEFAULT_MAX_QUEUED_CALLS,
        }
    }
}

impl Default for WasmResourceLimits {
    fn default() -> Self {
        Self::backend_default()
    }
}

/// Per-export CPU execution budgets enforced via Wasmtime epoch deadlines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WasmCallTimeouts {
    /// `tui-init` and `tui-update` (`40ms` default).
    pub tui: Duration,
    /// `on-hook` and `on-context-build` (`5s` default).
    pub hook: Duration,
    /// `activate`, `on-config-change`, and `shutdown` (`10s` default).
    pub lifecycle: Duration,
    /// `execute-tool`, `execute-command`, `invoke-seam`, and `handle-service` (`60s` default).
    pub execution: Duration,
}

impl Default for WasmCallTimeouts {
    fn default() -> Self {
        Self {
            tui: Duration::from_millis(40),
            hook: Duration::from_secs(5),
            lifecycle: Duration::from_secs(10),
            execution: Duration::from_secs(60),
        }
    }
}

/// Guest export categories mapped to their [`WasmCallTimeouts`] budget.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallKind {
    Activate,
    OnConfigChange,
    Shutdown,
    ExecuteTool,
    ExecuteCommand,
    OnHook,
    OnContextBuild,
    HandleService,
    InvokeSeam,
    TuiInit,
    TuiUpdate,
}

impl CallKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Activate => "activate",
            Self::OnConfigChange => "on-config-change",
            Self::Shutdown => "shutdown",
            Self::ExecuteTool => "execute-tool",
            Self::ExecuteCommand => "execute-command",
            Self::OnHook => "on-hook",
            Self::OnContextBuild => "on-context-build",
            Self::HandleService => "handle-service",
            Self::InvokeSeam => "invoke-seam",
            Self::TuiInit => "tui-init",
            Self::TuiUpdate => "tui-update",
        }
    }

    pub const fn timeout(self, timeouts: &WasmCallTimeouts) -> Duration {
        match self {
            Self::TuiInit | Self::TuiUpdate => timeouts.tui,
            Self::OnHook | Self::OnContextBuild => timeouts.hook,
            Self::Activate | Self::OnConfigChange | Self::Shutdown => timeouts.lifecycle,
            Self::ExecuteTool | Self::ExecuteCommand | Self::HandleService | Self::InvokeSeam => {
                timeouts.execution
            }
        }
    }
}

/// Configuration for loading and running a [`WasmPluginHost`].
#[derive(Clone)]
pub struct WasmPluginHostConfig {
    pub plugin_id: String,
    pub config_json: String,
    pub limits: WasmResourceLimits,
    pub timeouts: WasmCallTimeouts,
    pub bridge: Arc<dyn HostBridge>,
    pub kv_store: Option<Arc<PluginKvStore>>,
    /// When `true` (default), if a Wasm trap taints the component instance, the worker
    /// automatically instantiates a fresh `Store` on the next call.
    pub auto_recover_on_trap: bool,
}

impl WasmPluginHostConfig {
    pub fn new(plugin_id: impl Into<String>) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            config_json: "{}".to_owned(),
            limits: WasmResourceLimits::backend_default(),
            timeouts: WasmCallTimeouts::default(),
            bridge: Arc::new(NoopHostBridge),
            kv_store: None,
            auto_recover_on_trap: true,
        }
    }

    /// Convenience constructor configured with TUI memory limits (`16 MiB`).
    pub fn for_tui(plugin_id: impl Into<String>) -> Self {
        Self {
            limits: WasmResourceLimits::tui_default(),
            ..Self::new(plugin_id)
        }
    }

    pub fn with_config_json(mut self, config_json: impl Into<String>) -> Self {
        self.config_json = config_json.into();
        self
    }

    pub fn with_limits(mut self, limits: WasmResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn with_timeouts(mut self, timeouts: WasmCallTimeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    pub fn with_bridge(mut self, bridge: Arc<dyn HostBridge>) -> Self {
        self.bridge = bridge;
        self
    }

    pub fn with_kv_store(mut self, kv_store: Arc<PluginKvStore>) -> Self {
        self.kv_store = Some(kv_store);
        self
    }

    pub fn with_auto_recover_on_trap(mut self, enabled: bool) -> Self {
        self.auto_recover_on_trap = enabled;
        self
    }
}

// The worker owns the permit through completion even if an async caller stops waiting.
enum ReplySender<T> {
    Async(oneshot::Sender<T>, QueuePermit),
    Sync(mpsc::SyncSender<T>, QueuePermit),
}

impl<T> ReplySender<T> {
    fn is_closed(&self) -> bool {
        matches!(self, Self::Async(reply, _) if reply.is_closed())
    }

    fn send(self, value: T) {
        match self {
            Self::Async(tx, permit) => {
                drop(permit);
                let _ = tx.send(value);
            }
            Self::Sync(tx, permit) => {
                drop(permit);
                let _ = tx.send(value);
            }
        }
    }
}

enum GuestCall {
    Activate {
        config_json: String,
        bridge: Option<Arc<dyn HostBridge>>,
        reply: ReplySender<WasmResult<String>>,
    },
    OnConfigChange {
        config_json: String,
        bridge: Option<Arc<dyn HostBridge>>,
        reply: ReplySender<WasmResult<()>>,
    },
    Shutdown {
        bridge: Option<Arc<dyn HostBridge>>,
        reply: ReplySender<WasmResult<()>>,
    },
    ExecuteTool {
        name: String,
        input_json: String,
        ctx: SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
        reply: ReplySender<WasmResult<String>>,
    },
    ExecuteCommand {
        name: String,
        args: String,
        ctx: SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
        reply: ReplySender<WasmResult<String>>,
    },
    OnHook {
        event: String,
        payload_json: String,
        ctx: SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
        reply: ReplySender<WasmResult<String>>,
    },
    OnContextBuild {
        items: Vec<ContextItemMeta>,
        ctx: SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
        reply: ReplySender<WasmResult<ContextProjectionPatch>>,
    },
    HandleService {
        service: String,
        method: String,
        payload_json: String,
        bridge: Option<Arc<dyn HostBridge>>,
        deadline: Option<Instant>,
        reply: ReplySender<WasmResult<String>>,
    },
    InvokeSeam {
        seam: String,
        op: String,
        payload_json: String,
        ctx: SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
        reply: ReplySender<WasmResult<String>>,
    },
    TuiInit {
        panel_id: String,
        args: String,
        ctx: SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
        reply: ReplySender<WasmResult<String>>,
    },
    TuiUpdate {
        panel_id: String,
        event_json: String,
        state_json: String,
        ctx: SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
        reply: ReplySender<WasmResult<String>>,
    },
    SetDefaultBridge {
        bridge: Arc<dyn HostBridge>,
        reply: ReplySender<()>,
    },
    Terminate,
}

/// What a guest call shares with the caller that waits for it.
#[derive(Clone, Default)]
struct CallScope {
    /// Runs the host callbacks of the call. A synchronous caller has none.
    runtime: Option<TokioHandle>,
    /// Ends the call together with the host callback it waits for.
    cancelled: CancellationToken,
}

impl CallScope {
    fn for_async_caller() -> Self {
        Self {
            runtime: TokioHandle::try_current().ok(),
            ..Self::default()
        }
    }
}

/// Cancels a guest call once its caller stops waiting for it.
struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// The call on the worker thread, as far as others may end it.
#[derive(Default)]
struct RunningCall {
    cancelled: CancellationToken,
    /// The host is being dropped, so calls that still wait must not run.
    closed: bool,
}

/// Loaded Wasm Component Model plugin executing on a dedicated OS worker thread.
pub struct WasmPluginHost {
    plugin_id: String,
    cache_status: CacheStatus,
    cache_key: String,
    max_queued_calls: usize,
    queued_calls: Arc<AtomicUsize>,
    running: Arc<Mutex<RunningCall>>,
    recovery_count: Arc<AtomicU64>,
    healthy: Arc<AtomicBool>,
    execution_timeout: Duration,
    // Reserve and enqueue under one lock so a best-effort call cannot slip
    // behind a concurrent ordinary call after observing an idle worker.
    sender: Mutex<mpsc::Sender<(CallScope, GuestCall)>>,
    worker_thread: Option<JoinHandle<()>>,
}

struct QueuePermit {
    counter: Arc<AtomicUsize>,
}

impl Drop for QueuePermit {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

impl WasmPluginHost {
    /// Compiles (or loads from AOT cache) `wasm_bytes` on the shared global [`WasmEngine`]
    /// and spawns a dedicated worker thread hosting the instantiated component.
    pub fn load(
        wasm_bytes: &[u8],
        cache_dir: Option<&Path>,
        config: WasmPluginHostConfig,
    ) -> WasmResult<Self> {
        Self::load_with_engine(WasmEngine::global(), wasm_bytes, cache_dir, config)
    }

    /// Compiles (or loads from AOT cache) `wasm_bytes` on a specific [`WasmEngine`]
    /// and spawns a dedicated worker thread hosting the instantiated component.
    pub fn load_with_engine(
        engine: &WasmEngine,
        wasm_bytes: &[u8],
        cache_dir: Option<&Path>,
        config: WasmPluginHostConfig,
    ) -> WasmResult<Self> {
        let compiled = engine.load_component(wasm_bytes, cache_dir)?;
        Self::from_compiled(engine, compiled, config)
    }

    /// Spawns a dedicated worker thread from an already-compiled [`CompiledPlugin`](crate::wasm_host::engine::CompiledPlugin).
    pub fn from_compiled(
        engine: &WasmEngine,
        compiled: crate::wasm_host::engine::CompiledPlugin,
        config: WasmPluginHostConfig,
    ) -> WasmResult<Self> {
        let plugin_id = config.plugin_id.clone();
        let cache_status = compiled.cache_status;
        let cache_key = compiled.cache_key;
        let max_queued_calls = config.limits.max_queued_calls.max(1);
        let execution_timeout = config.timeouts.execution;
        let queued_calls = Arc::new(AtomicUsize::new(0));
        let running = Arc::new(Mutex::new(RunningCall::default()));
        let recovery_count = Arc::new(AtomicU64::new(0));
        let healthy = Arc::new(AtomicBool::new(true));

        let (sender, receiver) = mpsc::channel();
        let (init_tx, init_rx) = mpsc::sync_channel::<WasmResult<()>>(1);

        let engine_clone = engine.clone();
        let component = compiled.component;
        let running_for_worker = Arc::clone(&running);
        let recovery_for_worker = Arc::clone(&recovery_count);
        let healthy_for_worker = Arc::clone(&healthy);

        let thread_name = format!("vanora-wasm-{}", config.plugin_id);
        let worker_thread = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                worker_main(
                    engine_clone,
                    component,
                    config,
                    receiver,
                    init_tx,
                    running_for_worker,
                    recovery_for_worker,
                    healthy_for_worker,
                );
            })
            .map_err(|err| {
                WasmError::runtime_error(format!(
                    "failed to spawn Wasm plugin worker thread: {err}"
                ))
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                plugin_id,
                cache_status,
                cache_key,
                max_queued_calls,
                queued_calls,
                running,
                recovery_count,
                healthy,
                execution_timeout,
                sender: Mutex::new(sender),
                worker_thread: Some(worker_thread),
            }),
            Ok(Err(err)) => {
                let _ = worker_thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = worker_thread.join();
                Err(WasmError::runtime_error(
                    "Wasm plugin worker terminated unexpectedly during initialization",
                ))
            }
        }
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub const fn cache_status(&self) -> CacheStatus {
        self.cache_status
    }

    pub fn cache_key(&self) -> &str {
        &self.cache_key
    }

    /// Returns `true` when the active `Store` is intact (not awaiting trap recovery).
    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    /// Number of times the worker automatically recreated a fresh `Store` after a Wasm trap.
    pub fn recovery_count(&self) -> u64 {
        self.recovery_count.load(Ordering::Acquire)
    }

    /// Signals cooperative/preemptive cancellation of any currently executing Wasm call.
    ///
    /// Dropping the future of an asynchronous call cancels that call as well.
    pub fn abort_current_call(&self) {
        self.lock_running().cancelled.cancel();
    }

    /// Updates the default [`HostBridge`] used when per-call overrides are not supplied.
    pub async fn set_default_bridge(&self, bridge: Arc<dyn HostBridge>) -> WasmResult<()> {
        let scope = CallScope::default();
        self.enqueue_async(scope, |reply| GuestCall::SetDefaultBridge { bridge, reply })?
            .await
            .map_err(|_| self.worker_gone())
    }

    /// Synchronous counterpart to [`Self::set_default_bridge`].
    pub fn set_default_bridge_sync(&self, bridge: Arc<dyn HostBridge>) -> WasmResult<()> {
        self.enqueue_sync(|reply| GuestCall::SetDefaultBridge { bridge, reply })?
            .recv()
            .map_err(|_| self.worker_gone())
    }

    pub async fn activate(&self, config_json: &str) -> WasmResult<String> {
        self.activate_with_bridge(config_json, None).await
    }

    pub async fn activate_with_bridge(
        &self,
        config_json: &str,
        bridge: Option<Arc<dyn HostBridge>>,
    ) -> WasmResult<String> {
        let config_json = config_json.to_owned();
        self.dispatch_async(|reply| GuestCall::Activate {
            config_json,
            bridge,
            reply,
        })
        .await
    }

    pub fn activate_sync(&self, config_json: &str) -> WasmResult<String> {
        let config_json = config_json.to_owned();
        self.dispatch_sync(|reply| GuestCall::Activate {
            config_json,
            bridge: None,
            reply,
        })
    }

    pub async fn on_config_change(&self, config_json: &str) -> WasmResult<()> {
        self.on_config_change_with_bridge(config_json, None).await
    }

    pub async fn on_config_change_with_bridge(
        &self,
        config_json: &str,
        bridge: Option<Arc<dyn HostBridge>>,
    ) -> WasmResult<()> {
        let config_json = config_json.to_owned();
        self.dispatch_async(|reply| GuestCall::OnConfigChange {
            config_json,
            bridge,
            reply,
        })
        .await
    }

    pub fn on_config_change_sync(&self, config_json: &str) -> WasmResult<()> {
        let config_json = config_json.to_owned();
        self.dispatch_sync(|reply| GuestCall::OnConfigChange {
            config_json,
            bridge: None,
            reply,
        })
    }

    pub async fn execute_tool(
        &self,
        name: &str,
        input_json: &str,
        ctx: &SessionCtx,
    ) -> WasmResult<String> {
        self.execute_tool_with_bridge(name, input_json, ctx, None)
            .await
    }

    pub async fn execute_tool_with_bridge(
        &self,
        name: &str,
        input_json: &str,
        ctx: &SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
    ) -> WasmResult<String> {
        let name = name.to_owned();
        let input_json = input_json.to_owned();
        let ctx = ctx.clone();
        self.dispatch_async(|reply| GuestCall::ExecuteTool {
            name,
            input_json,
            ctx,
            bridge,
            reply,
        })
        .await
    }

    pub async fn execute_command(
        &self,
        name: &str,
        args: &str,
        ctx: &SessionCtx,
    ) -> WasmResult<String> {
        self.execute_command_with_bridge(name, args, ctx, None)
            .await
    }

    pub async fn execute_command_with_bridge(
        &self,
        name: &str,
        args: &str,
        ctx: &SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
    ) -> WasmResult<String> {
        let name = name.to_owned();
        let args = args.to_owned();
        let ctx = ctx.clone();
        self.dispatch_async(|reply| GuestCall::ExecuteCommand {
            name,
            args,
            ctx,
            bridge,
            reply,
        })
        .await
    }

    pub async fn on_hook(
        &self,
        event: &str,
        payload_json: &str,
        ctx: &SessionCtx,
    ) -> WasmResult<String> {
        self.on_hook_with_bridge(event, payload_json, ctx, None)
            .await
    }

    pub async fn on_hook_with_bridge(
        &self,
        event: &str,
        payload_json: &str,
        ctx: &SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
    ) -> WasmResult<String> {
        let event = event.to_owned();
        let payload_json = payload_json.to_owned();
        let ctx = ctx.clone();
        self.dispatch_async(|reply| GuestCall::OnHook {
            event,
            payload_json,
            ctx,
            bridge,
            reply,
        })
        .await
    }

    pub async fn on_context_build(
        &self,
        items: &[ContextItemMeta],
        ctx: &SessionCtx,
    ) -> WasmResult<ContextProjectionPatch> {
        self.on_context_build_with_bridge(items, ctx, None).await
    }

    pub async fn on_context_build_with_bridge(
        &self,
        items: &[ContextItemMeta],
        ctx: &SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
    ) -> WasmResult<ContextProjectionPatch> {
        let items = items.to_vec();
        let ctx = ctx.clone();
        self.dispatch_async(|reply| GuestCall::OnContextBuild {
            items,
            ctx,
            bridge,
            reply,
        })
        .await
    }

    pub async fn handle_service(
        &self,
        service: &str,
        method: &str,
        payload_json: &str,
    ) -> WasmResult<String> {
        self.handle_service_with_bridge(service, method, payload_json, None)
            .await
    }

    pub async fn handle_service_with_bridge(
        &self,
        service: &str,
        method: &str,
        payload_json: &str,
        bridge: Option<Arc<dyn HostBridge>>,
    ) -> WasmResult<String> {
        let service = service.to_owned();
        let method = method.to_owned();
        let payload_json = payload_json.to_owned();
        self.dispatch_async(|reply| GuestCall::HandleService {
            service,
            method,
            payload_json,
            bridge,
            deadline: None,
            reply,
        })
        .await
    }

    /// Tries a service on an idle, healthy worker, with a caller deadline and
    /// an epoch execution limit. Best-effort calls don't trigger recovery. A
    /// running host callback keeps its worker slot even if the caller times out.
    pub async fn try_handle_service(
        &self,
        service: &str,
        method: &str,
        payload_json: &str,
        bridge: Arc<dyn HostBridge>,
        budget: Duration,
    ) -> WasmResult<String> {
        let budget = budget.min(self.execution_timeout);
        if budget.is_zero() {
            return Err(WasmError::timeout("best-effort service budget is zero"));
        }
        let deadline = Instant::now()
            .checked_add(budget)
            .ok_or_else(|| WasmError::invalid_params("best-effort service budget is too large"))?;
        let busy = || WasmError::resource_limit("Wasm service worker is busy");
        let rx = {
            let sender = self.sender.try_lock().map_err(|_| busy())?;
            self.queued_calls
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| busy())?;
            let permit = QueuePermit {
                counter: Arc::clone(&self.queued_calls),
            };
            if !self.is_healthy() {
                return Err(WasmError::runtime_error(
                    "Wasm service worker needs recovery",
                ));
            }
            let (tx, rx) = oneshot::channel();
            let call = GuestCall::HandleService {
                service: service.to_owned(),
                method: method.to_owned(),
                payload_json: payload_json.to_owned(),
                bridge: Some(bridge),
                deadline: Some(deadline),
                reply: ReplySender::Async(tx, permit),
            };
            sender
                .send((CallScope::for_async_caller(), call))
                .map_err(|_| self.worker_gone())?;
            rx
        };
        tokio::time::timeout_at(deadline.into(), rx)
            .await
            .map_err(|_| {
                WasmError::timeout("best-effort service did not reply before its deadline")
            })?
            .map_err(|_| self.worker_gone())?
    }

    pub async fn invoke_seam(
        &self,
        seam: &str,
        op: &str,
        payload_json: &str,
        ctx: &SessionCtx,
    ) -> WasmResult<String> {
        self.invoke_seam_with_bridge(seam, op, payload_json, ctx, None)
            .await
    }

    pub async fn invoke_seam_with_bridge(
        &self,
        seam: &str,
        op: &str,
        payload_json: &str,
        ctx: &SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
    ) -> WasmResult<String> {
        let seam = seam.to_owned();
        let op = op.to_owned();
        let payload_json = payload_json.to_owned();
        let ctx = ctx.clone();
        self.dispatch_async(|reply| GuestCall::InvokeSeam {
            seam,
            op,
            payload_json,
            ctx,
            bridge,
            reply,
        })
        .await
    }

    pub async fn tui_init(
        &self,
        panel_id: &str,
        args: &str,
        ctx: &SessionCtx,
    ) -> WasmResult<String> {
        self.tui_init_with_bridge(panel_id, args, ctx, None).await
    }

    pub async fn tui_init_with_bridge(
        &self,
        panel_id: &str,
        args: &str,
        ctx: &SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
    ) -> WasmResult<String> {
        let panel_id = panel_id.to_owned();
        let args = args.to_owned();
        let ctx = ctx.clone();
        self.dispatch_async(|reply| GuestCall::TuiInit {
            panel_id,
            args,
            ctx,
            bridge,
            reply,
        })
        .await
    }

    /// Synchronous `tui-init` invocation safe to call from `vanora-tui` render/event loops
    /// even when running inside a Tokio runtime.
    pub fn tui_init_sync(
        &self,
        panel_id: &str,
        args: &str,
        ctx: &SessionCtx,
    ) -> WasmResult<String> {
        self.tui_init_sync_with_bridge(panel_id, args, ctx, None)
    }

    pub fn tui_init_sync_with_bridge(
        &self,
        panel_id: &str,
        args: &str,
        ctx: &SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
    ) -> WasmResult<String> {
        let panel_id = panel_id.to_owned();
        let args = args.to_owned();
        let ctx = ctx.clone();
        self.dispatch_sync(|reply| GuestCall::TuiInit {
            panel_id,
            args,
            ctx,
            bridge,
            reply,
        })
    }

    pub async fn tui_update(
        &self,
        panel_id: &str,
        event_json: &str,
        state_json: &str,
        ctx: &SessionCtx,
    ) -> WasmResult<String> {
        self.tui_update_with_bridge(panel_id, event_json, state_json, ctx, None)
            .await
    }

    pub async fn tui_update_with_bridge(
        &self,
        panel_id: &str,
        event_json: &str,
        state_json: &str,
        ctx: &SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
    ) -> WasmResult<String> {
        let panel_id = panel_id.to_owned();
        let event_json = event_json.to_owned();
        let state_json = state_json.to_owned();
        let ctx = ctx.clone();
        self.dispatch_async(|reply| GuestCall::TuiUpdate {
            panel_id,
            event_json,
            state_json,
            ctx,
            bridge,
            reply,
        })
        .await
    }

    /// Synchronous `tui-update` invocation safe to call from `vanora-tui` render/event loops.
    pub fn tui_update_sync(
        &self,
        panel_id: &str,
        event_json: &str,
        state_json: &str,
        ctx: &SessionCtx,
    ) -> WasmResult<String> {
        self.tui_update_sync_with_bridge(panel_id, event_json, state_json, ctx, None)
    }

    pub fn tui_update_sync_with_bridge(
        &self,
        panel_id: &str,
        event_json: &str,
        state_json: &str,
        ctx: &SessionCtx,
        bridge: Option<Arc<dyn HostBridge>>,
    ) -> WasmResult<String> {
        let panel_id = panel_id.to_owned();
        let event_json = event_json.to_owned();
        let state_json = state_json.to_owned();
        let ctx = ctx.clone();
        self.dispatch_sync(|reply| GuestCall::TuiUpdate {
            panel_id,
            event_json,
            state_json,
            ctx,
            bridge,
            reply,
        })
    }

    /// Invokes the guest `shutdown()` export and cleanly terminates the worker thread.
    pub async fn shutdown(&mut self) -> WasmResult<()> {
        let result = self
            .dispatch_async(|reply| GuestCall::Shutdown {
                bridge: None,
                reply,
            })
            .await;
        self.send_terminate();
        if let Some(handle) = self.worker_thread.take() {
            let _ = tokio::task::spawn_blocking(move || handle.join()).await;
        }
        result
    }

    /// Synchronous counterpart to [`Self::shutdown`].
    pub fn shutdown_sync(&mut self) -> WasmResult<()> {
        let result = self.dispatch_sync(|reply| GuestCall::Shutdown {
            bridge: None,
            reply,
        });
        self.send_terminate();
        if let Some(handle) = self.worker_thread.take() {
            let _ = handle.join();
        }
        result
    }

    async fn dispatch_async<T, F>(&self, build_cmd: F) -> WasmResult<T>
    where
        F: FnOnce(ReplySender<WasmResult<T>>) -> GuestCall,
    {
        let scope = CallScope::for_async_caller();
        let _cancel = CancelOnDrop(scope.cancelled.clone());
        self.enqueue_async(scope, build_cmd)?
            .await
            .map_err(|_| self.worker_gone())?
    }

    fn dispatch_sync<T, F>(&self, build_cmd: F) -> WasmResult<T>
    where
        F: FnOnce(ReplySender<WasmResult<T>>) -> GuestCall,
    {
        self.enqueue_sync(build_cmd)?
            .recv()
            .map_err(|_| self.worker_gone())?
    }

    fn lock_sender(&self) -> MutexGuard<'_, mpsc::Sender<(CallScope, GuestCall)>> {
        self.sender.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_running(&self) -> MutexGuard<'_, RunningCall> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send_terminate(&self) {
        let _ = self
            .lock_sender()
            .send((CallScope::default(), GuestCall::Terminate));
    }

    fn enqueue_async<T>(
        &self,
        scope: CallScope,
        build: impl FnOnce(ReplySender<T>) -> GuestCall,
    ) -> WasmResult<oneshot::Receiver<T>> {
        let sender = self.lock_sender();
        let permit = self.acquire_queue_permit()?;
        let (tx, rx) = oneshot::channel();
        sender
            .send((scope, build(ReplySender::Async(tx, permit))))
            .map_err(|_| self.worker_gone())?;
        Ok(rx)
    }

    fn enqueue_sync<T>(
        &self,
        build: impl FnOnce(ReplySender<T>) -> GuestCall,
    ) -> WasmResult<mpsc::Receiver<T>> {
        let sender = self.lock_sender();
        let permit = self.acquire_queue_permit()?;
        let (tx, rx) = mpsc::sync_channel(1);
        sender
            .send((CallScope::default(), build(ReplySender::Sync(tx, permit))))
            .map_err(|_| self.worker_gone())?;
        Ok(rx)
    }

    fn acquire_queue_permit(&self) -> WasmResult<QueuePermit> {
        let prev = self.queued_calls.fetch_add(1, Ordering::AcqRel);
        if prev >= self.max_queued_calls {
            self.queued_calls.fetch_sub(1, Ordering::AcqRel);
            return Err(WasmError::resource_limit(format!(
                "plugin '{}' worker queue is full ({} pending calls)",
                self.plugin_id, self.max_queued_calls
            )));
        }
        Ok(QueuePermit {
            counter: Arc::clone(&self.queued_calls),
        })
    }

    fn worker_gone(&self) -> WasmError {
        WasmError::runtime_error(format!(
            "plugin '{}' Wasm worker thread is no longer running",
            self.plugin_id
        ))
    }
}

impl Drop for WasmPluginHost {
    fn drop(&mut self) {
        {
            let mut running = self.lock_running();
            running.closed = true;
            running.cancelled.cancel();
        }
        self.send_terminate();
        if let Some(handle) = self.worker_thread.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TrapReason {
    Timeout,
    Cancelled,
}

struct CpuBudgetState {
    remaining: Duration,
    segment_start: Instant,
    tick_interval: Duration,
    /// The call was cancelled and spends its [`CANCEL_GRACE`].
    ending: bool,
    trap_reason: Option<TrapReason>,
}

impl CpuBudgetState {
    fn new(tick_interval: Duration) -> Self {
        Self {
            remaining: Duration::from_secs(10),
            segment_start: Instant::now(),
            tick_interval,
            ending: false,
            trap_reason: None,
        }
    }

    fn reset(&mut self, budget: Duration) {
        self.remaining = budget;
        self.segment_start = Instant::now();
        self.ending = false;
        self.trap_reason = None;
    }
}

struct HostIoPauseGuard<'a>(&'a mut CpuBudgetState);

impl<'a> HostIoPauseGuard<'a> {
    fn new(budget: &'a mut CpuBudgetState) -> Self {
        let elapsed = budget.segment_start.elapsed();
        budget.remaining = budget.remaining.saturating_sub(elapsed);
        Self(budget)
    }
}

impl Drop for HostIoPauseGuard<'_> {
    fn drop(&mut self) {
        // Restart CPU timing from the instant host I/O finishes so wall-clock
        // wait time on async futures never counts against the guest CPU budget.
        self.0.segment_start = Instant::now();
    }
}

struct PluginResourceLimiter {
    inner: wasmtime::StoreLimits,
    max_memory_bytes: usize,
    max_table_elements: usize,
    limit_exceeded: Option<String>,
}

impl PluginResourceLimiter {
    fn new(limits: WasmResourceLimits) -> Self {
        let inner = StoreLimitsBuilder::new()
            .memory_size(limits.max_memory_bytes)
            .table_elements(limits.max_table_elements)
            .trap_on_grow_failure(true)
            .build();
        Self {
            inner,
            max_memory_bytes: limits.max_memory_bytes,
            max_table_elements: limits.max_table_elements,
            limit_exceeded: None,
        }
    }

    fn take_limit_exceeded(&mut self) -> Option<String> {
        self.limit_exceeded.take()
    }
}

impl ResourceLimiter for PluginResourceLimiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.max_memory_bytes {
            let msg = format!(
                "wasm linear memory growth to {desired} bytes exceeds limit of {} bytes",
                self.max_memory_bytes
            );
            self.limit_exceeded = Some(msg.clone());
            return Err(WasmtimeError::msg(msg));
        }
        self.inner.memory_growing(current, desired, maximum)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.max_table_elements {
            let msg = format!(
                "wasm table growth to {desired} elements exceeds limit of {} elements",
                self.max_table_elements
            );
            self.limit_exceeded = Some(msg.clone());
            return Err(WasmtimeError::msg(msg));
        }
        self.inner.table_growing(current, desired, maximum)
    }
}

struct StoreState {
    active_bridge: Arc<dyn HostBridge>,
    kv_store: Option<Arc<PluginKvStore>>,
    config_json: String,
    scope: CallScope,
    worker_rt: Arc<TokioRuntime>,
    cpu_budget: CpuBudgetState,
    resource_limiter: PluginResourceLimiter,
}

impl StoreState {
    /// Wait on this thread for a host callback that uses the network or a timer.
    ///
    /// The callback runs on the runtime of the caller. The one of this thread
    /// stands still between callbacks, so a pooled connection opened on it
    /// would no longer answer the next request that takes it from the pool.
    /// File and database work blocks and therefore stays on this thread.
    fn host_io<T, F>(
        &mut self,
        callback: impl FnOnce(Arc<dyn HostBridge>) -> F,
    ) -> Result<T, WitPluginError>
    where
        T: Send + 'static,
        F: Future<Output = WasmResult<T>> + Send + 'static,
    {
        let CallScope { runtime, cancelled } = self.scope.clone();
        let stopped = || WasmError::cancelled("the plugin call was cancelled");
        if cancelled.is_cancelled() {
            return Err(WitPluginError::from(stopped()));
        }
        let callback = callback(Arc::clone(&self.active_bridge));
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        worker_rt
            .block_on(async {
                let Some(runtime) = runtime else {
                    return tokio::select! {
                        biased;
                        () = cancelled.cancelled() => Err(stopped()),
                        result = callback => result,
                    };
                };
                let mut task = runtime.spawn(callback);
                tokio::select! {
                    biased;
                    () = cancelled.cancelled() => {
                        task.abort();
                        Err(stopped())
                    }
                    result = &mut task => result.unwrap_or_else(|error| {
                        Err(WasmError::runtime_error(format!("host callback failed: {error}")))
                    }),
                }
            })
            .map_err(WitPluginError::from)
    }
}

impl vanora::plugin::types::Host for StoreState {}

impl vanora::plugin::host::Host for StoreState {
    fn log(&mut self, level: String, message: String) {
        self.active_bridge.log(&level, &message);
    }

    fn get_config_json(&mut self) -> String {
        let from_bridge = self.active_bridge.get_config_json();
        if from_bridge == "{}" && self.config_json != "{}" {
            self.config_json.clone()
        } else {
            from_bridge
        }
    }

    fn is_aborted(&mut self) -> bool {
        self.scope.cancelled.is_cancelled() || self.active_bridge.is_aborted()
    }

    fn fs_read(&mut self, path: String) -> Result<Vec<u8>, WitPluginError> {
        let bridge = Arc::clone(&self.active_bridge);
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        worker_rt
            .block_on(bridge.fs_read(&path))
            .map_err(WitPluginError::from)
    }

    fn fs_write(&mut self, path: String, content: Vec<u8>) -> Result<String, WitPluginError> {
        let bridge = Arc::clone(&self.active_bridge);
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        worker_rt
            .block_on(bridge.fs_write(&path, content))
            .map_err(WitPluginError::from)
    }

    fn fs_list(&mut self, path: String) -> Result<Vec<String>, WitPluginError> {
        let bridge = Arc::clone(&self.active_bridge);
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        worker_rt
            .block_on(bridge.fs_list(&path))
            .map_err(WitPluginError::from)
    }

    fn http_send(&mut self, req: WitHttpRequest) -> Result<WitHttpResponse, WitPluginError> {
        let host_req = HostHttpRequest::from(req);
        self.host_io(|bridge| async move { bridge.http_send(host_req).await })
            .map(WitHttpResponse::from)
    }

    fn exec_command(
        &mut self,
        program: String,
        args: Vec<String>,
        cwd: Option<String>,
        timeout_ms: Option<u32>,
    ) -> Result<String, WitPluginError> {
        self.host_io(
            |bridge| async move { bridge.exec_command(&program, args, cwd, timeout_ms).await },
        )
    }

    fn call_tool(&mut self, name: String, input_json: String) -> Result<String, WitPluginError> {
        self.host_io(|bridge| async move { bridge.call_tool(&name, &input_json).await })
    }

    fn list_tools(&mut self) -> Result<String, WitPluginError> {
        let bridge = Arc::clone(&self.active_bridge);
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        worker_rt
            .block_on(bridge.list_tools())
            .map_err(WitPluginError::from)
    }

    fn session_read(&mut self, op: String, params_json: String) -> Result<String, WitPluginError> {
        let bridge = Arc::clone(&self.active_bridge);
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        worker_rt
            .block_on(bridge.session_read(&op, &params_json))
            .map_err(WitPluginError::from)
    }

    fn model_info(&mut self) -> Result<String, WitPluginError> {
        let bridge = Arc::clone(&self.active_bridge);
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        worker_rt
            .block_on(bridge.model_info())
            .map_err(WitPluginError::from)
    }

    fn settings_get(&mut self, key: String) -> Result<String, WitPluginError> {
        let bridge = Arc::clone(&self.active_bridge);
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        worker_rt
            .block_on(bridge.settings_get(&key))
            .map_err(WitPluginError::from)
    }

    fn kv_get(&mut self, scope: String, key: String) -> Result<Option<Vec<u8>>, WitPluginError> {
        let kv_store = self.kv_store.clone();
        let bridge = Arc::clone(&self.active_bridge);
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        if let Some(kv) = kv_store {
            kv.get(&scope, &key).map_err(WitPluginError::from)
        } else {
            worker_rt
                .block_on(bridge.kv_get(&scope, &key))
                .map_err(WitPluginError::from)
        }
    }

    fn kv_set(&mut self, scope: String, key: String, value: Vec<u8>) -> Result<(), WitPluginError> {
        let kv_store = self.kv_store.clone();
        let bridge = Arc::clone(&self.active_bridge);
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        if let Some(kv) = kv_store {
            kv.set(&scope, &key, &value).map_err(WitPluginError::from)
        } else {
            worker_rt
                .block_on(bridge.kv_set(&scope, &key, value))
                .map_err(WitPluginError::from)
        }
    }

    fn kv_delete(&mut self, scope: String, key: String) -> Result<(), WitPluginError> {
        let kv_store = self.kv_store.clone();
        let bridge = Arc::clone(&self.active_bridge);
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        if let Some(kv) = kv_store {
            kv.delete(&scope, &key).map_err(WitPluginError::from)
        } else {
            worker_rt
                .block_on(bridge.kv_delete(&scope, &key))
                .map_err(WitPluginError::from)
        }
    }

    fn ask_user(&mut self, questions_json: String) -> Result<String, WitPluginError> {
        self.host_io(|bridge| async move { bridge.ask_user(&questions_json).await })
    }

    fn notify_user(&mut self, level: String, message: String) {
        self.active_bridge.notify_user(&level, &message);
    }

    fn loop_enqueue(&mut self, mode: WitQueueMode, prompt: String) -> Result<(), WitPluginError> {
        let bridge = Arc::clone(&self.active_bridge);
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        worker_rt
            .block_on(bridge.loop_enqueue(mode.into(), &prompt))
            .map_err(WitPluginError::from)
    }

    fn loop_abort(&mut self, reason: String) -> Result<(), WitPluginError> {
        let bridge = Arc::clone(&self.active_bridge);
        let worker_rt = Arc::clone(&self.worker_rt);
        let _pause = HostIoPauseGuard::new(&mut self.cpu_budget);
        worker_rt
            .block_on(bridge.loop_abort(&reason))
            .map_err(WitPluginError::from)
    }

    fn llm_sample(&mut self, request_json: String) -> Result<String, WitPluginError> {
        self.host_io(|bridge| async move { bridge.llm_sample(&request_json).await })
    }

    fn spawn_subagent(&mut self, request_json: String) -> Result<String, WitPluginError> {
        self.host_io(|bridge| async move { bridge.spawn_subagent(&request_json).await })
    }

    fn call_service(
        &mut self,
        service: String,
        method: String,
        payload_json: String,
    ) -> Result<String, WitPluginError> {
        self.host_io(
            |bridge| async move { bridge.call_service(&service, &method, &payload_json).await },
        )
    }
}

struct LiveInstance {
    store: Store<StoreState>,
    plugin: VanoraPlugin,
    tainted: bool,
}

struct WorkerContext {
    engine: WasmEngine,
    component: Component,
    linker: Linker<StoreState>,
    config: WasmPluginHostConfig,
    default_bridge: Arc<dyn HostBridge>,
    last_activated_config: Option<String>,
    worker_rt: Arc<TokioRuntime>,
    running: Arc<Mutex<RunningCall>>,
    recovery_count: Arc<AtomicU64>,
    healthy: Arc<AtomicBool>,
    live: LiveInstance,
}

#[allow(clippy::too_many_arguments)]
fn worker_main(
    engine: WasmEngine,
    component: Component,
    config: WasmPluginHostConfig,
    receiver: mpsc::Receiver<(CallScope, GuestCall)>,
    init_tx: mpsc::SyncSender<WasmResult<()>>,
    running: Arc<Mutex<RunningCall>>,
    recovery_count: Arc<AtomicU64>,
    healthy: Arc<AtomicBool>,
) {
    let worker_rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => Arc::new(rt),
        Err(err) => {
            let _ = init_tx.send(Err(WasmError::runtime_error(format!(
                "failed to create Wasm worker Tokio runtime: {err}"
            ))));
            return;
        }
    };

    let mut linker: Linker<StoreState> = Linker::new(engine.inner_engine());
    if let Err(err) =
        VanoraPlugin::add_to_linker::<StoreState, HasSelf<StoreState>>(&mut linker, |state| state)
    {
        let _ = init_tx.send(Err(WasmError::runtime_error(format!(
            "failed to wire vanora-plugin host imports: {err:#}"
        ))));
        return;
    }

    let default_bridge = Arc::clone(&config.bridge);
    let initial_live = match instantiate_fresh(
        &engine,
        &component,
        &linker,
        &config,
        &default_bridge,
        &worker_rt,
        CallScope::default(),
    ) {
        Ok(live) => live,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let _ = init_tx.send(Ok(()));

    let mut ctx = WorkerContext {
        engine,
        component,
        linker,
        config,
        default_bridge,
        last_activated_config: None,
        worker_rt,
        running,
        recovery_count,
        healthy,
        live: initial_live,
    };

    while let Ok((scope, cmd)) = receiver.recv() {
        ctx.begin_call(scope);
        match cmd {
            GuestCall::Terminate => break,
            GuestCall::SetDefaultBridge { bridge, reply } => {
                ctx.default_bridge = Arc::clone(&bridge);
                ctx.live.store.data_mut().active_bridge = bridge;
                reply.send(());
            }
            GuestCall::Activate {
                config_json,
                bridge,
                reply,
            } => {
                let res = ctx.run_call(CallKind::Activate, bridge, |plugin, store| {
                    store.data_mut().config_json.clone_from(&config_json);
                    plugin.call_activate(store, &config_json)
                });
                if res.is_ok() {
                    ctx.config.config_json.clone_from(&config_json);
                    ctx.last_activated_config = Some(config_json);
                }
                reply.send(res);
            }
            GuestCall::OnConfigChange {
                config_json,
                bridge,
                reply,
            } => {
                let res = ctx.run_call(CallKind::OnConfigChange, bridge, |plugin, store| {
                    store.data_mut().config_json.clone_from(&config_json);
                    plugin.call_on_config_change(store, &config_json)
                });
                if res.is_ok() {
                    ctx.config.config_json.clone_from(&config_json);
                    if ctx.last_activated_config.is_some() {
                        ctx.last_activated_config = Some(config_json);
                    }
                }
                reply.send(res);
            }
            GuestCall::Shutdown { bridge, reply } => {
                let res = ctx.run_infallible_call(CallKind::Shutdown, bridge, |plugin, store| {
                    plugin.call_shutdown(store)
                });
                reply.send(res);
            }
            GuestCall::ExecuteTool {
                name,
                input_json,
                ctx: session_ctx,
                bridge,
                reply,
            } => {
                let wit_ctx = WitSessionCtx::from(&session_ctx);
                let res = ctx.run_call(CallKind::ExecuteTool, bridge, |plugin, store| {
                    plugin.call_execute_tool(store, &name, &input_json, &wit_ctx)
                });
                reply.send(res);
            }
            GuestCall::ExecuteCommand {
                name,
                args,
                ctx: session_ctx,
                bridge,
                reply,
            } => {
                let wit_ctx = WitSessionCtx::from(&session_ctx);
                let res = ctx.run_call(CallKind::ExecuteCommand, bridge, |plugin, store| {
                    plugin.call_execute_command(store, &name, &args, &wit_ctx)
                });
                reply.send(res);
            }
            GuestCall::OnHook {
                event,
                payload_json,
                ctx: session_ctx,
                bridge,
                reply,
            } => {
                let wit_ctx = WitSessionCtx::from(&session_ctx);
                let res = ctx.run_call(CallKind::OnHook, bridge, |plugin, store| {
                    plugin.call_on_hook(store, &event, &payload_json, &wit_ctx)
                });
                reply.send(res);
            }
            GuestCall::OnContextBuild {
                items,
                ctx: session_ctx,
                bridge,
                reply,
            } => {
                let wit_items: Vec<WitContextItemMeta> =
                    items.iter().map(WitContextItemMeta::from).collect();
                let wit_ctx = WitSessionCtx::from(&session_ctx);
                let res = ctx
                    .run_call(CallKind::OnContextBuild, bridge, |plugin, store| {
                        plugin.call_on_context_build(store, &wit_items, &wit_ctx)
                    })
                    .map(ContextProjectionPatch::from);
                reply.send(res);
            }
            GuestCall::HandleService {
                service,
                method,
                payload_json,
                bridge,
                deadline,
                reply,
            } => {
                let res = if deadline.is_some_and(|end| reply.is_closed() || Instant::now() >= end)
                {
                    Err(WasmError::timeout(
                        "best-effort service expired before execution",
                    ))
                } else {
                    ctx.run_call_with_deadline(
                        CallKind::HandleService,
                        bridge,
                        deadline,
                        |plugin, store| {
                            plugin.call_handle_service(store, &service, &method, &payload_json)
                        },
                    )
                };
                reply.send(res);
            }
            GuestCall::InvokeSeam {
                seam,
                op,
                payload_json,
                ctx: session_ctx,
                bridge,
                reply,
            } => {
                let wit_ctx = WitSessionCtx::from(&session_ctx);
                let res = ctx.run_call(CallKind::InvokeSeam, bridge, |plugin, store| {
                    plugin.call_invoke_seam(store, &seam, &op, &payload_json, &wit_ctx)
                });
                reply.send(res);
            }
            GuestCall::TuiInit {
                panel_id,
                args,
                ctx: session_ctx,
                bridge,
                reply,
            } => {
                let wit_ctx = WitSessionCtx::from(&session_ctx);
                let res = ctx.run_call(CallKind::TuiInit, bridge, |plugin, store| {
                    plugin.call_tui_init(store, &panel_id, &args, &wit_ctx)
                });
                reply.send(res);
            }
            GuestCall::TuiUpdate {
                panel_id,
                event_json,
                state_json,
                ctx: session_ctx,
                bridge,
                reply,
            } => {
                let wit_ctx = WitSessionCtx::from(&session_ctx);
                let res = ctx.run_call(CallKind::TuiUpdate, bridge, |plugin, store| {
                    plugin.call_tui_update(store, &panel_id, &event_json, &state_json, &wit_ctx)
                });
                reply.send(res);
            }
        }
    }
}

impl WorkerContext {
    /// Let the host reach the cancellation of the call that runs from now on.
    fn begin_call(&mut self, scope: CallScope) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if running.closed {
            scope.cancelled.cancel();
        }
        running.cancelled = scope.cancelled.clone();
        drop(running);
        self.live.store.data_mut().scope = scope;
    }

    /// Skip a call that was cancelled while it waited in the queue.
    fn check_cancelled(&self, kind: CallKind) -> WasmResult<()> {
        if self.live.store.data().scope.cancelled.is_cancelled() {
            return Err(WasmError::cancelled(format!(
                "wasm export '{}' was cancelled",
                kind.as_str()
            )));
        }
        Ok(())
    }

    fn ensure_healthy(&mut self) -> WasmResult<()> {
        if !self.live.tainted {
            return Ok(());
        }
        if !self.config.auto_recover_on_trap {
            return Err(WasmError::runtime_error(format!(
                "plugin '{}' instance is tainted after a previous Wasm trap",
                self.config.plugin_id
            )));
        }

        let mut fresh = instantiate_fresh(
            &self.engine,
            &self.component,
            &self.linker,
            &self.config,
            &self.default_bridge,
            &self.worker_rt,
            self.live.store.data().scope.clone(),
        )?;

        if let Some(activate_cfg) = self.last_activated_config.clone() {
            prepare_call_budget(
                &mut fresh.store,
                CallKind::Activate.timeout(&self.config.timeouts),
                self.engine.tick_interval(),
            );
            match fresh.plugin.call_activate(&mut fresh.store, &activate_cfg) {
                Ok(Ok(_)) => {}
                Ok(Err(guest_err)) => {
                    return Err(WasmError::from(guest_err));
                }
                Err(trap_err) => {
                    return Err(classify_trap(
                        &mut fresh.store,
                        CallKind::Activate,
                        self.config.timeouts.lifecycle,
                        trap_err,
                    ));
                }
            }
        }

        self.live = fresh;
        self.recovery_count.fetch_add(1, Ordering::AcqRel);
        self.healthy.store(true, Ordering::Release);
        Ok(())
    }

    fn run_call<T, F>(
        &mut self,
        kind: CallKind,
        bridge_override: Option<Arc<dyn HostBridge>>,
        invoke: F,
    ) -> WasmResult<T>
    where
        F: FnOnce(
            &VanoraPlugin,
            &mut Store<StoreState>,
        ) -> wasmtime::Result<Result<T, WitPluginError>>,
    {
        self.run_call_with_deadline(kind, bridge_override, None, invoke)
    }

    fn run_call_with_deadline<T, F>(
        &mut self,
        kind: CallKind,
        bridge_override: Option<Arc<dyn HostBridge>>,
        deadline: Option<Instant>,
        invoke: F,
    ) -> WasmResult<T>
    where
        F: FnOnce(
            &VanoraPlugin,
            &mut Store<StoreState>,
        ) -> wasmtime::Result<Result<T, WitPluginError>>,
    {
        self.check_cancelled(kind)?;
        let configured_timeout = kind.timeout(&self.config.timeouts);
        let budget = if let Some(deadline) = deadline {
            // Recovery can run activation with the default bridge and lifecycle
            // timeout; leave that work to an ordinary call.
            if self.live.tainted {
                return Err(WasmError::runtime_error(
                    "Wasm service worker needs recovery",
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(WasmError::timeout(
                    "best-effort service expired before execution",
                ));
            }
            remaining.min(configured_timeout)
        } else {
            self.ensure_healthy()?;
            configured_timeout
        };
        // A bounded call uses its restricted bridge even for KV imports,
        // which otherwise bypass that bridge when the worker has a store.
        let saved_kv = deadline.and_then(|_| self.live.store.data_mut().kv_store.take());
        let active_bridge = bridge_override.unwrap_or_else(|| Arc::clone(&self.default_bridge));
        self.live.store.data_mut().active_bridge = active_bridge;
        prepare_call_budget(&mut self.live.store, budget, self.engine.tick_interval());

        let outcome = invoke(&self.live.plugin, &mut self.live.store);
        self.live.store.data_mut().active_bridge = Arc::clone(&self.default_bridge);
        if deadline.is_some() {
            self.live.store.data_mut().kv_store = saved_kv;
        }

        match outcome {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(guest_err)) => Err(WasmError::from(guest_err)),
            Err(trap_err) => {
                self.live.tainted = true;
                self.healthy.store(false, Ordering::Release);
                Err(classify_trap(&mut self.live.store, kind, budget, trap_err))
            }
        }
    }

    fn run_infallible_call<F>(
        &mut self,
        kind: CallKind,
        bridge_override: Option<Arc<dyn HostBridge>>,
        invoke: F,
    ) -> WasmResult<()>
    where
        F: FnOnce(&VanoraPlugin, &mut Store<StoreState>) -> wasmtime::Result<()>,
    {
        self.check_cancelled(kind)?;
        self.ensure_healthy()?;

        let budget = kind.timeout(&self.config.timeouts);
        let active_bridge = bridge_override.unwrap_or_else(|| Arc::clone(&self.default_bridge));
        self.live.store.data_mut().active_bridge = active_bridge;
        prepare_call_budget(&mut self.live.store, budget, self.engine.tick_interval());

        let outcome = invoke(&self.live.plugin, &mut self.live.store);
        self.live.store.data_mut().active_bridge = Arc::clone(&self.default_bridge);

        match outcome {
            Ok(()) => Ok(()),
            Err(trap_err) => {
                self.live.tainted = true;
                self.healthy.store(false, Ordering::Release);
                Err(classify_trap(&mut self.live.store, kind, budget, trap_err))
            }
        }
    }
}

fn instantiate_fresh(
    engine: &WasmEngine,
    component: &Component,
    linker: &Linker<StoreState>,
    config: &WasmPluginHostConfig,
    default_bridge: &Arc<dyn HostBridge>,
    worker_rt: &Arc<TokioRuntime>,
    scope: CallScope,
) -> WasmResult<LiveInstance> {
    let tick_interval = engine.tick_interval();
    let state = StoreState {
        active_bridge: Arc::clone(default_bridge),
        kv_store: config.kv_store.clone(),
        config_json: config.config_json.clone(),
        scope,
        worker_rt: Arc::clone(worker_rt),
        cpu_budget: CpuBudgetState::new(tick_interval),
        resource_limiter: PluginResourceLimiter::new(config.limits),
    };

    let mut store = Store::new(engine.inner_engine(), state);
    store.limiter(|data| &mut data.resource_limiter);
    store.epoch_deadline_callback(|mut ctx| {
        let data = ctx.data_mut();
        let cancelled = data.scope.cancelled.is_cancelled();
        let elapsed = data.cpu_budget.segment_start.elapsed();
        if elapsed >= data.cpu_budget.remaining {
            data.cpu_budget.remaining = Duration::ZERO;
            if cancelled {
                data.cpu_budget.trap_reason = Some(TrapReason::Cancelled);
                return Err(WasmtimeError::msg("wasm execution cancelled"));
            }
            data.cpu_budget.trap_reason = Some(TrapReason::Timeout);
            return Err(WasmtimeError::msg("wasm cpu budget exceeded"));
        }

        data.cpu_budget.remaining = data.cpu_budget.remaining.saturating_sub(elapsed);
        data.cpu_budget.segment_start = Instant::now();
        if cancelled && !data.cpu_budget.ending {
            data.cpu_budget.ending = true;
            data.cpu_budget.remaining = data.cpu_budget.remaining.min(CANCEL_GRACE);
        }
        let next_ticks =
            ticks_until_check(data.cpu_budget.remaining, data.cpu_budget.tick_interval);
        Ok(UpdateDeadline::Continue(next_ticks))
    });

    prepare_call_budget(&mut store, config.timeouts.lifecycle, tick_interval);

    let plugin = match VanoraPlugin::instantiate(&mut store, component, linker) {
        Ok(plugin) => plugin,
        Err(err) => {
            return Err(classify_trap(
                &mut store,
                CallKind::Activate,
                config.timeouts.lifecycle,
                err,
            ));
        }
    };

    Ok(LiveInstance {
        store,
        plugin,
        tainted: false,
    })
}

fn prepare_call_budget(store: &mut Store<StoreState>, budget: Duration, tick_interval: Duration) {
    let data = store.data_mut();
    data.resource_limiter.take_limit_exceeded();
    data.cpu_budget.reset(budget);
    store.set_epoch_deadline(ticks_until_check(budget, tick_interval));
}

/// Check on the next epoch tick (or bounded ticks) so cancellation and host-I/O
/// paused budgets are evaluated promptly without over-waiting.
fn ticks_until_check(remaining: Duration, tick_interval: Duration) -> u64 {
    duration_to_ticks(remaining, tick_interval).min(5)
}

fn duration_to_ticks(duration: Duration, tick_interval: Duration) -> u64 {
    let tick_ns = tick_interval.as_nanos().max(1);
    let dur_ns = duration.as_nanos();
    let ticks = dur_ns.div_ceil(tick_ns);
    u64::try_from(ticks).unwrap_or(u64::MAX).max(1)
}

fn classify_trap(
    store: &mut Store<StoreState>,
    kind: CallKind,
    budget: Duration,
    err: WasmtimeError,
) -> WasmError {
    let data = store.data_mut();
    if let Some(reason) = data.cpu_budget.trap_reason.take() {
        return match reason {
            TrapReason::Timeout => WasmError::trap(
                WasmErrorCode::Timeout,
                format!(
                    "wasm export '{}' exceeded CPU timeout ({:?})",
                    kind.as_str(),
                    budget
                ),
            ),
            TrapReason::Cancelled => WasmError::trap(
                WasmErrorCode::Cancelled,
                format!("wasm export '{}' was cancelled", kind.as_str()),
            ),
        };
    }

    if let Some(limit_msg) = data.resource_limiter.take_limit_exceeded() {
        return WasmError::trap(WasmErrorCode::ResourceLimit, limit_msg);
    }

    if let Some(trap) = err.downcast_ref::<Trap>() {
        match *trap {
            Trap::Interrupt => {
                return WasmError::trap(
                    WasmErrorCode::Timeout,
                    format!(
                        "wasm export '{}' interrupted by epoch deadline ({:?})",
                        kind.as_str(),
                        budget
                    ),
                );
            }
            Trap::AllocationTooLarge => {
                return WasmError::trap(
                    WasmErrorCode::ResourceLimit,
                    format!(
                        "wasm allocation limit exceeded in '{}': {err:#}",
                        kind.as_str()
                    ),
                );
            }
            _ => {}
        }
    }

    let rendered = format!("{err:#}");
    let lower = rendered.to_ascii_lowercase();
    if lower.contains("exceeds memory limits")
        || lower.contains("exceeds limit of")
        || lower.contains("memory minimum size")
        || lower.contains("table minimum size")
        || lower.contains("insufficient resources")
    {
        return WasmError::trap(WasmErrorCode::ResourceLimit, rendered);
    }

    WasmError::trap(
        WasmErrorCode::RuntimeError,
        format!("wasm trap in '{}': {rendered}", kind.as_str()),
    )
}
