//! Tenon `HostSpec` and runtime drivers (`Wasm`, `Declarative`) for Vanora plugins.
//!
//! WebAssembly components are the only code runtime; every other manifest is a
//! declarative resource bundle that contributes no host handle.

use std::{
    collections::HashSet,
    fs,
    future::Future,
    io::Read as _,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::wasm_host::{
    ContextItemMeta, ContextProjectionPatch, HostBridge, NoopHostBridge, PluginKvConfig,
    PluginKvStore, SessionCtx, WasmPluginHost, WasmPluginHostConfig,
};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{RwLock as AsyncRwLock, watch};

use super::{
    CommandOutcome, PluginActions, PluginCommandSpec, PluginError, PluginErrorCode,
    PluginEventName, PluginId, PluginManifest, PluginPermissions, PluginResult, PluginRuntime,
    PluginToolSpec, validate_resources,
    wasm_bridge::{WasmHostBridge, package_files, wasm_err_to_plugin},
};
use crate::runtime::tools::ToolResult;

const MAX_WASM_BINARY_BYTES: usize = 64 * 1024 * 1024;

/// Tenon [`HostSpec`](tenon::HostSpec) binding Vanora's plugin contributions, services, and host paths.
pub struct VanoraHostSpec;

impl tenon::HostSpec for VanoraHostSpec {
    type Contributions = PluginContributions;
    type Service = PluginServiceHandle;
    type HostContext = VanoraHostContext;
}

/// Active tool and command names claimed by live plugin epochs so concurrent or batch
/// activations detect duplicate tool/command registrations before snapshot publication.
#[derive(Clone, Debug, Default)]
pub struct ClaimedNames {
    pub tools: Vec<String>,
    pub commands: Vec<String>,
}

/// Host directories and lock-free catalog receiver supplied to plugin drivers.
#[derive(Clone, Default)]
pub struct VanoraHostContext {
    pub(crate) facilities: Arc<super::facilities::Facilities>,
    pub user_config_dir: Option<PathBuf>,
    pub workspace_dir: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub snapshot_rx: Option<watch::Receiver<Arc<tenon::CatalogSnapshot<VanoraHostSpec>>>>,
    pub active_claims: Arc<Mutex<IndexMap<String, ClaimedNames>>>,
}

impl std::fmt::Debug for VanoraHostContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VanoraHostContext")
            .field("user_config_dir", &self.user_config_dir)
            .field("workspace_dir", &self.workspace_dir)
            .field("cache_dir", &self.cache_dir)
            .finish()
    }
}

/// Per-plugin contributions committed into Tenon's immutable [`CatalogSnapshot`](tenon::CatalogSnapshot).
#[derive(Clone, Default)]
pub struct PluginContributions {
    pub manifest: PluginManifest,
    pub root: PathBuf,
    pub host: Option<RuntimeHost>,
    pub seams: Vec<String>,
    pub tui_panels: Vec<Value>,
}

impl std::fmt::Debug for PluginContributions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginContributions")
            .field("id", &self.manifest.id)
            .field("root", &self.root)
            .field("has_host", &self.host.is_some())
            .field("seams", &self.seams)
            .finish()
    }
}

/// Service handle published by an upstream plugin via `provides` and invoked via `call_service`.
#[derive(Clone)]
pub struct PluginServiceHandle {
    pub provider_id: PluginId,
    pub host: RuntimeHost,
}

impl std::fmt::Debug for PluginServiceHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginServiceHandle")
            .field("provider_id", &self.provider_id)
            .finish()
    }
}

/// Active runtime handle for a code-bearing plugin.
///
/// Only WebAssembly components execute code, so this handle always wraps a live
/// [`WasmRuntimeHost`]. Declarative plugins contribute no handle at all.
#[derive(Clone)]
pub struct RuntimeHost {
    runtime: Arc<WasmRuntimeHost>,
    pub(super) inbox: Option<super::events::Inbox>,
}

impl RuntimeHost {
    pub(crate) fn new(runtime: Arc<WasmRuntimeHost>) -> Self {
        let inbox = (!runtime.default_permissions.events.is_empty())
            .then(|| super::events::Inbox::new(Arc::downgrade(&runtime)));
        Self { runtime, inbox }
    }

    pub(crate) fn tools(&self) -> &[PluginToolSpec] {
        self.runtime.tools()
    }

    pub(crate) fn commands(&self) -> &[PluginCommandSpec] {
        self.runtime.commands()
    }

    pub(crate) fn events(&self) -> &[PluginEventName] {
        self.runtime.events()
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
        self.runtime
            .execute_tool_with_actions(name, args, cwd, session_id, actions, permissions)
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
        self.runtime
            .execute_command_with_actions(name, args, cwd, session_id, actions, permissions)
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
        self.runtime
            .dispatch_with_actions(event, payload, cwd, session_id, actions, permissions)
            .await
    }

