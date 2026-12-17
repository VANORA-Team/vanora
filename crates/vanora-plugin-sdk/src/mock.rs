//! Thread-local mock host and native plugin runner for host-side unit testing.

use std::{
    borrow::Borrow,
    cell::RefCell,
    collections::BTreeMap,
    path::{Component, Path},
    sync::{Arc, Mutex, PoisonError},
};

use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    Plugin, dispatch_activate, dispatch_command, dispatch_config_change, dispatch_context_build,
    dispatch_hook, dispatch_seam, dispatch_service, dispatch_tool, dispatch_tui_init,
    dispatch_tui_update,
    registrar::{HookEvent, Registrations, SeamKind},
    types::{
        CommandOutput, ContextItemMeta, ContextProjectionPatch, ExecOutput, HttpRequest,
        HttpResponse, PluginError, PluginResult, QueueMode, SessionCtx, ToolDescriptor, ToolOutput,
    },
};

type FsWriteHook = dyn Fn(&str, &[u8]) -> PluginResult<String> + Send + Sync;
type HttpHook = dyn Fn(HttpRequest) -> PluginResult<HttpResponse> + Send + Sync;
type ExecHook =
    dyn Fn(&str, &[String], Option<&str>, Option<u32>) -> PluginResult<ExecOutput> + Send + Sync;
type ToolCallHook = dyn Fn(&str, Value) -> PluginResult<ToolOutput> + Send + Sync;
type SessionReadHook = dyn Fn(&str, Value) -> PluginResult<Value> + Send + Sync;
type JsonHook = dyn Fn(Value) -> PluginResult<Value> + Send + Sync;
type ServiceHook = dyn Fn(&str, &str, Value) -> PluginResult<Value> + Send + Sync;

#[derive(Default)]
struct MockHostInner {
    config_json: Option<String>,
    aborted: bool,
    logs: Vec<(String, String)>,
    notifications: Vec<(String, String)>,
    files: BTreeMap<String, Vec<u8>>,
    kv: BTreeMap<(String, String), Vec<u8>>,
    tools: Vec<ToolDescriptor>,
    session_info: Value,
    session_messages: Vec<Value>,
    session_entries: Vec<Value>,
    model_info: Value,
    settings: BTreeMap<String, Value>,
    enqueued_prompts: Vec<(QueueMode, String)>,
    abort_reasons: Vec<String>,
    fs_write_hook: Option<Arc<FsWriteHook>>,
    http_hook: Option<Arc<HttpHook>>,
    exec_hook: Option<Arc<ExecHook>>,
    tool_call_hook: Option<Arc<ToolCallHook>>,
    session_read_hook: Option<Arc<SessionReadHook>>,
    ask_user_hook: Option<Arc<JsonHook>>,
    llm_sample_hook: Option<Arc<JsonHook>>,
    spawn_subagent_hook: Option<Arc<JsonHook>>,
    service_hook: Option<Arc<ServiceHook>>,
}

/// Thread-safe, interior-mutable mock implementation of `vanora:plugin/host@2.0.0`.
///
/// Wrap plugin invocations in [`MockHost::scope`] to test Wasm plugins natively via `cargo test`
/// without compiling to `wasm32-wasip2`.
#[derive(Clone, Default)]
pub struct MockHost {
    inner: Arc<Mutex<MockHostInner>>,
}

impl std::fmt::Debug for MockHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.lock();
        formatter
            .debug_struct("MockHost")
            .field("aborted", &guard.aborted)
            .field("logs", &guard.logs.len())
            .field("files", &guard.files.len())
            .field("kv", &guard.kv.len())
            .finish()
    }
}

thread_local! {
    static CURRENT_MOCK: RefCell<Option<MockHost>> = const { RefCell::new(None) };
}

pub(crate) fn with_current_mock<R>(f: impl FnOnce(Option<&MockHost>) -> R) -> R {
    CURRENT_MOCK.with(|slot| {
        let current = slot.borrow().clone();
        f(current.as_ref())
    })
}

struct ScopeGuard {
    previous: Option<MockHost>,
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        let prev = self.previous.take();
        CURRENT_MOCK.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

impl MockHost {
    /// Construct an empty `MockHost` with in-memory filesystem, KV store, and log capture.
    pub fn new() -> Self {
        Self::default()
    }

