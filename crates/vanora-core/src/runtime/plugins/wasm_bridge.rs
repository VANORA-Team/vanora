//! Capability-enforcing [`HostBridge`] implementation for `vanora:plugin@2.0.0` guests.

use std::{
    fs,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::wasm_host::{
    BoxFuture, HostBridge, HostHttpRequest, HostHttpResponse, KvScope, PluginKvConfig,
    PluginKvStore, QueueMode, SecretBroker, WasmError, WasmErrorCode, WasmResult,
};
use futures_util::StreamExt as _;
use indexmap::IndexMap;
use reqwest::{Method, Url, header::HeaderName, header::HeaderValue, redirect::Policy};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{
    PluginActions, PluginError, PluginErrorCode, PluginId, PluginManifest, PluginPermissions,
    PluginRuntime,
    trust::SIGNATURE_FILE,
    wasm_driver::{PluginServiceHandle, VanoraHostSpec},
};
use crate::runtime::{
    PromptBehavior,
    interaction::{AskOption, AskQuestion, InteractionKind, InteractionResponse},
};

const MAX_PLUGIN_FS_BYTES: usize = 16 * 1024 * 1024;
const MAX_PLUGIN_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_HTTP_TIMEOUT_MS: u32 = 30_000;
const MAX_HTTP_TIMEOUT_MS: u32 = 120_000;
const DEFAULT_MAX_AUTO_TURNS: u32 = 10;

/// Host capability bridge bound to a specific plugin invocation or default runtime epoch.
pub(crate) struct WasmHostBridge {
    pub(super) facilities: Arc<super::facilities::Facilities>,
    pub plugin_id: PluginId,
    pub permissions: PluginPermissions,
    pub requires: Vec<String>,
    pub config_json: Arc<RwLock<String>>,
    pub cwd: PathBuf,
    pub session_id: String,
    pub view_only: bool,
    pub actions: Option<Arc<PluginActions>>,
    /// The plugin aborted the turn during this very call.
    pub aborts_turn: AtomicBool,
    pub kv_store: Option<Arc<PluginKvStore>>,
    pub fallback_kv_dir: PathBuf,
    pub dynamic_workspace_kv: Mutex<Option<(PathBuf, Arc<PluginKvStore>)>>,
    pub snapshot_rx: Option<watch::Receiver<Arc<tenon::CatalogSnapshot<VanoraHostSpec>>>>,
    pub bound_services: Arc<IndexMap<String, PluginServiceHandle>>,
    /// See [`package_files`].
    pub package_files: Arc<[PathBuf]>,
}

impl WasmHostBridge {
    pub(super) fn effective_cwd(&self) -> PathBuf {
        self.actions
            .as_ref()
            .and_then(|actions| actions.workspace.local_root())
            .unwrap_or_else(|| self.cwd.clone())
    }

    fn resolve_kv_store(&self, scope: &str) -> WasmResult<Arc<PluginKvStore>> {
        let parsed_scope = KvScope::parse(scope)?;
        if parsed_scope == KvScope::Global
            && let Some(store) = &self.kv_store
        {
            return Ok(Arc::clone(store));
        }

        let effective_cwd = self.effective_cwd();
        if parsed_scope == KvScope::Workspace {
            if let Some(store) = &self.kv_store
                && let Some(configured_db) = store.db_path(KvScope::Workspace)
            {
                let expected = effective_cwd.join(".vanora").join("plugin-data");
                if configured_db.starts_with(&expected) {
                    return Ok(Arc::clone(store));
                }
            }
            if effective_cwd.as_os_str().is_empty() {
                return Err(WasmError::unsupported(
                    "workspace kv scope is unavailable without an active workspace",
                ));
            }
            let mut guard = self
                .dynamic_workspace_kv
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some((cached_cwd, store)) = guard.as_ref()
                && cached_cwd == &effective_cwd
            {
                return Ok(Arc::clone(store));
            }
            let store = Arc::new(PluginKvStore::new(PluginKvConfig::new(
                self.plugin_id.0.clone(),
                self.fallback_kv_dir.clone(),
                Some(effective_cwd.clone()),
            ))?);
            *guard = Some((effective_cwd, Arc::clone(&store)));
            return Ok(store);
        }

        if let Some(store) = &self.kv_store {
            return Ok(Arc::clone(store));
        }

        Ok(Arc::new(PluginKvStore::new(PluginKvConfig::new(
            self.plugin_id.0.clone(),
            self.fallback_kv_dir.clone(),
            (!effective_cwd.as_os_str().is_empty()).then_some(effective_cwd),
        ))?))
    }

    fn require_actions(&self, op: &str) -> WasmResult<&Arc<PluginActions>> {
        self.actions.as_ref().ok_or_else(|| {
            WasmError::unsupported(format!("{op} requires an active session action context"))
        })
    }
}

impl HostBridge for WasmHostBridge {
    fn log(&self, level: &str, message: &str) {
        log::info!("vanora plugin {}: [{level}] {message}", self.plugin_id);
    }

    fn get_config_json(&self) -> String {
        self.config_json
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn is_aborted(&self) -> bool {
        self.actions
            .as_ref()
            .is_some_and(|actions| actions.cancellation.is_cancelled())
    }

    fn fs_read<'a>(&'a self, path: &'a str) -> BoxFuture<'a, WasmResult<Vec<u8>>> {
        Box::pin(async move {
            if !self.permissions.fs.allows_fs_read() {
                return Err(WasmError::permission_denied(
                    "plugin did not request fs read permission",
                ));
            }
            let cwd = self.effective_cwd();
            let target = resolve_confined_read_path(path, &cwd, false)?;
            let metadata = fs::metadata(&target).map_err(|err| {
                WasmError::io_error(format!("cannot stat {}: {err}", target.display()))
            })?;
            if !metadata.is_file() {
                return Err(WasmError::invalid_params("path is not a regular file"));
            }
            if metadata.len() > MAX_PLUGIN_FS_BYTES as u64 {
                return Err(WasmError::resource_limit(
                    "file exceeds the 16 MiB plugin limit",
                ));
            }
            fs::read(&target).map_err(|err| {
                WasmError::io_error(format!("cannot read {}: {err}", target.display()))
            })
        })
    }

    fn fs_write<'a>(
        &'a self,
        path: &'a str,
        content: Vec<u8>,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            if !self.permissions.fs.allows_fs_write() {
                return Err(WasmError::permission_denied(
                    "plugin did not request fs write permission",
                ));
            }
            if self.view_only {
                return Err(WasmError::permission_denied(
                    "file writes are disabled in view-only session contexts",
                ));
            }
            let cwd = self.effective_cwd();
            let session_permissions = self.actions.as_ref().map(|actions| &actions.permissions);
            write_confined_plugin_file(
                path,
                &content,
                &cwd,
                session_permissions,
                &self.package_files,
            )
        })
    }

    fn fs_list<'a>(&'a self, path: &'a str) -> BoxFuture<'a, WasmResult<Vec<String>>> {
        Box::pin(async move {
            if !self.permissions.fs.allows_fs_read() {
                return Err(WasmError::permission_denied(
                    "plugin did not request fs read permission",
                ));
            }
            let cwd = self.effective_cwd();
            let target = resolve_confined_read_path(path, &cwd, true)?;
            let metadata = fs::metadata(&target).map_err(|err| {
                WasmError::io_error(format!("cannot stat {}: {err}", target.display()))
            })?;
            if !metadata.is_dir() {
                return Err(WasmError::invalid_params("path is not a directory"));
            }
            let mut entries = Vec::new();
            let read_dir = fs::read_dir(&target).map_err(|err| {
                WasmError::io_error(format!("cannot list {}: {err}", target.display()))
            })?;
            for entry in read_dir {
                let entry = entry.map_err(|err| {
                    WasmError::io_error(format!("cannot read directory entry: {err}"))
                })?;
                let file_name = entry.file_name();
                if is_forbidden_plugin_component(&file_name) {
                    continue;
                }
                entries.push(file_name.to_string_lossy().into_owned());
                if entries.len() >= 1_000 {
                    break;
                }
            }
            entries.sort();
            Ok(entries)
        })
    }

    fn http_send<'a>(
        &'a self,
        req: HostHttpRequest,
    ) -> BoxFuture<'a, WasmResult<HostHttpResponse>> {
        Box::pin(async move { execute_plugin_http_request(&req, &self.permissions).await })
    }

    fn exec_command<'a>(
        &'a self,
        program: &'a str,
        args: Vec<String>,
        cwd: Option<String>,
        timeout_ms: Option<u32>,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            if !self.permissions.exec {
                return Err(WasmError::permission_denied(
                    "plugin did not request exec permission",
                ));
            }
            let actions = self.require_actions("exec-command")?;
            let mut options = serde_json::Map::new();
            if let Some(cwd) = cwd {
                options.insert("cwd".to_owned(), Value::String(cwd));
            }
            if let Some(timeout_ms) = timeout_ms {
                options.insert("timeoutMs".to_owned(), Value::from(timeout_ms));
            }
            let value = actions
                .call(
                    "exec",
                    json!({
                        "command": program,
                        "args": args,
                        "options": Value::Object(options),
                    }),
                    &self.permissions,
                )
                .await
                .map_err(plugin_err_to_wasm)?;
            serde_json::to_string(&value)
                .map_err(|err| WasmError::runtime_error(format!("serialize exec result: {err}")))
        })
    }

    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        input_json: &'a str,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            let actions = self.require_actions("call-tool")?;
            let input: Value = if input_json.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(input_json).map_err(|err| {
                    WasmError::invalid_params(format!("invalid tool input JSON: {err}"))
                })?
            };
            // A tool watches the turn's cancellation itself. Dropped halfway, an
            // edit or a command would leave its work unfinished, so the tool runs
            // in its own task and settles even when nobody waits for this call.
            let actions = Arc::clone(actions);
            let permissions = self.permissions.clone();
            let params = json!({
                "name": name,
                "input": input,
            });
            let value =
                tokio::spawn(async move { actions.call("tools.call", params, &permissions).await })
                    .await
                    .map_err(|err| WasmError::runtime_error(format!("tool call failed: {err}")))?
                    .map_err(plugin_err_to_wasm)?;
            serde_json::to_string(&value)
                .map_err(|err| WasmError::runtime_error(format!("serialize tool output: {err}")))
        })
    }

    fn list_tools<'a>(&'a self) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            let actions = self.require_actions("list-tools")?;
            let value = actions
                .call("tools.list", json!({}), &self.permissions)
                .await
                .map_err(plugin_err_to_wasm)?;
            serde_json::to_string(&value)
                .map_err(|err| WasmError::runtime_error(format!("serialize tool list: {err}")))
        })
    }

    fn session_read<'a>(
        &'a self,
        op: &'a str,
        params_json: &'a str,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            let actions = self.require_actions("session-read")?;
            let params: Value = if params_json.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(params_json).map_err(|err| {
                    WasmError::invalid_params(format!("invalid session-read params JSON: {err}"))
                })?
            };
            let method = match op {
                "info" | "session.info" => "session.info",
                "messages" | "session.messages" => "session.messages",
                "entries" | "session.entries" => "session.entries",
                // Reuse the existing operation transport so older components remain compatible.
                "appendUsage" | "session.appendUsage" => {
                    if self.view_only {
                        return Err(WasmError::permission_denied(
                            "cannot report usage in a read-only session",
                        ));
                    }
                    "session.appendUsage"
                }
                other => {
                    return Err(WasmError::unsupported(format!(
                        "unsupported session-read op '{other}'"
                    )));
                }
            };
            let value = actions
                .call(method, params, &self.permissions)
                .await
                .map_err(plugin_err_to_wasm)?;
            serde_json::to_string(&value)
                .map_err(|err| WasmError::runtime_error(format!("serialize session-read: {err}")))
        })
    }

    fn model_info<'a>(&'a self) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            let actions = self.require_actions("model-info")?;
            let value = actions
                .call("model.info", json!({}), &self.permissions)
                .await
                .map_err(plugin_err_to_wasm)?;
            serde_json::to_string(&value)
                .map_err(|err| WasmError::runtime_error(format!("serialize model-info: {err}")))
        })
    }

    fn settings_get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            let actions = self.require_actions("settings-get")?;
            let value = actions
                .call("settings.get", json!({ "key": key }), &self.permissions)
                .await
                .map_err(plugin_err_to_wasm)?;
            serde_json::to_string(&value)
                .map_err(|err| WasmError::runtime_error(format!("serialize settings-get: {err}")))
        })
    }

    fn kv_get<'a>(
        &'a self,
        scope: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, WasmResult<Option<Vec<u8>>>> {
        Box::pin(async move {
            if !self.permissions.storage {
                return Err(WasmError::permission_denied(
                    "plugin did not request storage permission",
                ));
            }
            let store = self.resolve_kv_store(scope)?;
            store.get(scope, key)
        })
    }

    fn kv_set<'a>(
        &'a self,
        scope: &'a str,
        key: &'a str,
        value: Vec<u8>,
    ) -> BoxFuture<'a, WasmResult<()>> {
        Box::pin(async move {
            if !self.permissions.storage {
                return Err(WasmError::permission_denied(
                    "plugin did not request storage permission",
                ));
            }
            let store = self.resolve_kv_store(scope)?;
            store.set(scope, key, &value)
        })
    }

    fn kv_delete<'a>(&'a self, scope: &'a str, key: &'a str) -> BoxFuture<'a, WasmResult<()>> {
        Box::pin(async move {
            if !self.permissions.storage {
                return Err(WasmError::permission_denied(
                    "plugin did not request storage permission",
                ));
            }
            let store = self.resolve_kv_store(scope)?;
            store.delete(scope, key)
        })
    }

    fn ask_user<'a>(&'a self, questions_json: &'a str) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            if !self.permissions.interaction.allows_ask() {
                return Err(WasmError::permission_denied(
                    "plugin did not request interaction 'ask' permission",
                ));
            }
            let actions = self.require_actions("ask-user")?;
            let interaction = actions.interaction.as_ref().ok_or_else(|| {
                WasmError::unsupported("ask-user requires a connected interaction frontend")
            })?;
            let questions = parse_plugin_ask_questions(questions_json)?;
            crate::protocol::ask::validate_questions(&questions).map_err(|err| {
                WasmError::invalid_params(format!("invalid ask-user questions: {err}"))
            })?;

            let response = tokio::select! {
                biased;
                _ = actions.cancellation.cancelled() => {
                    return Err(WasmError::cancelled("ask-user cancelled"));
                }
                res = interaction.request(InteractionKind::ask(questions)) => {
                    res.map_err(|err| WasmError::runtime_error(format!("ask-user failed: {err:#}")))?
                }
            };

            match response {
                InteractionResponse::Answers(answers) => serde_json::to_string(&json!({
                    "answers": answers,
                }))
                .map_err(|err| WasmError::runtime_error(format!("serialize ask answers: {err}"))),
                InteractionResponse::Answer(answer) => serde_json::to_string(&json!({
                    "answer": answer,
                }))
                .map_err(|err| WasmError::runtime_error(format!("serialize ask answer: {err}"))),
                _ => Err(WasmError::runtime_error(
                    "unexpected interaction response for ask-user",
                )),
            }
        })
    }

    fn notify_user(&self, level: &str, message: &str) {
        if !self.permissions.interaction.allows_notify() {
            return;
        }
        if let Some(sink) = self
            .actions
            .as_ref()
            .and_then(|actions| actions.notification_sink.as_ref())
        {
            sink(level, message);
        } else {
            log::warn!(
                "vanora plugin {} notification [{level}]: {message}",
                self.plugin_id
            );
        }
    }

    fn loop_enqueue<'a>(
        &'a self,
        mode: QueueMode,
        prompt: &'a str,
    ) -> BoxFuture<'a, WasmResult<()>> {
        Box::pin(async move {
            match mode {
                QueueMode::Steer => {
                    if !self.permissions.loop_control.steer {
                        return Err(WasmError::permission_denied(
                            "plugin did not request loop.steer permission",
                        ));
                    }
                }
                QueueMode::FollowUp => {
                    if !self.permissions.loop_control.follow_up {
                        return Err(WasmError::permission_denied(
                            "plugin did not request loop.followUp permission",
                        ));
                    }
                }
            }

            let trimmed = prompt.trim();
            if trimmed.is_empty() {
                return Err(WasmError::invalid_params(
                    "enqueued prompt must not be empty",
                ));
            }

            let actions = self.require_actions("loop-enqueue")?;
            let queue = actions.queue.as_ref().ok_or_else(|| {
                WasmError::unsupported("loop-enqueue requires an active session queue")
            })?;

            let max_turns = self
                .permissions
                .loop_control
                .max_auto_turns
                .unwrap_or(DEFAULT_MAX_AUTO_TURNS);
            let mut current = actions.plugin_auto_turns.load(Ordering::Acquire);
            loop {
                if current >= max_turns {
                    return Err(WasmError::resource_limit("plugin auto-turn limit reached"));
                }
                match actions.plugin_auto_turns.compare_exchange_weak(
                    current,
                    current + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(observed) => current = observed,
                }
            }

            match mode {
                QueueMode::Steer => {
                    let _ = queue.steer(trimmed.to_owned());
                }
                QueueMode::FollowUp => {
                    let _ = queue.follow_up(trimmed.to_owned());
                }
            }
            let _ = PromptBehavior::Steer;
            Ok(())
        })
    }

    fn loop_abort<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, WasmResult<()>> {
        Box::pin(async move {
            if !self.permissions.loop_control.abort {
                return Err(WasmError::permission_denied(
                    "plugin did not request loop.abort permission",
                ));
            }
            let actions = self.require_actions("loop-abort")?;
            self.aborts_turn.store(true, Ordering::Release);
            actions.cancellation.cancel();
            Ok(())
        })
    }

    fn llm_sample<'a>(&'a self, request_json: &'a str) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            if !self.permissions.llm.sample {
                return Err(WasmError::permission_denied(
                    "plugin did not request llm.sample permission",
                ));
            }
            let actions = self.require_actions("llm-sample")?;
            let sampler = actions.llm_sampler.as_ref().ok_or_else(|| {
                WasmError::unsupported("llm-sample is not available in this context")
            })?;
            let req: Value = serde_json::from_str(request_json).map_err(|err| {
                WasmError::invalid_params(format!("invalid llm-sample request JSON: {err}"))
            })?;
            let out = sampler(req).await.map_err(plugin_err_to_wasm)?;
            serde_json::to_string(&out)
                .map_err(|err| WasmError::runtime_error(format!("serialize llm-sample: {err}")))
        })
    }

    fn spawn_subagent<'a>(&'a self, request_json: &'a str) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            if !self.permissions.subagents {
                return Err(WasmError::permission_denied(
                    "plugin did not request subagents permission",
                ));
            }
            let actions = self.require_actions("spawn-subagent")?;
            let runner = actions.subagent_runner.as_ref().ok_or_else(|| {
                WasmError::unsupported("spawn-subagent is not available in this context")
            })?;
            let req: Value = serde_json::from_str(request_json).map_err(|err| {
                WasmError::invalid_params(format!("invalid spawn-subagent request JSON: {err}"))
            })?;
            let out = runner(req).await.map_err(plugin_err_to_wasm)?;
            serde_json::to_string(&out)
                .map_err(|err| WasmError::runtime_error(format!("serialize spawn-subagent: {err}")))
        })
    }

    fn call_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        payload_json: &'a str,
    ) -> BoxFuture<'a, WasmResult<String>> {
        Box::pin(async move {
            if service == "vanora:host" {
                return self.host_service(method, payload_json).await;
            }
            if !self.requires.iter().any(|req| req == service) {
                return Err(WasmError::permission_denied(format!(
                    "service '{service}' is not declared in plugin '{}' requires list",
                    self.plugin_id
                )));
            }
            let key = tenon::ServiceKey::from(service);
            let resolved_handle = self
                .snapshot_rx
                .as_ref()
                .and_then(|rx| rx.borrow().get_service(&key).cloned())
                .or_else(|| self.bound_services.get(service).cloned());
            let Some(handle) = resolved_handle else {
                return Err(WasmError::unsupported(format!(
                    "service '{service}' is not currently provided by an active plugin"
                )));
            };
            handle
                .host
                .handle_service(
                    service,
                    method,
                    payload_json,
                    &self.effective_cwd(),
                    &self.session_id,
                    self.actions.clone(),
                )
                .await
                .map_err(plugin_err_to_wasm)
        })
    }
}