    pub(crate) async fn context_build_with_actions(
        &self,
        items: &[ContextItemMeta],
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<ContextProjectionPatch> {
        self.runtime
            .context_build_with_actions(items, cwd, session_id, actions, permissions)
            .await
    }

    pub(crate) async fn handle_service(
        &self,
        service: &str,
        method: &str,
        payload_json: &str,
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
    ) -> PluginResult<String> {
        self.runtime
            .handle_service(service, method, payload_json, cwd, session_id, actions)
            .await
    }

    /// Channel events have no session actions or workspace authority. Only
    /// declared storage and HTTP capabilities are available to the service.
    pub(crate) async fn handle_channel_event(
        &self,
        service: &str,
        method: &str,
        payload_json: &str,
    ) -> PluginResult<String> {
        let runtime = &self.runtime;
        let declared = &runtime.default_permissions;
        let permissions = PluginPermissions {
            storage: declared.storage,
            schedule: declared.schedule,
            messaging: declared.messaging,
            net: declared.net.clone(),
            secret_envs: declared.secret_envs.clone(),
            ..Default::default()
        };
        let bridge = runtime.build_call_bridge(Path::new(""), "", true, None, permissions);
        runtime
            .call_service(service, method, payload_json, bridge)
            .await
    }

    /// Best-effort, session-free service dispatch for optional text projections.
    pub(crate) async fn try_handle_service(
        &self,
        service: &str,
        method: &str,
        payload_json: &str,
        budget: std::time::Duration,
    ) -> PluginResult<String> {
        let runtime = &self.runtime;
        let guard = runtime.instance.try_read().map_err(|_| {
            PluginError::for_plugin(
                PluginErrorCode::InvalidState,
                runtime.plugin.clone(),
                "plugin instance is busy",
            )
        })?;
        let host = guard.as_ref().ok_or_else(|| {
            PluginError::for_plugin(
                PluginErrorCode::InvalidState,
                runtime.plugin.clone(),
                "wasm plugin instance is shut down",
            )
        })?;
        host.try_handle_service(
            service,
            method,
            payload_json,
            Arc::new(NoopHostBridge),
            budget,
        )
        .await
        .map_err(|error| wasm_err_to_plugin(runtime.plugin.clone(), error))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn invoke_seam_with_actions(
        &self,
        seam: &str,
        op: &str,
        payload_json: &str,
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<String> {
        self.runtime
            .invoke_seam_with_actions(
                seam,
                op,
                payload_json,
                cwd,
                session_id,
                actions,
                permissions,
            )
            .await
    }
}

/// Active WebAssembly Component Model plugin instance and its registered metadata.
pub struct WasmRuntimeHost {
    facilities: Arc<super::facilities::Facilities>,
    plugin: PluginId,
    instance: AsyncRwLock<Option<WasmPluginHost>>,
    config_json: Arc<RwLock<String>>,
    default_permissions: PluginPermissions,
    requires: Vec<String>,
    root: PathBuf,
    package_files: Arc<[PathBuf]>,
    kv_store: Option<Arc<PluginKvStore>>,
    fallback_kv_dir: PathBuf,
    snapshot_rx: Option<watch::Receiver<Arc<tenon::CatalogSnapshot<VanoraHostSpec>>>>,
    bound_services: Arc<IndexMap<String, PluginServiceHandle>>,
    tools: Vec<PluginToolSpec>,
    commands: Vec<PluginCommandSpec>,
    events: Vec<PluginEventName>,
    seams: Vec<String>,
    tui_panels: Vec<Value>,
}

impl WasmRuntimeHost {
    pub(crate) fn load(
        manifest: &PluginManifest,
        root: &Path,
        effective_config: &Value,
        host_ctx: &VanoraHostContext,
        bound_services: Arc<IndexMap<String, PluginServiceHandle>>,
    ) -> PluginResult<Self> {
        if !matches!(manifest.api_version, 1 | 2) {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.id.clone(),
                format!("unsupported apiVersion {}", manifest.api_version),
            ));
        }
        let entry = match &manifest.runtime {
            Some(PluginRuntime::Wasm { entry, .. }) => entry,
            _ => {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::UnsupportedRuntime,
                    manifest.id.clone(),
                    "wasm driver requires runtime.kind == \"wasm\"",
                ));
            }
        };