    /// Install `mock` as the active host for the duration of `f` on the current thread.
    ///
    /// Accepts either an owned `MockHost` or `&MockHost`; clones share the same underlying state.
    pub fn scope<M, R>(mock: M, f: impl FnOnce() -> R) -> R
    where
        M: Borrow<MockHost>,
    {
        let next = mock.borrow().clone();
        let previous = CURRENT_MOCK.with(|slot| slot.borrow_mut().replace(next));
        let _guard = ScopeGuard { previous };
        f()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MockHostInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn with_config_json(self, config_json: impl Into<String>) -> Self {
        self.lock().config_json = Some(config_json.into());
        self
    }

    pub fn with_config<T: Serialize>(self, config: &T) -> PluginResult<Self> {
        let json = serde_json::to_string(config)?;
        Ok(self.with_config_json(json))
    }

    pub fn set_aborted(&self, aborted: bool) {
        self.lock().aborted = aborted;
    }

    pub fn with_aborted(self, aborted: bool) -> Self {
        self.set_aborted(aborted);
        self
    }

    pub fn with_file(self, path: impl AsRef<str>, content: impl Into<Vec<u8>>) -> Self {
        let normalized = normalize_virtual_path(path.as_ref())
            .unwrap_or_else(|_| path.as_ref().trim_start_matches("./").replace('\\', "/"));
        self.lock().files.insert(normalized, content.into());
        self
    }

    pub fn with_tools(self, tools: Vec<ToolDescriptor>) -> Self {
        self.lock().tools = tools;
        self
    }

    pub fn with_session_info(self, info: Value) -> Self {
        self.lock().session_info = info;
        self
    }

    pub fn with_session_messages(self, messages: Vec<Value>) -> Self {
        self.lock().session_messages = messages;
        self
    }

    pub fn with_session_entries(self, entries: Vec<Value>) -> Self {
        self.lock().session_entries = entries;
        self
    }

    pub fn with_model_info(self, model_info: Value) -> Self {
        self.lock().model_info = model_info;
        self
    }

    pub fn with_setting(self, key: impl Into<String>, value: Value) -> Self {
        self.lock().settings.insert(key.into(), value);
        self
    }

    pub fn on_fs_write<F>(self, hook: F) -> Self
    where
        F: Fn(&str, &[u8]) -> PluginResult<String> + Send + Sync + 'static,
    {
        self.lock().fs_write_hook = Some(Arc::new(hook));
        self
    }

    pub fn on_http_send<F>(self, hook: F) -> Self
    where
        F: Fn(HttpRequest) -> PluginResult<HttpResponse> + Send + Sync + 'static,
    {
        self.lock().http_hook = Some(Arc::new(hook));
        self
    }

    pub fn on_exec<F>(self, hook: F) -> Self
    where
        F: Fn(&str, &[String], Option<&str>, Option<u32>) -> PluginResult<ExecOutput>
            + Send
            + Sync
            + 'static,
    {
        self.lock().exec_hook = Some(Arc::new(hook));
        self
    }

    pub fn on_tool_call<F>(self, hook: F) -> Self
    where
        F: Fn(&str, Value) -> PluginResult<ToolOutput> + Send + Sync + 'static,
    {
        self.lock().tool_call_hook = Some(Arc::new(hook));
        self
    }

    pub fn on_session_read<F>(self, hook: F) -> Self
    where
        F: Fn(&str, Value) -> PluginResult<Value> + Send + Sync + 'static,
    {
        self.lock().session_read_hook = Some(Arc::new(hook));
        self
    }

    pub fn on_ask_user<F>(self, hook: F) -> Self
    where
        F: Fn(Value) -> PluginResult<Value> + Send + Sync + 'static,
    {
        self.lock().ask_user_hook = Some(Arc::new(hook));
        self
    }

    pub fn on_llm_sample<F>(self, hook: F) -> Self
    where
        F: Fn(Value) -> PluginResult<Value> + Send + Sync + 'static,
    {
        self.lock().llm_sample_hook = Some(Arc::new(hook));
        self
    }

    /// Answer `spawn-subagent` requests with `hook`. The hook returns the
    /// `{content, isError, details}` shape the host replies with.
    pub fn on_spawn_subagent<F>(self, hook: F) -> Self
    where
        F: Fn(Value) -> PluginResult<Value> + Send + Sync + 'static,
    {
        self.lock().spawn_subagent_hook = Some(Arc::new(hook));
        self
    }

    pub fn on_call_service<F>(self, hook: F) -> Self
    where
        F: Fn(&str, &str, Value) -> PluginResult<Value> + Send + Sync + 'static,
    {
        self.lock().service_hook = Some(Arc::new(hook));
        self
    }

    /// Snapshot all `(level, message)` log entries recorded so far.
    pub fn logs(&self) -> Vec<(String, String)> {
        self.lock().logs.clone()
    }

    /// Snapshot all `(level, message)` user notifications recorded so far.
    pub fn notifications(&self) -> Vec<(String, String)> {
        self.lock().notifications.clone()
    }

    /// Snapshot all files currently stored in the mock workspace filesystem.
    pub fn written_files(&self) -> BTreeMap<String, Vec<u8>> {
        self.lock().files.clone()
    }

    /// Read a UTF-8 file from the mock workspace filesystem if present.
    pub fn read_written_string(&self, path: &str) -> Option<String> {
        let key = normalize_virtual_path(path).ok()?;
        let bytes = self.lock().files.get(&key)?.clone();
        String::from_utf8(bytes).ok()
    }

    /// Snapshot all enqueued loop prompts `(mode, prompt)`.
    pub fn enqueued_prompts(&self) -> Vec<(QueueMode, String)> {
        self.lock().enqueued_prompts.clone()
    }

    /// Snapshot all loop abort reasons requested by the plugin.
    pub fn abort_reasons(&self) -> Vec<String> {
        self.lock().abort_reasons.clone()
    }

    pub(crate) fn set_config_json_if_unset(&self, config_json: &str) {
        let mut guard = self.lock();
        if guard.config_json.is_none() {
            guard.config_json = Some(config_json.to_owned());
        }
    }

    pub(crate) fn set_config_json(&self, config_json: &str) {
        self.lock().config_json = Some(config_json.to_owned());
    }

    pub(crate) fn config_json(&self) -> String {
        self.lock()
            .config_json
            .clone()
            .unwrap_or_else(|| "{}".to_owned())
    }

    pub(crate) fn aborted(&self) -> bool {
        self.lock().aborted
    }

    pub(crate) fn record_log(&self, level: &str, message: &str) {
        self.lock()
            .logs
            .push((level.to_owned(), message.to_owned()));
    }

    pub(crate) fn record_notification(&self, level: &str, message: &str) {
        self.lock()
            .notifications
            .push((level.to_owned(), message.to_owned()));
    }

    pub(crate) fn handle_fs_read(&self, path: &str) -> PluginResult<Vec<u8>> {
        let normalized = normalize_virtual_path(path)?;
        self.lock()
            .files
            .get(&normalized)
            .cloned()
            .ok_or_else(|| PluginError::io_error(format!("file not found: {normalized}")))
    }

    pub(crate) fn handle_fs_write(&self, path: &str, content: &[u8]) -> PluginResult<String> {
        let hook = self.lock().fs_write_hook.clone();
        if let Some(hook) = hook {
            return hook(path, content);
        }
        let normalized = normalize_virtual_path(path)?;
        self.lock()
            .files
            .insert(normalized.clone(), content.to_vec());
        Ok(normalized)
    }

    pub(crate) fn handle_fs_list(&self, path: &str) -> PluginResult<Vec<String>> {
        let prefix = if path.is_empty() || path == "." {
            String::new()
        } else {
            let normalized = normalize_virtual_path(path)?;
            format!("{normalized}/")
        };
        let guard = self.lock();
        let mut entries = std::collections::BTreeSet::new();
        for key in guard.files.keys() {
            if let Some(rest) = key.strip_prefix(&prefix) {
                let name = rest.split('/').next().unwrap_or_default();
                if !name.is_empty() {
                    entries.insert(name.to_owned());
                }
            }
        }
        Ok(entries.into_iter().collect())
    }

    pub(crate) fn handle_http_send(&self, req: HttpRequest) -> PluginResult<HttpResponse> {
        let hook = self.lock().http_hook.clone();
        match hook {
            Some(hook) => hook(req),
            None => Err(PluginError::unsupported(
                "MockHost has no HTTP handler configured; call MockHost::on_http_send",
            )),
        }
    }

    pub(crate) fn handle_exec_command(
        &self,
        program: &str,
        args: &[String],
        cwd: Option<&str>,
        timeout_ms: Option<u32>,
    ) -> PluginResult<String> {
        let hook = self.lock().exec_hook.clone();
        match hook {
            Some(hook) => {
                let out = hook(program, args, cwd, timeout_ms)?;
                Ok(serde_json::to_string(&out)?)
            }
            None => Err(PluginError::unsupported(
                "MockHost has no exec handler configured; call MockHost::on_exec",
            )),
        }
    }

    pub(crate) fn handle_call_tool(&self, name: &str, input_json: &str) -> PluginResult<String> {
        let input: Value = serde_json::from_str(input_json)?;
        let hook = self.lock().tool_call_hook.clone();
        match hook {
            Some(hook) => {
                let out = hook(name, input)?;
                Ok(serde_json::to_string(&out)?)
            }
            None => Err(PluginError::unsupported(format!(
                "MockHost has no tool handler configured for {name:?}; call MockHost::on_tool_call"
            ))),
        }
    }

    pub(crate) fn handle_list_tools(&self) -> PluginResult<String> {
        let tools = self.lock().tools.clone();
        Ok(serde_json::to_string(&tools)?)
    }

    pub(crate) fn handle_session_read(&self, op: &str, params_json: &str) -> PluginResult<String> {
        let params: Value = if params_json.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(params_json)?
        };
        let hook = self.lock().session_read_hook.clone();
        if let Some(hook) = hook {
            let out = hook(op, params)?;
            return Ok(serde_json::to_string(&out)?);
        }
        let guard = self.lock();
        let value = match op {
            "info" => guard.session_info.clone(),
            "messages" => {
                let total = guard.session_messages.len();
                let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .min(1000) as usize;
                let page: Vec<Value> = guard
                    .session_messages
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .cloned()
                    .collect();
                json!({ "messages": page, "total": total })
            }
            "entries" => {
                json!({
                    "entries": guard.session_entries,
                    "total": guard.session_entries.len(),
                })
            }
            other => {
                return Err(PluginError::unsupported(format!(
                    "unsupported session-read op: {other}"
                )));
            }
        };
        Ok(serde_json::to_string(&value)?)
    }