pub(crate) fn plugin_err_to_wasm(err: PluginError) -> WasmError {
    let code = match err.code {
        PluginErrorCode::InvalidManifest | PluginErrorCode::InvalidParams => {
            WasmErrorCode::InvalidParams
        }
        PluginErrorCode::PermissionDenied | PluginErrorCode::TrustRequired => {
            WasmErrorCode::PermissionDenied
        }
        PluginErrorCode::Timeout => WasmErrorCode::Timeout,
        PluginErrorCode::Cancelled => WasmErrorCode::Cancelled,
        PluginErrorCode::ResourceLimit => WasmErrorCode::ResourceLimit,
        PluginErrorCode::Unsupported | PluginErrorCode::UnsupportedRuntime => {
            WasmErrorCode::Unsupported
        }
        PluginErrorCode::Io => WasmErrorCode::IoError,
        PluginErrorCode::Runtime | PluginErrorCode::InvalidState => WasmErrorCode::RuntimeError,
    };
    WasmError::new(code, err.message)
}

pub(crate) fn wasm_err_to_plugin(plugin: impl Into<PluginId>, err: WasmError) -> PluginError {
    let code = match err.code {
        WasmErrorCode::InvalidParams => PluginErrorCode::InvalidParams,
        WasmErrorCode::PermissionDenied => PluginErrorCode::PermissionDenied,
        WasmErrorCode::Timeout => PluginErrorCode::Timeout,
        WasmErrorCode::Cancelled => PluginErrorCode::Cancelled,
        WasmErrorCode::ResourceLimit => PluginErrorCode::ResourceLimit,
        WasmErrorCode::Unsupported => PluginErrorCode::Unsupported,
        WasmErrorCode::IoError => PluginErrorCode::Io,
        WasmErrorCode::RuntimeError => PluginErrorCode::Runtime,
    };
    PluginError::for_plugin(code, plugin, err.message)
}