        validate_relative_entry(entry, &manifest.id, "runtime.entry")?;
        let canonical_root = fs::canonicalize(root).map_err(|err| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.id.clone(),
                format!("cannot resolve plugin root {}: {err}", root.display()),
            )
        })?;
        let entry_path = root.join(entry);
        let canonical_entry = fs::canonicalize(&entry_path).map_err(|err| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.id.clone(),
                format!("cannot read {}: {err}", entry_path.display()),
            )
        })?;
        if !canonical_entry.starts_with(&canonical_root) {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.id.clone(),
                "runtime.entry must stay inside the plugin root",
            ));
        }

        let file = fs::File::open(&canonical_entry).map_err(|err| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.id.clone(),
                format!("cannot read {}: {err}", entry_path.display()),
            )
        })?;
        let metadata = file.metadata().map_err(|err| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.id.clone(),
                format!("cannot stat {}: {err}", entry_path.display()),
            )
        })?;
        if !metadata.is_file() {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.id.clone(),
                "runtime.entry must be a regular file",
            ));
        }

        let mut wasm_bytes = Vec::new();
        file.take((MAX_WASM_BINARY_BYTES + 1) as u64)
            .read_to_end(&mut wasm_bytes)
            .map_err(|err| {
                PluginError::for_plugin(
                    PluginErrorCode::Io,
                    manifest.id.clone(),
                    format!("cannot read {}: {err}", entry_path.display()),
                )
            })?;
        if wasm_bytes.len() > MAX_WASM_BINARY_BYTES {
            return Err(PluginError::for_plugin(
                PluginErrorCode::ResourceLimit,
                manifest.id.clone(),
                format!("wasm entry exceeds {MAX_WASM_BINARY_BYTES} bytes"),
            ));
        }

        let plugin_id = PluginId::from(manifest.id.clone());
        let config_str =
            serde_json::to_string(effective_config).unwrap_or_else(|_| "{}".to_owned());
        let config_json = Arc::new(RwLock::new(config_str.clone()));

        let fallback_kv_dir = host_ctx
            .user_config_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("vanora-plugin-kv"));

        let kv_store = PluginKvStore::new(PluginKvConfig::new(
            manifest.id.clone(),
            fallback_kv_dir.clone(),
            host_ctx.workspace_dir.clone(),
        ))
        .map(Arc::new)
        .map_err(|err| wasm_err_to_plugin(manifest.id.clone(), err))?;

        let package_files = package_files(manifest, &canonical_root, &fallback_kv_dir);
        let default_bridge: Arc<dyn HostBridge> = Arc::new(WasmHostBridge {
            facilities: host_ctx.facilities.clone(),
            plugin_id: plugin_id.clone(),
            permissions: manifest.permissions.clone(),
            requires: manifest.requires.clone(),
            config_json: Arc::clone(&config_json),
            cwd: host_ctx
                .workspace_dir
                .clone()
                .unwrap_or_else(|| canonical_root.clone()),
            session_id: String::new(),
            view_only: false,
            actions: None,
            aborts_turn: AtomicBool::new(false),
            kv_store: Some(Arc::clone(&kv_store)),
            fallback_kv_dir: fallback_kv_dir.clone(),
            dynamic_workspace_kv: Mutex::new(None),
            snapshot_rx: host_ctx.snapshot_rx.clone(),
            bound_services: Arc::clone(&bound_services),
            package_files: Arc::clone(&package_files),
        });

        // Supplying a store directly would bypass the active bridge's storage
        // permission and workspace scope checks, including during notifications.
        let host_cfg = WasmPluginHostConfig::new(manifest.id.clone())
            .with_config_json(config_str)
            .with_bridge(default_bridge);
        #[cfg(test)]
        let host_cfg = host_cfg.with_timeouts(crate::wasm_host::WasmCallTimeouts {
            hook: std::time::Duration::from_millis(500),
            execution: std::time::Duration::from_millis(1500),
            ..Default::default()
        });

        let wasm_host = WasmPluginHost::load(&wasm_bytes, host_ctx.cache_dir.as_deref(), host_cfg)
            .map_err(|err| wasm_err_to_plugin(manifest.id.clone(), err))?;

        Ok(Self {
            plugin: plugin_id,
            facilities: host_ctx.facilities.clone(),
            instance: AsyncRwLock::new(Some(wasm_host)),
            config_json,
            default_permissions: manifest.permissions.clone(),
            requires: manifest.requires.clone(),
            root: canonical_root,
            package_files,
            kv_store: Some(kv_store),
            fallback_kv_dir,
            snapshot_rx: host_ctx.snapshot_rx.clone(),
            bound_services,
            tools: Vec::new(),
            commands: Vec::new(),
            events: Vec::new(),
            seams: Vec::new(),
            tui_panels: Vec::new(),
        })
    }

    pub(crate) async fn activate_and_register(&mut self) -> PluginResult<()> {
        let cfg = self
            .config_json
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let raw_json = {
            let guard = self.instance.read().await;
            let Some(host) = guard.as_ref() else {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidState,
                    self.plugin.clone(),
                    "wasm plugin instance is not running",
                ));
            };
            host.activate(&cfg)
                .await
                .map_err(|err| wasm_err_to_plugin(self.plugin.clone(), err))?
        };

        let parsed: RawWasmRegistrations = if raw_json.trim().is_empty() {
            RawWasmRegistrations::default()
        } else {
            serde_json::from_str(&raw_json).map_err(|err| {
                PluginError::for_plugin(
                    PluginErrorCode::InvalidManifest,
                    self.plugin.clone(),
                    format!("invalid activate registrations JSON: {err}"),
                )
            })?
        };

        self.tools = convert_wasm_tools(parsed.tools, &self.plugin.0)?;
        self.commands = convert_wasm_commands(parsed.commands, &self.plugin.0)?;
        self.events = convert_wasm_events(parsed.events, &self.plugin.0)?;
        self.seams = parsed
            .seams
            .into_iter()
            .map(|seam| seam.replace('-', "_"))
            .collect();
        self.tui_panels = parsed.tui_panels;
        Ok(())
    }

    pub(crate) async fn update_config(&self, new_config: &Value) -> PluginResult<()> {
        let serialized = serde_json::to_string(new_config).unwrap_or_else(|_| "{}".to_owned());
        {
            let mut cfg_guard = self
                .config_json
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *cfg_guard = serialized.clone();
        }
        let guard = self.instance.read().await;
        let Some(host) = guard.as_ref() else {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidState,
                self.plugin.clone(),
                "wasm plugin instance is not running",
            ));
        };
        host.on_config_change(&serialized)
            .await
            .map_err(|err| wasm_err_to_plugin(self.plugin.clone(), err))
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

    pub(crate) fn seams(&self) -> &[String] {
        &self.seams
    }

    pub(crate) fn tui_panels(&self) -> &[Value] {
        &self.tui_panels
    }

    fn build_call_bridge(
        &self,
        cwd: &Path,
        session_id: &str,
        view_only: bool,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> Arc<WasmHostBridge> {
        Arc::new(self.call_bridge(cwd, session_id, view_only, actions, permissions))
    }

    fn call_bridge(
        &self,
        cwd: &Path,
        session_id: &str,
        view_only: bool,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> WasmHostBridge {
        WasmHostBridge {
            facilities: self.facilities.clone(),
            plugin_id: self.plugin.clone(),
            permissions,
            requires: self.requires.clone(),
            config_json: Arc::clone(&self.config_json),
            cwd: if cwd.as_os_str().is_empty() {
                self.root.clone()
            } else {
                cwd.to_path_buf()
            },
            session_id: session_id.to_owned(),
            view_only,
            actions,
            aborts_turn: AtomicBool::new(false),
            kv_store: self.kv_store.clone(),
            fallback_kv_dir: self.fallback_kv_dir.clone(),
            dynamic_workspace_kv: Mutex::new(None),
            snapshot_rx: self.snapshot_rx.clone(),
            bound_services: Arc::clone(&self.bound_services),
            package_files: Arc::clone(&self.package_files),
        }
    }

    /// Stop waiting for a call when the turn it belongs to is cancelled.
    ///
    /// The plugin's thread ends a call that nobody waits for any more. A plugin
    /// that aborts the turn itself may still finish the call it does that in.
    async fn within_turn<T>(
        &self,
        bridge: &WasmHostBridge,
        call: impl Future<Output = PluginResult<T>>,
    ) -> PluginResult<T> {
        let Some(actions) = bridge.actions.as_ref() else {
            return call.await;
        };
        let cancelled = async {
            actions.cancellation.cancelled().await;
            if bridge.aborts_turn.load(Ordering::Acquire) {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            biased;
            () = cancelled => Err(PluginError::for_plugin(
                PluginErrorCode::Cancelled,
                self.plugin.clone(),
                "the turn was cancelled",
            )),
            result = call => result,
        }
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
        let input_json = serde_json::to_string(&args).map_err(|err| {
            PluginError::for_plugin(
                PluginErrorCode::InvalidParams,
                self.plugin.clone(),
                format!("serialize tool input: {err}"),
            )
        })?;
        let ctx = SessionCtx::new(session_id, cwd.to_string_lossy());
        let bridge = self.build_call_bridge(cwd, session_id, false, actions, permissions);

        let call = async {
            let guard = self.instance.read().await;
            let Some(host) = guard.as_ref() else {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidState,
                    self.plugin.clone(),
                    "wasm plugin instance is shut down",
                ));
            };
            host.execute_tool_with_bridge(name, &input_json, &ctx, Some(bridge.clone()))
                .await
                .map_err(|err| wasm_err_to_plugin(self.plugin.clone(), err))
        };
        let raw = self.within_turn(&bridge, call).await?;
        parse_tool_result_output(&raw)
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
        let ctx = SessionCtx::new(session_id, cwd.to_string_lossy());
        let bridge = self.build_call_bridge(cwd, session_id, false, actions, permissions);

        let call = async {
            let guard = self.instance.read().await;
            let Some(host) = guard.as_ref() else {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidState,
                    self.plugin.clone(),
                    "wasm plugin instance is shut down",
                ));
            };
            host.execute_command_with_bridge(name, args, &ctx, Some(bridge.clone()))
                .await
                .map_err(|err| wasm_err_to_plugin(self.plugin.clone(), err))
        };
        let raw = self.within_turn(&bridge, call).await?;
        parse_command_outcome(&raw)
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
        let payload_json = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned());
        let ctx = SessionCtx::new(session_id, cwd.to_string_lossy());
        let bridge = self.build_call_bridge(cwd, session_id, false, actions, permissions);

        let call = self.call_hook(event.as_str(), &payload_json, &ctx, bridge.clone());
        // Observers also hear of a turn that was cancelled, and a plugin may
        // still have to remove something from a result that stays in the session.
        let raw = if event.notification_name().is_some() || event == PluginEventName::ToolResult {
            call.await?
        } else {
            self.within_turn(&bridge, call).await?
        };

        if raw.trim().is_empty() {
            Ok(json!({}))
        } else {
            Ok(serde_json::from_str(&raw).unwrap_or(Value::String(raw)))
        }
    }

    pub(super) async fn dispatch_notification(
        &self,
        event: &super::events::Notification,
    ) -> PluginResult<()> {
        // Observers have only their own declared global storage. A service call
        // could otherwise regain the provider's workspace or session privileges.
        let permissions = PluginPermissions {
            storage: self.default_permissions.storage,
            ..Default::default()
        };
        let mut bridge =
            self.call_bridge(Path::new(""), &event.session_id, true, None, permissions);
        bridge.cwd.clear();
        bridge.requires.clear();
        bridge.snapshot_rx = None;
        bridge.bound_services = Arc::default();
        let ctx = SessionCtx::new(&event.session_id, "").with_view_only(true);
        self.call_hook(&event.name, &event.payload_json, &ctx, Arc::new(bridge))
            .await?;
        Ok(())
    }

    async fn call_hook(
        &self,
        name: &str,
        payload_json: &str,
        ctx: &SessionCtx,
        bridge: Arc<dyn HostBridge>,
    ) -> PluginResult<String> {
        let guard = self.instance.read().await;
        let Some(host) = guard.as_ref() else {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidState,
                self.plugin.clone(),
                "wasm plugin instance is shut down",
            ));
        };
        host.on_hook_with_bridge(name, payload_json, ctx, Some(bridge))
            .await
            .map_err(|err| wasm_err_to_plugin(self.plugin.clone(), err))
    }

    pub(crate) async fn context_build_with_actions(
        &self,
        items: &[ContextItemMeta],
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<ContextProjectionPatch> {
        let ctx = SessionCtx::new(session_id, cwd.to_string_lossy()).with_view_only(true);
        let bridge = self.build_call_bridge(cwd, session_id, true, actions, permissions);

        let call = async {
            let guard = self.instance.read().await;
            let Some(host) = guard.as_ref() else {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidState,
                    self.plugin.clone(),
                    "wasm plugin instance is shut down",
                ));
            };
            host.on_context_build_with_bridge(items, &ctx, Some(bridge.clone()))
                .await
                .map_err(|err| wasm_err_to_plugin(self.plugin.clone(), err))
        };
        self.within_turn(&bridge, call).await
    }

    pub(crate) async fn handle_service(
        &self,
        service: &str,
        method: &str,
        payload_json: &str,
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
    ) -> PluginResult<String> {
        let bridge = self.build_call_bridge(
            cwd,
            session_id,
            false,
            actions,
            self.default_permissions.clone(),
        );
        self.call_service(service, method, payload_json, bridge)
            .await
    }

    async fn call_service(
        &self,
        service: &str,
        method: &str,
        payload_json: &str,
        bridge: Arc<dyn HostBridge>,
    ) -> PluginResult<String> {
        let guard = self.instance.read().await;
        let Some(host) = guard.as_ref() else {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidState,
                self.plugin.clone(),
                "wasm plugin instance is shut down",
            ));
        };
        host.handle_service_with_bridge(service, method, payload_json, Some(bridge))
            .await
            .map_err(|err| wasm_err_to_plugin(self.plugin.clone(), err))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn invoke_seam_with_actions(
        &self,
        seam: &str,
        op: &str,
        payload_json: &str,
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<String> {
        let ctx = SessionCtx::new(session_id, cwd.to_string_lossy());
        let bridge = self.build_call_bridge(cwd, session_id, false, actions, permissions);
        let call = async {
            let guard = self.instance.read().await;
            let Some(host) = guard.as_ref() else {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidState,
                    self.plugin.clone(),
                    "wasm plugin instance is shut down",
                ));
            };
            host.invoke_seam_with_bridge(seam, op, payload_json, &ctx, Some(bridge.clone()))
                .await
                .map_err(|err| wasm_err_to_plugin(self.plugin.clone(), err))
        };
        self.within_turn(&bridge, call).await
    }

    pub(crate) async fn shutdown(&self) {
        let maybe_host = self.instance.write().await.take();
        if let Some(mut host) = maybe_host {
            let _ = host.shutdown().await;
        }
    }
}