    pub(crate) fn handle_model_info(&self) -> PluginResult<String> {
        let value = self.lock().model_info.clone();
        Ok(serde_json::to_string(&value)?)
    }

    pub(crate) fn handle_settings_get(&self, key: &str) -> PluginResult<String> {
        let value = self
            .lock()
            .settings
            .get(key)
            .cloned()
            .unwrap_or(Value::Null);
        Ok(serde_json::to_string(&value)?)
    }

    pub(crate) fn handle_kv_get(&self, scope: &str, key: &str) -> PluginResult<Option<Vec<u8>>> {
        Ok(self
            .lock()
            .kv
            .get(&(scope.to_owned(), key.to_owned()))
            .cloned())
    }

    pub(crate) fn handle_kv_set(&self, scope: &str, key: &str, value: &[u8]) -> PluginResult<()> {
        self.lock()
            .kv
            .insert((scope.to_owned(), key.to_owned()), value.to_vec());
        Ok(())
    }

    pub(crate) fn handle_kv_delete(&self, scope: &str, key: &str) -> PluginResult<()> {
        self.lock().kv.remove(&(scope.to_owned(), key.to_owned()));
        Ok(())
    }

    pub(crate) fn handle_ask_user(&self, questions_json: &str) -> PluginResult<String> {
        let questions: Value = serde_json::from_str(questions_json)?;
        let hook = self.lock().ask_user_hook.clone();
        match hook {
            Some(hook) => Ok(serde_json::to_string(&hook(questions)?)?),
            None => Err(PluginError::unsupported(
                "MockHost has no ask-user handler configured; call MockHost::on_ask_user",
            )),
        }
    }