/// Validates `url` against a plugin's `permissions.net` domain allowlist.
pub(crate) fn validate_url_against_net_allowlist(
    url: &Url,
    raw_url: Option<&str>,
    net_allowlist: &[String],
) -> WasmResult<()> {
    if net_allowlist.is_empty() {
        return Err(WasmError::permission_denied(
            "plugin did not request network permission",
        ));
    }
    if !matches!(url.scheme(), "https" | "http") {
        return Err(WasmError::invalid_params(format!(
            "unsupported URL scheme '{}': expected http or https",
            url.scheme()
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(WasmError::permission_denied(
            "credentials in URL are not allowed",
        ));
    }
    // Also guard against `@` tricks in raw authority before query/fragment.
    if let Some(raw) = raw_url
        && let Some(after_scheme) = raw.split_once("://").map(|(_, rest)| rest)
    {
        let authority = after_scheme
            .split(['/', '?', '#'])
            .next()
            .unwrap_or_default();
        if authority.contains('@') {
            return Err(WasmError::permission_denied(
                "credentials in URL authority are not allowed",
            ));
        }
        // Reject non-canonical IPv4 encodings (decimal/hex/octal integers) that Url::parse
        // rewrites into dotted-quad IPs.
        let raw_host = if authority.starts_with('[') {
            authority
                .split_once(']')
                .map(|(h, _)| format!("{h}]"))
                .unwrap_or_else(|| authority.to_owned())
        } else {
            authority
                .rsplit_once(':')
                .map(|(h, _)| h)
                .unwrap_or(authority)
                .to_owned()
        };
        if let Some(host_s) = url.host_str()
            && let Ok(ipv4) = host_s.parse::<std::net::Ipv4Addr>()
            && !raw_host.eq_ignore_ascii_case(&ipv4.to_string())
        {
            return Err(WasmError::permission_denied(
                "non-canonical IPv4 encoding in URL is not allowed",
            ));
        }
    }

    let Some(host_str) = url.host_str() else {
        return Err(WasmError::invalid_params("URL does not contain a host"));
    };

    if let Ok(ipv4) = host_str.parse::<std::net::Ipv4Addr>() {
        let ip_str = ipv4.to_string();
        let allowed = net_allowlist.iter().any(|pattern| {
            let pat = pattern.trim();
            !pat.contains('*') && pat.eq_ignore_ascii_case(&ip_str)
        });
        if !allowed {
            return Err(WasmError::permission_denied(format!(
                "IPv4 host '{ip_str}' is not permitted by plugin net allowlist"
            )));
        }
        return Ok(());
    }

    let unbracketed = host_str
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host_str);
    if let Ok(ipv6) = unbracketed.parse::<std::net::Ipv6Addr>() {
        if ipv6.to_ipv4_mapped().is_some() || ipv6.to_ipv4().is_some() {
            return Err(WasmError::permission_denied(
                "IPv4-mapped or IPv4-compatible IPv6 addresses are not allowed",
            ));
        }
        let ip_str = ipv6.to_string();
        let bracketed = format!("[{ip_str}]");
        let allowed = net_allowlist.iter().any(|pattern| {
            let pat = pattern.trim();
            !pat.contains('*')
                && (pat.eq_ignore_ascii_case(&ip_str) || pat.eq_ignore_ascii_case(&bracketed))
        });
        if !allowed {
            return Err(WasmError::permission_denied(format!(
                "IPv6 host '{bracketed}' is not permitted by plugin net allowlist"
            )));
        }
        return Ok(());
    }

    let normalized = host_str.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty()
        || normalized
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(WasmError::invalid_params("invalid domain in URL"));
    }
    let allowed = net_allowlist
        .iter()
        .any(|pattern| domain_matches_pattern(&normalized, pattern));
    if !allowed {
        return Err(WasmError::permission_denied(format!(
            "host '{normalized}' is not permitted by plugin net allowlist"
        )));
    }
    Ok(())
}

fn domain_matches_pattern(domain_lower: &str, raw_pattern: &str) -> bool {
    let pat = raw_pattern
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if pat.is_empty() || pat == "*" || pat == "*." {
        return false;
    }
    if let Some(suffix) = pat.strip_prefix("*.") {
        if suffix.is_empty() || suffix.contains('*') || !suffix.contains('.') {
            return false;
        }
        domain_lower.len() > suffix.len() + 1
            && domain_lower.ends_with(suffix)
            && domain_lower.as_bytes()[domain_lower.len() - suffix.len() - 1] == b'.'
    } else {
        !pat.contains('*') && domain_lower == pat
    }
}

/// Executes an outbound plugin HTTP request enforcing `permissions.net`, redirect re-validation,
/// and `SecretBroker` header injection over Vanora's `ring`-only `reqwest` client.
pub(crate) async fn execute_plugin_http_request(
    req: &HostHttpRequest,
    permissions: &PluginPermissions,
) -> WasmResult<HostHttpResponse> {
    let parsed_url = Url::parse(&req.url).map_err(|err| {
        WasmError::invalid_params(format!("invalid HTTP URL '{}': {err}", req.url))
    })?;
    validate_url_against_net_allowlist(&parsed_url, Some(&req.url), &permissions.net)?;

    let broker = SecretBroker::new(permissions.secret_envs.iter().cloned());
    let resolved_req = broker.apply_to_request(req, |var| std::env::var(var).ok())?;

    let method = Method::from_bytes(resolved_req.method.trim().as_bytes()).map_err(|err| {
        WasmError::invalid_params(format!(
            "invalid HTTP method '{}': {err}",
            resolved_req.method
        ))
    })?;

    let net_for_redirects = permissions.net.clone();
    let redirect_policy = Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many HTTP redirects");
        }
        match validate_url_against_net_allowlist(attempt.url(), None, &net_for_redirects) {
            Ok(()) => attempt.follow(),
            Err(err) => attempt.error(err.message),
        }
    });

    let timeout_ms = resolved_req
        .timeout_ms
        .unwrap_or(DEFAULT_HTTP_TIMEOUT_MS)
        .clamp(1, MAX_HTTP_TIMEOUT_MS);

    let client = crate::runtime::provider::http_client_builder()
        .redirect(redirect_policy)
        .timeout(Duration::from_millis(u64::from(timeout_ms)))
        .build()
        .map_err(|err| WasmError::runtime_error(format!("failed to build HTTP client: {err}")))?;

    let mut builder = client.request(method, parsed_url);
    for (name, value) in &resolved_req.headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
            WasmError::invalid_params(format!("invalid HTTP header name '{name}': {err}"))
        })?;
        let header_value = HeaderValue::from_str(value).map_err(|err| {
            WasmError::invalid_params(format!("invalid HTTP header value for '{name}': {err}"))
        })?;
        builder = builder.header(header_name, header_value);
    }
    if let Some(body) = resolved_req.body {
        if body.len() > MAX_PLUGIN_HTTP_BODY_BYTES {
            return Err(WasmError::resource_limit(
                "HTTP request body exceeds 16 MiB plugin limit",
            ));
        }
        builder = builder.body(body);
    }

    let response = builder.send().await.map_err(|err| {
        if err.is_timeout() {
            WasmError::timeout(format!("HTTP request timed out: {err}"))
        } else if err.is_redirect() {
            WasmError::permission_denied(format!("HTTP redirect rejected: {err}"))
        } else {
            WasmError::io_error(format!("HTTP request failed: {err}"))
        }
    })?;

    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_owned(),
                v.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect::<Vec<_>>();

    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| {
            WasmError::io_error(format!("failed reading HTTP response body: {err}"))
        })?;
        if body.len().saturating_add(chunk.len()) > MAX_PLUGIN_HTTP_BODY_BYTES {
            return Err(WasmError::resource_limit(
                "HTTP response body exceeds 16 MiB plugin limit",
            ));
        }
        body.extend_from_slice(&chunk);
    }

    Ok(HostHttpResponse {
        status,
        headers,
        body,
    })
}