fn parse_tool_result_output(raw: &str) -> PluginResult<ToolResult> {
    if let Ok(value) = serde_json::from_str::<Value>(raw)
        && let Some(obj) = value.as_object()
        && (obj.contains_key("content")
            || obj.contains_key("isError")
            || obj.contains_key("details"))
    {
        let content = match obj.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(""),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        let is_error = obj.get("isError").and_then(Value::as_bool).unwrap_or(false);
        let details = obj.get("details").cloned().filter(|d| !d.is_null());
        return Ok(ToolResult {
            content,
            is_error,
            content_blocks: Vec::new(),
            details,
            usage: None,
            ordered_content: None,
            codemode_value: None,
        });
    }

    Ok(ToolResult {
        content: raw.to_owned(),
        is_error: false,
        content_blocks: Vec::new(),
        details: None,
        usage: None,
        ordered_content: None,
        codemode_value: None,
    })
}

fn parse_command_outcome(raw: &str) -> PluginResult<CommandOutcome> {
    if raw.trim().is_empty() {
        return Ok(CommandOutcome { prompt: None });
    }
    if let Ok(value) = serde_json::from_str::<Value>(raw)
        && let Some(obj) = value.as_object()
    {
        return Ok(CommandOutcome {
            prompt: obj.get("prompt").and_then(Value::as_str).map(str::to_owned),
        });
    }
    Ok(CommandOutcome {
        prompt: Some(raw.to_owned()),
    })
}