    pub(crate) fn handle_loop_enqueue(&self, mode: QueueMode, prompt: &str) -> PluginResult<()> {
        self.lock().enqueued_prompts.push((mode, prompt.to_owned()));
        Ok(())
    }

    pub(crate) fn handle_loop_abort(&self, reason: &str) -> PluginResult<()> {
        let mut guard = self.lock();
        guard.aborted = true;
        guard.abort_reasons.push(reason.to_owned());
        Ok(())
    }

    pub(crate) fn handle_llm_sample(&self, request_json: &str) -> PluginResult<String> {
        let req: Value = serde_json::from_str(request_json)?;
        let hook = self.lock().llm_sample_hook.clone();
        match hook {
            Some(hook) => Ok(serde_json::to_string(&hook(req)?)?),
            None => Err(PluginError::unsupported(
                "MockHost has no llm-sample handler configured; call MockHost::on_llm_sample",
            )),
        }
    }

    pub(crate) fn handle_spawn_subagent(&self, request_json: &str) -> PluginResult<String> {
        let req: Value = serde_json::from_str(request_json)?;
        let hook = self.lock().spawn_subagent_hook.clone();
        match hook {
            Some(hook) => Ok(serde_json::to_string(&hook(req)?)?),
            None => Err(PluginError::unsupported(
                "MockHost has no spawn-subagent handler configured; call MockHost::on_spawn_subagent",
            )),
        }
    }