fn parse_plugin_ask_questions(raw: &str) -> WasmResult<Vec<AskQuestion>> {
    #[derive(serde::Deserialize)]
    struct RawOption {
        label: String,
        #[serde(default)]
        description: Option<String>,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RawQuestion {
        question: String,
        #[serde(default)]
        header: Option<String>,
        #[serde(default)]
        options: Vec<RawOption>,
        #[serde(default, alias = "multi_select")]
        multi_select: bool,
    }

    fn convert(q: RawQuestion) -> AskQuestion {
        AskQuestion {
            question: q.question.trim().to_owned(),
            header: q
                .header
                .map(|h| h.trim().to_owned())
                .filter(|h| !h.is_empty()),
            options: q
                .options
                .into_iter()
                .map(|o| AskOption {
                    label: o.label.trim().to_owned(),
                    description: o
                        .description
                        .map(|d| d.trim().to_owned())
                        .filter(|d| !d.is_empty()),
                })
                .collect(),
            multi_select: q.multi_select,
        }
    }

    let val: Value = serde_json::from_str(raw)
        .map_err(|err| WasmError::invalid_params(format!("invalid ask-user JSON: {err}")))?;
    if let Some(arr) = val.get("questions").filter(|v| v.is_array()) {
        let parsed: Vec<RawQuestion> = serde_json::from_value(arr.clone()).map_err(|err| {
            WasmError::invalid_params(format!("invalid ask-user questions: {err}"))
        })?;
        Ok(parsed.into_iter().map(convert).collect())
    } else if val.is_array() {
        let parsed: Vec<RawQuestion> = serde_json::from_value(val).map_err(|err| {
            WasmError::invalid_params(format!("invalid ask-user questions: {err}"))
        })?;
        Ok(parsed.into_iter().map(convert).collect())
    } else if val.is_object() {
        let parsed: RawQuestion = serde_json::from_value(val).map_err(|err| {
            WasmError::invalid_params(format!("invalid ask-user question: {err}"))
        })?;
        Ok(vec![convert(parsed)])
    } else {
        Err(WasmError::invalid_params(
            "ask-user expects an array of questions or {\"questions\": [...]}",
        ))
    }
}

fn is_forbidden_plugin_component(component: &std::ffi::OsStr) -> bool {
    let lower = component.to_string_lossy().to_ascii_lowercase();
    lower == ".git" || lower == ".vanora" || lower.starts_with(".env")
}

fn check_plugin_relative_components(relative: &Path) -> WasmResult<()> {
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(WasmError::invalid_params(
                "path must be relative to the session working directory",
            ));
        };
        if is_forbidden_plugin_component(name) {
            return Err(WasmError::permission_denied(
                "cannot access protected path (.git, .env*, or .vanora)",
            ));
        }
    }
    Ok(())
}