/// Tenon [`PluginDriver`](tenon::PluginDriver) for `runtime.kind == "wasm"`.
pub struct WasmPluginDriver {
    manifest: PluginManifest,
    root: PathBuf,
    active_host: Mutex<Option<Arc<WasmRuntimeHost>>>,
}

impl WasmPluginDriver {
    pub fn new(manifest: PluginManifest, root: PathBuf) -> Self {
        Self {
            manifest,
            root,
            active_host: Mutex::new(None),
        }
    }
}

impl tenon::PluginDriver<VanoraHostSpec> for WasmPluginDriver {
    fn activate<'a>(
        &'a self,
        scope: &'a mut tenon::Scope<VanoraHostSpec>,
        config: &'a Value,
        host_ctx: &'a VanoraHostContext,
    ) -> tenon::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            validate_resources(&self.manifest, &self.root)
                .map_err(|err| format!("{}: {}", code_prefix(err.code), err.message))?;

            let mut bound_map = IndexMap::new();
            for req in &self.manifest.requires {
                let key = tenon::ServiceKey::from(req.as_str());
                if let Some(svc) = scope.required_service(&key) {
                    bound_map.insert(req.clone(), svc.clone());
                }
            }
            let bound_services = Arc::new(bound_map);

            let manifest_clone = self.manifest.clone();
            let root_clone = self.root.clone();
            let config_clone = config.clone();
            let ctx_clone = host_ctx.clone();
            let bound_clone = Arc::clone(&bound_services);

            let mut loaded = tokio::task::spawn_blocking(move || {
                WasmRuntimeHost::load(
                    &manifest_clone,
                    &root_clone,
                    &config_clone,
                    &ctx_clone,
                    bound_clone,
                )
            })
            .await
            .map_err(|err| format!("wasm compile task panicked: {err}"))?
            .map_err(|err| format!("{}: {}", code_prefix(err.code), err.message))?;

            if let Err(err) = loaded.activate_and_register().await {
                loaded.shutdown().await;
                return Err(format!("{}: {}", code_prefix(err.code), err.message));
            }

            if let Err(err) = claim_unique_registrations(
                &self.manifest.id,
                loaded.tools(),
                loaded.commands(),
                host_ctx,
            ) {
                loaded.shutdown().await;
                return Err(err);
            }
            let claims_for_dispose = Arc::clone(&host_ctx.active_claims);
            let claim_id = self.manifest.id.clone();
            scope.on_dispose(move || async move {
                claims_for_dispose
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .shift_remove(&claim_id);
            });

            let shared = Arc::new(loaded);
            let runtime_host = RuntimeHost::new(Arc::clone(&shared));

            {
                let mut slot = self
                    .active_host
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *slot = Some(Arc::clone(&shared));
            }

            let dispose_slot_driver_host = Arc::clone(&shared);
            scope.on_dispose(move || async move {
                dispose_slot_driver_host.shutdown().await;
            });

            for svc in &self.manifest.provides {
                scope.provide_service(
                    svc.clone(),
                    PluginServiceHandle {
                        provider_id: PluginId::from(self.manifest.id.clone()),
                        host: runtime_host.clone(),
                    },
                )?;
            }

            let mut merged_seams = self.manifest.permissions.seams.clone();
            for seam in shared.seams() {
                if !merged_seams.iter().any(|s| s.replace('-', "_") == *seam) {
                    merged_seams.push(seam.clone());
                }
            }

            scope.set_contributions(PluginContributions {
                manifest: self.manifest.clone(),
                root: self.root.clone(),
                host: Some(runtime_host),
                seams: merged_seams,
                tui_panels: shared.tui_panels().to_vec(),
            });

            Ok(())
        })
    }

    fn update_config<'a>(
        &'a self,
        config: &'a Value,
        _host_ctx: &'a VanoraHostContext,
    ) -> tenon::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let active = self
                .active_host
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .ok_or_else(|| "wasm plugin has no active runtime instance".to_owned())?;
            active
                .update_config(config)
                .await
                .map_err(|err| err.message)
        })
    }
}