    pub(crate) fn handle_call_service(
        &self,
        service: &str,
        method: &str,
        payload_json: &str,
    ) -> PluginResult<String> {
        let payload: Value = serde_json::from_str(payload_json)?;
        let hook = self.lock().service_hook.clone();
        match hook {
            Some(hook) => Ok(serde_json::to_string(&hook(service, method, payload)?)?),
            None => Err(PluginError::unsupported(format!(
                "MockHost has no service handler configured for {service}.{method}"
            ))),
        }
    }
}

fn normalize_virtual_path(raw: &str) -> PluginResult<String> {
    if raw.is_empty() {
        return Err(PluginError::invalid_params("path must not be empty"));
    }
    if raw.contains('\0') {
        return Err(PluginError::invalid_params("path must not contain NUL"));
    }
    let normalized_slashes = raw.replace('\\', "/");
    if normalized_slashes.starts_with('/')
        || (normalized_slashes.len() >= 3
            && normalized_slashes.as_bytes()[0].is_ascii_alphabetic()
            && normalized_slashes.as_bytes()[1] == b':'
            && normalized_slashes.as_bytes()[2] == b'/')
    {
        return Err(PluginError::permission_denied(
            "path must be relative to the session working directory",
        ));
    }
    let mut parts = Vec::new();
    for component in Path::new(&normalized_slashes).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                let text = part.to_string_lossy();
                if text.eq_ignore_ascii_case(".git") || text.eq_ignore_ascii_case(".vanora") {
                    return Err(PluginError::permission_denied(
                        "cannot access protected directory (.git or .vanora)",
                    ));
                }
                parts.push(text.into_owned());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(PluginError::permission_denied(
                    "path must not escape the session working directory",
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(PluginError::invalid_params(
            "path must name a file inside the session working directory",
        ));
    }
    Ok(parts.join("/"))
}

/// Native harness that drives a [`Plugin`] implementation through the exact JSON wire contracts
/// used by the `vanora-plugin` Wasm world.
pub struct NativePluginRunner<P: Plugin> {
    plugin: P,
}

impl<P: Plugin> Default for NativePluginRunner<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P: Plugin> NativePluginRunner<P> {
    pub fn new() -> Self {
        Self {
            plugin: P::default(),
        }
    }

    pub fn from_plugin(plugin: P) -> Self {
        Self { plugin }
    }

    pub fn plugin(&self) -> &P {
        &self.plugin
    }

    /// Run `activate` with raw JSON config and return the raw registration JSON string.
    pub fn activate_raw(&self, config_json: &str) -> PluginResult<String> {
        with_current_mock(|mock| {
            if let Some(host) = mock {
                host.set_config_json_if_unset(config_json);
            }
        });
        dispatch_activate(&self.plugin, config_json)
    }

    /// Run `activate` and deserialize the resulting [`Registrations`].
    pub fn activate(&self, config_json: &str) -> PluginResult<Registrations> {
        let raw = self.activate_raw(config_json)?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Run `activate("{}")` using default plugin configuration.
    pub fn activate_default(&self) -> PluginResult<Registrations> {
        self.activate("{}")
    }

    pub fn on_config_change(&self, config_json: &str) -> PluginResult<()> {
        with_current_mock(|mock| {
            if let Some(host) = mock {
                host.set_config_json(config_json);
            }
        });
        dispatch_config_change(&self.plugin, config_json)
    }

    pub fn shutdown(&self) {
        self.plugin.shutdown();
    }

    pub fn execute_tool_raw(
        &self,
        name: &str,
        input_json: &str,
        ctx: &SessionCtx,
    ) -> PluginResult<String> {
        dispatch_tool(&self.plugin, name, input_json, ctx)
    }

    pub fn execute_tool(
        &self,
        name: &str,
        input: Value,
        ctx: &SessionCtx,
    ) -> PluginResult<ToolOutput> {
        let input_json = serde_json::to_string(&input)?;
        let raw = self.execute_tool_raw(name, &input_json, ctx)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn execute_command_raw(
        &self,
        name: &str,
        args: &str,
        ctx: &SessionCtx,
    ) -> PluginResult<String> {
        dispatch_command(&self.plugin, name, args, ctx)
    }

    pub fn execute_command(
        &self,
        name: &str,
        args: &str,
        ctx: &SessionCtx,
    ) -> PluginResult<CommandOutput> {
        let raw = self.execute_command_raw(name, args, ctx)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn on_hook_raw(
        &self,
        event: &str,
        payload_json: &str,
        ctx: &SessionCtx,
    ) -> PluginResult<String> {
        dispatch_hook(&self.plugin, event, payload_json, ctx)
    }

    pub fn on_hook(&self, event: &str, payload: Value, ctx: &SessionCtx) -> PluginResult<Value> {
        let payload_json = serde_json::to_string(&payload)?;
        let raw = self.on_hook_raw(event, &payload_json, ctx)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn on_hook_event(
        &self,
        event: HookEvent,
        payload: Value,
        ctx: &SessionCtx,
    ) -> PluginResult<Value> {
        self.on_hook(event.as_str(), payload, ctx)
    }

    pub fn on_context_build(
        &self,
        items: &[ContextItemMeta],
        ctx: &SessionCtx,
    ) -> PluginResult<ContextProjectionPatch> {
        dispatch_context_build(&self.plugin, items, ctx)
    }

    pub fn handle_service_raw(
        &self,
        service: &str,
        method: &str,
        payload_json: &str,
    ) -> PluginResult<String> {
        dispatch_service(&self.plugin, service, method, payload_json)
    }

    pub fn handle_service(
        &self,
        service: &str,
        method: &str,
        payload: Value,
    ) -> PluginResult<Value> {
        let payload_json = serde_json::to_string(&payload)?;
        let raw = self.handle_service_raw(service, method, &payload_json)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn invoke_seam_raw(
        &self,
        seam: &str,
        op: &str,
        payload_json: &str,
        ctx: &SessionCtx,
    ) -> PluginResult<String> {
        dispatch_seam(&self.plugin, seam, op, payload_json, ctx)
    }

    pub fn invoke_seam(
        &self,
        seam: SeamKind,
        op: &str,
        payload: Value,
        ctx: &SessionCtx,
    ) -> PluginResult<Value> {
        let payload_json = serde_json::to_string(&payload)?;
        let raw = self.invoke_seam_raw(seam.as_str(), op, &payload_json, ctx)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn tui_init_raw(
        &self,
        panel_id: &str,
        args: &str,
        ctx: &SessionCtx,
    ) -> PluginResult<String> {
        dispatch_tui_init(&self.plugin, panel_id, args, ctx)
    }

    pub fn tui_init(&self, panel_id: &str, args: &str, ctx: &SessionCtx) -> PluginResult<Value> {
        let raw = self.tui_init_raw(panel_id, args, ctx)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn tui_update_raw(
        &self,
        panel_id: &str,
        event_json: &str,
        state_json: &str,
        ctx: &SessionCtx,
    ) -> PluginResult<String> {
        dispatch_tui_update(&self.plugin, panel_id, event_json, state_json, ctx)
    }

    pub fn tui_update(
        &self,
        panel_id: &str,
        event: Value,
        state: Value,
        ctx: &SessionCtx,
    ) -> PluginResult<Value> {
        let event_json = serde_json::to_string(&event)?;
        let state_json = serde_json::to_string(&state)?;
        let raw = self.tui_update_raw(panel_id, &event_json, &state_json, ctx)?;
        Ok(serde_json::from_str(&raw)?)
    }
}