fn resolve_confined_read_path(path: &str, cwd: &Path, allow_root_dir: bool) -> WasmResult<PathBuf> {
    if path.contains('\0') {
        return Err(WasmError::invalid_params("path must not contain NUL"));
    }
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "." {
        if allow_root_dir {
            return cwd
                .canonicalize()
                .map_err(|err| WasmError::io_error(format!("cannot resolve session cwd: {err}")));
        }
        return Err(WasmError::invalid_params("path must not be empty"));
    }

    let rel = Path::new(path);
    if rel.is_absolute()
        || path.starts_with('/')
        || path.starts_with('\\')
        || rel.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(WasmError::permission_denied(
            "path must be relative to the session working directory",
        ));
    }

    let mut normalized = PathBuf::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            _ => {
                return Err(WasmError::permission_denied(
                    "path must be relative to the session working directory",
                ));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        if allow_root_dir {
            return cwd
                .canonicalize()
                .map_err(|err| WasmError::io_error(format!("cannot resolve session cwd: {err}")));
        }
        return Err(WasmError::invalid_params("path must name a target"));
    }
    check_plugin_relative_components(&normalized)?;

    let canonical_cwd = cwd
        .canonicalize()
        .map_err(|err| WasmError::io_error(format!("cannot resolve session cwd: {err}")))?;
    let candidate = canonical_cwd.join(&normalized);
    let canonical_target = candidate.canonicalize().map_err(|err| {
        WasmError::io_error(format!("cannot resolve {}: {err}", candidate.display()))
    })?;
    if !canonical_target.starts_with(&canonical_cwd) {
        return Err(WasmError::permission_denied(
            "path escapes the session working directory",
        ));
    }
    if let Ok(resolved_rel) = canonical_target.strip_prefix(&canonical_cwd)
        && !resolved_rel.as_os_str().is_empty()
    {
        check_plugin_relative_components(resolved_rel)?;
    }
    if crate::runtime::permissions::is_protected_path(&canonical_target) {
        return Err(WasmError::permission_denied(
            "path is protected by permission policy",
        ));
    }
    Ok(canonical_target)
}