/// Tenon [`PluginDriver`](tenon::PluginDriver) for zero-code declarative resource/TUI bundles.
pub struct DeclarativePluginDriver {
    manifest: PluginManifest,
    root: PathBuf,
}

impl DeclarativePluginDriver {
    pub fn new(manifest: PluginManifest, root: PathBuf) -> Self {
        Self { manifest, root }
    }
}

impl tenon::PluginDriver<VanoraHostSpec> for DeclarativePluginDriver {
    fn activate<'a>(
        &'a self,
        scope: &'a mut tenon::Scope<VanoraHostSpec>,
        _config: &'a Value,
        _host_ctx: &'a VanoraHostContext,
    ) -> tenon::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if !matches!(self.manifest.api_version, 1 | 2) {
                return Err(format!(
                    "invalid_manifest: unsupported apiVersion {}",
                    self.manifest.api_version
                ));
            }
            validate_resources(&self.manifest, &self.root)
                .map_err(|err| format!("{}: {}", code_prefix(err.code), err.message))?;
            scope.set_contributions(PluginContributions {
                manifest: self.manifest.clone(),
                root: self.root.clone(),
                host: None,
                seams: self.manifest.permissions.seams.clone(),
                tui_panels: Vec::new(),
            });
            Ok(())
        })
    }
}