/// The files and folders that decide what a plugin is and may do: its manifest,
/// everything the manifest names, its signature, and the user's lock file. Only
/// an install or an update may change them, because those ask for approval.
pub(super) fn package_files(
    manifest: &PluginManifest,
    root: &Path,
    user_config_dir: &Path,
) -> Arc<[PathBuf]> {
    let component = manifest
        .runtime
        .as_ref()
        .map(|PluginRuntime::Wasm { entry, .. }| entry);
    let frontend = manifest.tui.as_ref().map(|tui| &tui.entry);
    let panels = manifest
        .ui
        .as_ref()
        .and_then(|ui| ui.tui.as_ref())
        .and_then(|tui| tui.entry.as_ref());
    let resources = &manifest.resources;
    let named = [component, frontend, panels, resources.mcp.as_ref()]
        .into_iter()
        .flatten()
        .chain(&resources.skills)
        .chain(&resources.prompts)
        .chain(&resources.subagents)
        .map(|path| root.join(path));
    ["plugin.json", SIGNATURE_FILE]
        .map(|name| root.join(name))
        .into_iter()
        .chain(named)
        .chain([user_config_dir.join("plugins.lock")])
        .collect()
}

/// Whether `target` is one of `files` or lies below one of them. File systems
/// may ignore the case of a name and know further names for the same file.
fn belongs_to_package(target: &Path, files: &[PathBuf]) -> bool {
    let comparable = |path: &Path| {
        let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        PathBuf::from(
            dunce::simplified(&resolved)
                .to_string_lossy()
                .to_lowercase(),
        )
    };
    let target = comparable(target);
    files
        .iter()
        .any(|file| target.starts_with(comparable(file)))
}

fn write_confined_plugin_file(
    path: &str,
    content: &[u8],
    cwd: &Path,
    session_permissions: Option<&crate::runtime::permissions::SessionPermissions>,
    package_files: &[PathBuf],
) -> WasmResult<String> {
    if content.len() > MAX_PLUGIN_FS_BYTES {
        return Err(WasmError::resource_limit(
            "file exceeds the 16 MiB plugin limit",
        ));
    }
    if path.is_empty() || path.contains('\0') {
        return Err(WasmError::invalid_params("path must not be empty"));
    }

    let mut normalized_parts = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => normalized_parts.push(part.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(WasmError::permission_denied(
                    "path must be relative to the session working directory",
                ));
            }
        }
    }
    if normalized_parts.is_empty() {
        return Err(WasmError::invalid_params(
            "path must name a file inside the session working directory",
        ));
    }
    let relative = normalized_parts.iter().collect::<PathBuf>();
    check_plugin_relative_components(&relative)?;
    if crate::runtime::permissions::is_protected_path(&relative) {
        return Err(WasmError::permission_denied(
            "cannot write to protected path (.git, .env*, or .vanora)",
        ));
    }

    if let Some(permissions) = session_permissions {
        if permissions.plan.is_active() {
            return Err(WasmError::permission_denied(
                "file writes are disabled in plan mode",
            ));
        }
        if permissions.effective_sandbox_mode()
            == crate::runtime::permissions::SandboxMode::ReadOnly
        {
            return Err(WasmError::permission_denied(
                "file writes are disabled in read-only mode",
            ));
        }
        let rel_str = relative.to_string_lossy().replace('\\', "/");
        let write_input = json!({ "path": rel_str });
        let decision = crate::runtime::permissions::decide(
            &crate::runtime::permissions::PermissionCall::new("write", &write_input),
            &permissions.context(crate::runtime::permissions::Boundary::InsideSandbox),
        );
        if !decision.is_allowed() {
            return Err(WasmError::permission_denied(decision.reason));
        }
    }

    let canonical_cwd = cwd
        .canonicalize()
        .map_err(|err| WasmError::io_error(format!("cannot resolve session cwd: {err}")))?;
    let (file_name, parent_parts) = normalized_parts
        .split_last()
        .ok_or_else(|| WasmError::invalid_params("path must name a file"))?;

    let mut current = canonical_cwd.clone();
    for part in parent_parts {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let resolved = current.canonicalize().map_err(|err| {
                        WasmError::io_error(format!(
                            "cannot resolve parent {}: {err}",
                            current.display()
                        ))
                    })?;
                    if !resolved.starts_with(&canonical_cwd) {
                        return Err(WasmError::permission_denied(
                            "path escapes the session working directory",
                        ));
                    }
                    if let Ok(resolved_rel) = resolved.strip_prefix(&canonical_cwd)
                        && !resolved_rel.as_os_str().is_empty()
                    {
                        check_plugin_relative_components(resolved_rel)?;
                    }
                    if !resolved.is_dir() {
                        return Err(WasmError::invalid_params("parent path is not a directory"));
                    }
                    current = resolved;
                } else if !meta.is_dir() {
                    return Err(WasmError::invalid_params("parent path is not a directory"));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => {
                        return Err(WasmError::io_error(format!(
                            "cannot create {}: {err}",
                            current.display()
                        )));
                    }
                }
                let meta = fs::symlink_metadata(&current).map_err(|err| {
                    WasmError::io_error(format!("cannot inspect {}: {err}", current.display()))
                })?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(WasmError::permission_denied(
                        "parent path changed to a non-directory or symlink",
                    ));
                }
                let resolved = current.canonicalize().map_err(|err| {
                    WasmError::io_error(format!("cannot resolve {}: {err}", current.display()))
                })?;
                if !resolved.starts_with(&canonical_cwd) {
                    return Err(WasmError::permission_denied(
                        "path escapes the session working directory",
                    ));
                }
                if let Ok(resolved_rel) = resolved.strip_prefix(&canonical_cwd)
                    && !resolved_rel.as_os_str().is_empty()
                {
                    check_plugin_relative_components(resolved_rel)?;
                }
                current = resolved;
            }
            Err(error) => {
                return Err(WasmError::io_error(format!(
                    "cannot inspect {}: {error}",
                    current.display()
                )));
            }
        }
    }

    let target = current.join(file_name);
    if belongs_to_package(&target, package_files) {
        return Err(WasmError::permission_denied(
            "a plugin cannot change its own package or plugins.lock",
        ));
    }
    write_plugin_leaf(&current, file_name, &target, &canonical_cwd, content)?;
    Ok(target.to_string_lossy().into_owned())
}