pub(crate) fn build_driver_for_manifest(
    manifest: &PluginManifest,
    root: &Path,
) -> Arc<dyn tenon::PluginDriver<VanoraHostSpec>> {
    match &manifest.runtime {
        Some(PluginRuntime::Wasm { .. }) => {
            Arc::new(WasmPluginDriver::new(manifest.clone(), root.to_path_buf()))
        }
        None => Arc::new(DeclarativePluginDriver::new(
            manifest.clone(),
            root.to_path_buf(),
        )),
    }
}

fn code_prefix(code: PluginErrorCode) -> &'static str {
    match code {
        PluginErrorCode::Timeout => "timeout",
        PluginErrorCode::Io => "io_error",
        PluginErrorCode::InvalidManifest => "invalid_manifest",
        PluginErrorCode::ResourceLimit => "resource_limit",
        PluginErrorCode::PermissionDenied => "permission_denied",
        _ => "runtime_error",
    }
}

fn claim_unique_registrations(
    plugin_id: &str,
    tools: &[PluginToolSpec],
    commands: &[PluginCommandSpec],
    host_ctx: &VanoraHostContext,
) -> Result<(), String> {
    for tool in tools {
        if crate::runtime::tools::is_reserved_builtin_tool_name(&tool.name) {
            return Err(format!(
                "invalid_manifest: tool name {:?} is reserved by Vanora",
                tool.name
            ));
        }
    }

    if let Some(rx) = host_ctx.snapshot_rx.as_ref() {
        let snapshot = rx.borrow().clone();
        for (other_id, entry) in &snapshot.active_plugins {
            if other_id.as_str() == plugin_id {
                continue;
            }
            let Some(other_host) = &entry.contributions.host else {
                continue;
            };
            for tool in tools {
                if other_host
                    .tools()
                    .iter()
                    .any(|existing| existing.name.eq_ignore_ascii_case(tool.name.trim()))
                {
                    return Err(format!("invalid_manifest: duplicate tool {}", tool.name));
                }
            }
            for command in commands {
                if other_host
                    .commands()
                    .iter()
                    .any(|existing| existing.name == command.name)
                {
                    return Err(format!(
                        "invalid_manifest: duplicate command {}",
                        command.name
                    ));
                }
            }
        }
    }

    let mut claims = host_ctx
        .active_claims
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for (other_id, claimed) in &*claims {
        if other_id == plugin_id {
            continue;
        }
        for tool in tools {
            if claimed
                .tools
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(tool.name.trim()))
            {
                return Err(format!("invalid_manifest: duplicate tool {}", tool.name));
            }
        }
        for command in commands {
            if claimed
                .commands
                .iter()
                .any(|existing| existing == &command.name)
            {
                return Err(format!(
                    "invalid_manifest: duplicate command {}",
                    command.name
                ));
            }
        }
    }

    claims.insert(
        plugin_id.to_owned(),
        ClaimedNames {
            tools: tools.iter().map(|t| t.name.clone()).collect(),
            commands: commands.iter().map(|c| c.name.clone()).collect(),
        },
    );

    Ok(())
}

pub(crate) fn validate_relative_entry(
    entry: &Path,
    plugin: &str,
    field_name: &str,
) -> PluginResult<()> {
    if entry.as_os_str().is_empty()
        || entry.is_absolute()
        || entry
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return Err(PluginError::for_plugin(
            PluginErrorCode::InvalidManifest,
            plugin,
            format!("{field_name} must be a relative path inside the plugin root"),
        ));
    }
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWasmRegistrations {
    #[serde(default)]
    tools: Vec<RawWasmTool>,
    #[serde(default)]
    commands: Vec<RawWasmCommand>,
    #[serde(default)]
    events: Vec<String>,
    #[serde(default)]
    seams: Vec<String>,
    #[serde(default)]
    tui_panels: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWasmTool {
    name: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    description: String,
    #[serde(default = "default_tool_parameters")]
    parameters: Value,
    #[serde(default)]
    execution_mode: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWasmCommand {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    argument_hint: Option<String>,
}

fn default_tool_parameters() -> Value {
    json!({ "type": "object" })
}

fn convert_wasm_tools(raw: Vec<RawWasmTool>, plugin: &str) -> PluginResult<Vec<PluginToolSpec>> {
    let mut names = HashSet::new();
    raw.into_iter()
        .map(|tool| {
            if tool.name.is_empty() || !names.insert(tool.name.clone()) {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidManifest,
                    plugin,
                    "invalid_manifest: plugin tool names must be non-empty and unique",
                ));
            }
            let execution_mode = match tool.execution_mode.as_deref() {
                None | Some("sequential") => crate::runtime::ToolExecutionMode::Sequential,
                Some("parallel") => crate::runtime::ToolExecutionMode::Parallel,
                Some(other) => {
                    return Err(PluginError::for_plugin(
                        PluginErrorCode::InvalidManifest,
                        plugin,
                        format!("invalid_manifest: invalid executionMode {other:?}"),
                    ));
                }
            };
            Ok(PluginToolSpec {
                plugin: PluginId::from(plugin),
                name: tool.name,
                label: tool.label,
                description: tool.description,
                parameters: tool.parameters,
                execution_mode,
            })
        })
        .collect()
}

fn convert_wasm_commands(
    raw: Vec<RawWasmCommand>,
    plugin: &str,
) -> PluginResult<Vec<PluginCommandSpec>> {
    let mut names = HashSet::new();
    raw.into_iter()
        .map(|command| {
            if command.name.is_empty() || !names.insert(command.name.clone()) {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidManifest,
                    plugin,
                    "invalid_manifest: plugin command names must be non-empty and unique",
                ));
            }
            Ok(PluginCommandSpec {
                plugin: PluginId::from(plugin),
                name: command.name,
                description: command.description,
                argument_hint: command.argument_hint,
            })
        })
        .collect()
}

fn convert_wasm_events(raw: Vec<String>, plugin: &str) -> PluginResult<Vec<PluginEventName>> {
    let mut events = Vec::new();
    for name in raw {
        let event = PluginEventName::from_event_str(&name).ok_or_else(|| {
            PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                plugin,
                format!("invalid_manifest: unsupported event {name:?}"),
            )
        })?;
        if !events.contains(&event) {
            events.push(event);
        }
    }
    Ok(events)
}