#[cfg(unix)]
fn write_plugin_leaf(
    parent: &Path,
    file_name: &std::ffi::OsStr,
    target: &Path,
    canonical_cwd: &Path,
    bytes: &[u8],
) -> WasmResult<()> {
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
    .map_err(|err| {
        WasmError::io_error(format!(
            "cannot open parent directory {}: {err}",
            parent.display()
        ))
    })?;
    let opened_parent_stat = fstat(&parent_fd)
        .map_err(|err| WasmError::io_error(format!("cannot inspect parent directory: {err}")))?;
    if FileType::from_raw_mode(opened_parent_stat.st_mode) != FileType::Directory {
        return Err(WasmError::invalid_params("parent path is not a directory"));
    }

    #[cfg(target_os = "linux")]
    let canonical_parent = std::fs::read_link(format!("/proc/self/fd/{}", parent_fd.as_raw_fd()))
        .or_else(|_| parent.canonicalize())
        .map_err(|err| WasmError::io_error(format!("cannot resolve target parent: {err}")))?;
    #[cfg(not(target_os = "linux"))]
    let canonical_parent = parent
        .canonicalize()
        .map_err(|err| WasmError::io_error(format!("cannot resolve target parent: {err}")))?;

    let canonical_parent_stat = stat(&canonical_parent)
        .map_err(|err| WasmError::io_error(format!("cannot inspect canonical parent: {err}")))?;
    if opened_parent_stat.st_dev != canonical_parent_stat.st_dev
        || opened_parent_stat.st_ino != canonical_parent_stat.st_ino
    {
        return Err(WasmError::permission_denied(
            "target parent changed before write",
        ));
    }
    if !canonical_parent.starts_with(canonical_cwd) {
        return Err(WasmError::permission_denied(
            "path escapes the session working directory",
        ));
    }
    if let Ok(resolved_rel) = canonical_parent.strip_prefix(canonical_cwd)
        && !resolved_rel.as_os_str().is_empty()
    {
        check_plugin_relative_components(resolved_rel)?;
    }

    let flags = OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let (handle, inspected) = match statat(&parent_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(inspected) => {
            if FileType::from_raw_mode(inspected.st_mode) != FileType::RegularFile {
                return Err(WasmError::permission_denied(format!(
                    "cannot write {}: target is a symlink or non-regular file",
                    target.display()
                )));
            }
            let handle = openat(&parent_fd, file_name, flags, Mode::empty()).map_err(|err| {
                WasmError::io_error(format!("cannot open {}: {err}", target.display()))
            })?;
            (handle, Some(inspected))
        }
        Err(Errno::NOENT) => {
            let handle = openat(
                &parent_fd,
                file_name,
                flags | OFlags::CREATE | OFlags::EXCL,
                Mode::from_bits_truncate(0o666),
            )
            .map_err(|err| {
                WasmError::io_error(format!("cannot create {}: {err}", target.display()))
            })?;
            (handle, None)
        }
        Err(err) => {
            return Err(WasmError::io_error(format!(
                "cannot inspect {}: {err}",
                target.display()
            )));
        }
    };

    let opened = fstat(&handle).map_err(|err| {
        WasmError::io_error(format!("cannot inspect {}: {err}", target.display()))
    })?;
    if FileType::from_raw_mode(opened.st_mode) != FileType::RegularFile {
        return Err(WasmError::permission_denied(format!(
            "cannot write {}: target is not a regular file",
            target.display()
        )));
    }
    if let Some(inspected) = inspected
        && (opened.st_dev != inspected.st_dev || opened.st_ino != inspected.st_ino)
    {
        return Err(WasmError::permission_denied(format!(
            "cannot write {}: target changed as it was opened",
            target.display()
        )));
    }
    let mut file = File::from(handle);
    file.set_len(0).map_err(|err| {
        WasmError::io_error(format!("cannot truncate {}: {err}", target.display()))
    })?;
    file.write_all(bytes)
        .map_err(|err| WasmError::io_error(format!("cannot write {}: {err}", target.display())))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_plugin_leaf(
    parent: &Path,
    _file_name: &std::ffi::OsStr,
    target: &Path,
    canonical_cwd: &Path,
    bytes: &[u8],
) -> WasmResult<()> {
    let canonical_parent = parent
        .canonicalize()
        .map_err(|err| WasmError::io_error(format!("cannot resolve target parent: {err}")))?;
    if !canonical_parent.starts_with(canonical_cwd) {
        return Err(WasmError::permission_denied(
            "path escapes the session working directory",
        ));
    }
    if let Ok(resolved_rel) = canonical_parent.strip_prefix(canonical_cwd)
        && !resolved_rel.as_os_str().is_empty()
    {
        check_plugin_relative_components(resolved_rel)?;
    }
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(WasmError::permission_denied(format!(
                    "cannot write {}: target is a symlink or non-regular file",
                    target.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(WasmError::io_error(format!(
                "cannot inspect {}: {err}",
                target.display()
            )));
        }
    }
    fs::write(target, bytes)
        .map_err(|err| WasmError::io_error(format!("cannot write {}: {err}", target.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{
        AgentSession, CancellationToken, SessionStore,
        session_tree::branch_navigation_tests::run_config,
    };

    #[test]
    fn a_plugin_cannot_write_the_files_that_define_it() {
        let user = tempfile::tempdir().unwrap();
        let root = user.path().join("plugins/demo");
        fs::create_dir_all(root.join("skills")).unwrap();
        for name in ["plugin.json", "plugin.wasm", "servers.json"] {
            fs::write(root.join(name), "original").unwrap();
        }
        fs::write(user.path().join("plugins.lock"), "original").unwrap();
        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 2,
            "id": "demo",
            "version": "1.0.0",
            "runtime": { "kind": "wasm", "entry": "./plugin.wasm" },
            "resources": { "skills": ["skills"], "mcp": "servers.json" },
        }))
        .unwrap();
        let files = package_files(&manifest, &root.canonicalize().unwrap(), user.path());
        let write = |path: &str, cwd: &Path| {
            write_confined_plugin_file(path, b"changed", cwd, None, &files)
        };
        let mut protected = vec![
            "plugin.json",
            "PLUGIN.JSON",
            "plugin.wasm",
            "plugin.sig",
            "servers.json",
            "skills/new/SKILL.md",
        ];
        if cfg!(windows) {
            // Another name of the same contents.
            protected.push("plugin.json::$DATA");
        }
        for path in protected {
            let error = write(path, &root).unwrap_err();
            assert_eq!(error.code, WasmErrorCode::PermissionDenied, "{path}");
        }
        assert!(write("plugins.lock", user.path()).is_err());
        for path in ["plugins/demo/plugin.json", "plugins.lock"] {
            let contents = fs::read_to_string(user.path().join(path)).unwrap();
            assert_eq!(contents, "original");
        }
        write("notes/today.md", &root).unwrap();
    }

    // Only an invocation bound to a real session exercises both the bridge permissions
    // and the accounting seen by a reader after the process exits.
    #[tokio::test]
    async fn plugin_usage_requires_write_access_and_stays_out_of_conversation_history() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let store = SessionStore::from_data_dir(root);
        let session = AgentSession::create(run_config(root), store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let id = session.session_id().unwrap();
        let mut bridge = WasmHostBridge {
            facilities: Default::default(),
            plugin_id: PluginId("usage-fixture".into()),
            permissions: serde_json::from_value(json!({"session":"read"})).unwrap(),
            requires: Vec::new(),
            config_json: Arc::default(),
            cwd: root.to_owned(),
            session_id: id.to_string(),
            view_only: false,
            actions: Some(session.plugin_actions(&CancellationToken::new())),
            aborts_turn: AtomicBool::new(false),
            kv_store: None,
            fallback_kv_dir: root.to_owned(),
            dynamic_workspace_kv: Mutex::new(None),
            snapshot_rx: None,
            bound_services: Arc::default(),
            package_files: Arc::default(),
        };
        let record = json!({
            "kind":"subagent", "note":"explorer", "provider":"fixture", "model":"child",
            "usage":{"input":21, "output":7, "cacheRead":12, "cost":{"total":0.25}}
        });
        let encoded = record.to_string();
        assert_eq!(
            bridge
                .session_read("appendUsage", &encoded)
                .await
                .unwrap_err()
                .code,
            WasmErrorCode::PermissionDenied
        );
        bridge.permissions = serde_json::from_value(json!({"appendUsage":true})).unwrap();
        bridge.view_only = true;
        assert_eq!(
            bridge
                .session_read("appendUsage", &encoded)
                .await
                .unwrap_err()
                .code,
            WasmErrorCode::PermissionDenied
        );
        bridge.view_only = false;
        let mut invalid = record.clone();
        invalid["usage"]["cost"]["total"] = json!(-1);
        assert_eq!(
            bridge
                .session_read("appendUsage", &invalid.to_string())
                .await
                .unwrap_err()
                .code,
            WasmErrorCode::InvalidParams
        );
        bridge.session_read("appendUsage", &encoded).await.unwrap();
        let resumed = AgentSession::resume(run_config(root), store, id).unwrap();
        let stats = resumed.session_stats();
        assert_eq!(stats.tokens.total, 40);
        assert_eq!(stats.cost_by_model["fixture/child"], 0.25);
        assert_eq!(stats.total_messages, 0);
        assert!(
            resumed
                .session_read_handle()
                .unwrap()
                .load_flat()
                .unwrap()
                .messages
                .is_empty()
        );

        let memory = AgentSession::new(run_config(root)).unwrap();
        let actions = memory.plugin_actions(&CancellationToken::new());
        actions
            .call("session.appendUsage", record, &bridge.permissions)
            .await
            .unwrap();
        assert_eq!(memory.session_stats().cost, 0.25);
    }
}
