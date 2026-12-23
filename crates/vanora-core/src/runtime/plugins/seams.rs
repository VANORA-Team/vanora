//! Core subsystem extension seams (`permission_reviewer`, `workspace_backend`,
//! `command_executor`, `model_provider`, and `context_indexer`).

use std::{
    collections::BTreeMap,
    io::Cursor,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::wasm_host::HostHttpRequest;
use anyhow::{Context as _, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    PluginActions, PluginError, PluginErrorCode, PluginId, PluginManager, PluginResult,
    wasm_bridge::{execute_plugin_http_request, wasm_err_to_plugin},
};
use crate::runtime::{
    AssistantStreamEvent, CancellationToken, ProviderRequestOptions, ProviderUsage,
    model::{
        Completion, Message, PiAssistantContent, PiTextContent, PiToolCall, ToolCall, ToolSpec,
    },
    model_catalog::{ModelCapabilities, ModelCost, ModelRecord},
    permissions::{AutoReviewer, Boundary, ReviewDecision, ReviewFuture, ReviewRequest},
    provider::callbacks::{StreamEventCallback, TextCallback},
    tool_command::{
        CommandConfinement, ToolCommandExecutor, ToolCommandFuture, ToolCommandOutput,
        ToolCommandRequest,
    },
    tool_fs::{
        ToolDirectoryEntry, ToolFileSystem, ToolFileSystemFuture, ToolPath, ToolReadFile,
        ToolWalkEntry, ToolWalkResult,
    },
};

const SEAM_REVIEW_TIMEOUT: Duration = Duration::from_secs(5);

/// Fail-closed [`AutoReviewer`] delegating to an active `permission_reviewer` seam plugin.
///
/// The built-in [`crate::runtime::auto_review::dangerous_request_reason`] denylist always runs first
/// and cannot be bypassed by any plugin. On error, timeout, trap, or malformed response,
/// `PluginAutoReviewer` falls back to [`ReviewDecision::Ask`]. When no active plugin provides
/// `permission_reviewer`, requests delegate to `inner` (or `ReviewDecision::Ask` if `None`).
pub struct PluginAutoReviewer<'a> {
    plugins: &'a PluginManager,
    inner: Option<&'a dyn AutoReviewer>,
    cwd: PathBuf,
    session_id: String,
    actions: Option<Arc<PluginActions>>,
}

impl<'a> PluginAutoReviewer<'a> {
    pub fn new(
        plugins: &'a PluginManager,
        inner: Option<&'a dyn AutoReviewer>,
        cwd: impl Into<PathBuf>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            plugins,
            inner,
            cwd: cwd.into(),
            session_id: session_id.into(),
            actions: None,
        }
    }

    pub(crate) fn with_actions(mut self, actions: Option<Arc<PluginActions>>) -> Self {
        self.actions = actions;
        self
    }
}

impl AutoReviewer for PluginAutoReviewer<'_> {
    fn review<'a>(&'a self, request: &'a ReviewRequest) -> ReviewFuture<'a> {
        Box::pin(async move {
            // Built-in destructive/credential denylist ALWAYS runs first and cannot be overridden.
            if crate::runtime::auto_review::dangerous_request_reason(request).is_some() {
                return ReviewDecision::Deny;
            }

            let Some((plugin_id, host, permissions)) =
                self.plugins.find_seam_plugin("permission_reviewer")
            else {
                return match self.inner {
                    Some(inner) => inner.review(request).await,
                    None => ReviewDecision::Ask,
                };
            };

            let payload = json!({
                "toolName": request.tool_name,
                "workspace": request.workspace,
                "input": request.input,
                "boundary": boundary_str(request.boundary),
                "sandboxMode": request.axes.sandbox_mode.to_string(),
                "approvalPolicy": request.axes.approval.to_string(),
            });
            let payload_json = payload.to_string();

            let fut = host.invoke_seam_with_actions(
                "permission_reviewer",
                "review",
                &payload_json,
                &self.cwd,
                &self.session_id,
                self.actions.clone(),
                permissions,
            );

            match tokio::time::timeout(SEAM_REVIEW_TIMEOUT, fut).await {
                Ok(Ok(raw)) => parse_plugin_review_decision(&raw),
                Ok(Err(err)) => {
                    log::warn!(
                        "vanora: permission_reviewer plugin {plugin_id} failed (falling back to Ask): {err}"
                    );
                    ReviewDecision::Ask
                }
                Err(_) => {
                    log::warn!(
                        "vanora: permission_reviewer plugin {plugin_id} timed out (falling back to Ask)"
                    );
                    ReviewDecision::Ask
                }
            }
        })
    }

    fn take_usage(&self) -> Vec<ProviderUsage> {
        self.inner.map(AutoReviewer::take_usage).unwrap_or_default()
    }
}

fn boundary_str(boundary: Boundary) -> &'static str {
    match boundary {
        Boundary::InsideSandbox => "inside-sandbox",
        Boundary::OutsideSandbox => "outside-sandbox",
        Boundary::ProtectedPath => "protected-path",
        Boundary::SandboxUnavailable => "sandbox-unavailable",
    }
}

fn parse_plugin_review_decision(raw: &str) -> ReviewDecision {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let decision_str = val
            .as_str()
            .or_else(|| val.get("decision").and_then(Value::as_str));
        return match decision_str {
            Some("allow") => ReviewDecision::Allow,
            Some("deny") => ReviewDecision::Deny,
            Some("ask") => ReviewDecision::Ask,
            _ => ReviewDecision::Ask,
        };
    }
    ReviewDecision::Ask
}

/// [`ToolFileSystem`] backed by an active `workspace_backend` seam plugin.
#[derive(Clone)]
pub struct PluginToolFileSystem {
    manager: PluginManager,
    plugin_id: PluginId,
    cwd: PathBuf,
    session_id: String,
    actions: Option<Arc<PluginActions>>,
}

impl PluginToolFileSystem {
    pub(crate) fn new(
        manager: PluginManager,
        plugin_id: PluginId,
        cwd: PathBuf,
        session_id: String,
        actions: Option<Arc<PluginActions>>,
    ) -> Self {
        Self {
            manager,
            plugin_id,
            cwd,
            session_id,
            actions,
        }
    }

    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    async fn invoke(&self, op: &str, payload: Value) -> Result<Value> {
        let raw = self
            .manager
            .invoke_seam_on_plugin(
                &self.plugin_id.0,
                "workspace_backend",
                op,
                &payload.to_string(),
                &self.cwd,
                &self.session_id,
                self.actions.clone(),
            )
            .await
            .map_err(|err| anyhow!("{err}"))?;
        if raw.trim().is_empty() {
            Ok(Value::Null)
        } else {
            serde_json::from_str(&raw).or_else(|_| Ok(Value::String(raw)))
        }
    }
}

impl ToolFileSystem for PluginToolFileSystem {
    fn resolve_existing<'a>(
        &'a self,
        root: &'a ToolPath,
        input: &'a str,
    ) -> ToolFileSystemFuture<'a, ToolPath> {
        Box::pin(async move {
            let value = self
                .invoke(
                    "resolve_existing",
                    json!({ "root": root.as_str(), "path": input }),
                )
                .await?;
            extract_tool_path(&value)
        })
    }

    fn resolve_for_write<'a>(
        &'a self,
        root: &'a ToolPath,
        input: &'a str,
    ) -> ToolFileSystemFuture<'a, ToolPath> {
        Box::pin(async move {
            let value = self
                .invoke(
                    "resolve_for_write",
                    json!({ "root": root.as_str(), "path": input }),
                )
                .await?;
            extract_tool_path(&value)
        })
    }

    fn prepare_write<'a>(
        &'a self,
        root: &'a ToolPath,
        path: &'a ToolPath,
    ) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async move {
            let _ = self
                .invoke(
                    "prepare_write",
                    json!({ "root": root.as_str(), "path": path.as_str() }),
                )
                .await?;
            Ok(())
        })
    }

    fn open_read<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, ToolReadFile> {
        Box::pin(async move {
            let value = self
                .invoke("read", json!({ "path": path.as_str() }))
                .await?;
            let bytes = decode_seam_bytes(&value)?;
            let len = bytes.len() as u64;
            Ok(ToolReadFile {
                reader: Box::new(Cursor::new(bytes)),
                size_at_open: Some(len),
            })
        })
    }

    fn is_directory<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, bool> {
        Box::pin(async move {
            let value = self
                .invoke("is_directory", json!({ "path": path.as_str() }))
                .await?;
            if let Some(b) = value.as_bool() {
                return Ok(b);
            }
            if let Some(b) = value.get("isDirectory").and_then(Value::as_bool) {
                return Ok(b);
            }
            bail!("workspace_backend is_directory must return boolean or {{\"isDirectory\": bool}}")
        })
    }

    fn read_directory<'a>(
        &'a self,
        path: &'a ToolPath,
        max_entries: usize,
        _cancellation: &'a CancellationToken,
    ) -> ToolFileSystemFuture<'a, (Vec<ToolDirectoryEntry>, bool)> {
        Box::pin(async move {
            let value = self
                .invoke(
                    "read_directory",
                    json!({ "path": path.as_str(), "maxEntries": max_entries }),
                )
                .await?;
            let truncated = value
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let raw_entries = value
                .get("entries")
                .and_then(Value::as_array)
                .or_else(|| value.as_array())
                .ok_or_else(|| anyhow!("workspace_backend read_directory missing entries array"))?;
            let mut out = Vec::with_capacity(raw_entries.len().min(max_entries));
            for item in raw_entries.iter().take(max_entries) {
                if let Some(name) = item.as_str() {
                    out.push(ToolDirectoryEntry {
                        name: name.to_owned(),
                        is_directory: false,
                    });
                } else if let Some(obj) = item.as_object() {
                    let name = obj
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("directory entry missing name"))?
                        .to_owned();
                    let is_directory = obj
                        .get("isDirectory")
                        .or_else(|| obj.get("isDir"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    out.push(ToolDirectoryEntry { name, is_directory });
                }
            }
            Ok((out, truncated))
        })
    }

    fn walk_entries<'a>(
        &'a self,
        root: &'a ToolPath,
        max_entries: usize,
    ) -> ToolFileSystemFuture<'a, ToolWalkResult> {
        Box::pin(async move {
            let value = self
                .invoke(
                    "walk_entries",
                    json!({ "root": root.as_str(), "maxEntries": max_entries }),
                )
                .await?;
            let truncated = value
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let raw_entries = value
                .get("entries")
                .and_then(Value::as_array)
                .or_else(|| value.as_array())
                .ok_or_else(|| anyhow!("workspace_backend walk_entries missing entries array"))?;
            let mut entries = Vec::with_capacity(raw_entries.len().min(max_entries));
            for item in raw_entries.iter().take(max_entries) {
                let obj = item
                    .as_object()
                    .ok_or_else(|| anyhow!("walk entry must be an object"))?;
                let path = obj
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("walk entry missing path"))?;
                let relative_path = obj
                    .get("relativePath")
                    .and_then(Value::as_str)
                    .unwrap_or(path)
                    .to_owned();
                let is_directory = obj
                    .get("isDirectory")
                    .or_else(|| obj.get("isDir"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let is_symlink = obj
                    .get("isSymlink")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                entries.push(ToolWalkEntry {
                    path: ToolPath::new(path),
                    relative_path,
                    is_directory,
                    is_symlink,
                });
            }
            Ok(ToolWalkResult { entries, truncated })
        })
    }

    fn read_text<'a>(&'a self, path: &'a ToolPath) -> ToolFileSystemFuture<'a, String> {
        Box::pin(async move {
            let value = self
                .invoke("read", json!({ "path": path.as_str() }))
                .await?;
            let bytes = decode_seam_bytes(&value)?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        })
    }

    fn write<'a>(&'a self, path: &'a ToolPath, contents: Vec<u8>) -> ToolFileSystemFuture<'a, ()> {
        Box::pin(async move {
            let utf8 = std::str::from_utf8(&contents).ok();
            let _ = self
                .invoke(
                    "write",
                    json!({
                        "path": path.as_str(),
                        "content": utf8,
                        "bytesBase64": BASE64.encode(&contents),
                    }),
                )
                .await?;
            Ok(())
        })
    }

    fn display_path(&self, root: &ToolPath, path: &ToolPath) -> String {
        let root_str = root.as_str().trim_end_matches('/');
        let path_str = path.as_str();
        // Only a whole component ends the root: `/repo-old` is not below `/repo`.
        if !root_str.is_empty()
            && let Some(stripped) = path_str.strip_prefix(root_str)
            && stripped.starts_with('/')
        {
            let trimmed = stripped.trim_start_matches('/');
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        path_str.to_owned()
    }
}

fn extract_tool_path(value: &Value) -> Result<ToolPath> {
    if let Some(s) = value.as_str() {
        return Ok(ToolPath::new(s));
    }
    if let Some(s) = value.get("path").and_then(Value::as_str) {
        return Ok(ToolPath::new(s));
    }
    bail!("workspace_backend path resolution must return a path string or {{\"path\": \"...\"}}")
}

fn decode_seam_bytes(value: &Value) -> Result<Vec<u8>> {
    if let Some(s) = value.as_str() {
        return Ok(s.as_bytes().to_vec());
    }
    if let Some(b64) = value.get("bytesBase64").and_then(Value::as_str) {
        return BASE64
            .decode(b64)
            .context("invalid base64 in workspace_backend response");
    }
    if let Some(arr) = value.get("bytes").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for b in arr {
            let byte = b
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(|| anyhow!("invalid byte in workspace_backend bytes array"))?;
            out.push(byte);
        }
        return Ok(out);
    }
    if let Some(s) = value.get("content").and_then(Value::as_str) {
        return Ok(s.as_bytes().to_vec());
    }
    bail!("workspace_backend read must return content, bytesBase64, or bytes")
}

/// [`ToolCommandExecutor`] backed by an active `command_executor` seam plugin.
#[derive(Clone)]
pub struct PluginCommandExecutor {
    manager: PluginManager,
    plugin_id: PluginId,
    cwd: PathBuf,
    session_id: String,
    confinement: CommandConfinement,
    actions: Option<Arc<PluginActions>>,
}

impl PluginCommandExecutor {
    pub(crate) fn new(
        manager: PluginManager,
        plugin_id: PluginId,
        cwd: PathBuf,
        session_id: String,
        actions: Option<Arc<PluginActions>>,
    ) -> Self {
        Self {
            manager,
            plugin_id,
            cwd,
            session_id,
            confinement: CommandConfinement::Unconfined,
            actions,
        }
    }

    pub fn with_confinement(mut self, confinement: CommandConfinement) -> Self {
        self.confinement = confinement;
        self
    }

    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }
}

impl ToolCommandExecutor for PluginCommandExecutor {
    fn confinement(&self) -> CommandConfinement {
        self.confinement
    }

    fn execute<'a>(
        &'a self,
        request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, ToolCommandOutput> {
        Box::pin(async move {
            request.sandbox_permissions.require_unscoped()?;
            let payload = json!({
                "command": request.command,
                "workingDirectory": request.working_directory.as_str(),
                "timeoutMs": request.timeout.map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64),
                "escalated": request.sandbox_permissions.is_escalated(),
            });
            let raw = self
                .manager
                .invoke_seam_on_plugin(
                    &self.plugin_id.0,
                    "command_executor",
                    "execute",
                    &payload.to_string(),
                    &self.cwd,
                    &self.session_id,
                    self.actions.clone(),
                )
                .await
                .map_err(|err| anyhow!("{err}"))?;
            let val: Value = serde_json::from_str(&raw)
                .context("invalid JSON returned by command_executor seam")?;
            let stdout = decode_stream_field(&val, "stdout")?;
            let stderr = decode_stream_field(&val, "stderr")?;
            let exit_code = val
                .get("exitCode")
                .and_then(Value::as_i64)
                .and_then(|c| i32::try_from(c).ok());
            let truncated = val.get("truncated").and_then(Value::as_bool);
            Ok(ToolCommandOutput {
                stdout,
                stderr,
                exit_code,
                truncated: truncated.unwrap_or(false),
            })
        })
    }
}

fn decode_stream_field(val: &Value, key: &str) -> Result<Vec<u8>> {
    match val.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(s.as_bytes().to_vec()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let b = item
                    .as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .ok_or_else(|| anyhow!("invalid byte in command_executor {key}"))?;
                out.push(b);
            }
            Ok(out)
        }
        Some(_) => bail!("command_executor field '{key}' must be string or byte array"),
    }
}

/// Custom model provider adapter backed by an active `model_provider` seam plugin.
///
/// Supports both:
/// 1. Two-stage HTTP execution (`build_request` -> host `reqwest` `ring` TLS + `permissions.net` +
///    `SecretBroker` -> `parse_response`), and
/// 2. Direct completion synthesis when `build_request` returns a completion payload directly.
#[derive(Clone)]
pub struct PluginProviderAdapter {
    manager: PluginManager,
    plugin_id: PluginId,
    provider_id: String,
    model: String,
    cwd: PathBuf,
    session_id: String,
}

impl std::fmt::Debug for PluginProviderAdapter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PluginProviderAdapter")
            .field("plugin_id", &self.plugin_id)
            .field("provider_id", &self.provider_id)
            .field("model", &self.model)
            .finish()
    }
}

impl PluginProviderAdapter {
    pub(crate) fn new(
        manager: PluginManager,
        plugin_id: PluginId,
        provider_id: impl Into<String>,
        model: impl Into<String>,
        cwd: PathBuf,
    ) -> Self {
        Self {
            manager,
            plugin_id,
            provider_id: provider_id.into(),
            model: model.into(),
            cwd,
            session_id: String::new(),
        }
    }

    pub fn plugin_id(&self) -> &PluginId {
        &self.plugin_id
    }

    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Queries the plugin's `list_models` seam operation and normalizes returned [`ModelRecord`]s.
    pub async fn list_models(&self) -> Result<Vec<ModelRecord>> {
        let payload = json!({ "provider": self.provider_id });
        let raw = self
            .manager
            .invoke_seam_on_plugin(
                &self.plugin_id.0,
                "model_provider",
                "list_models",
                &payload.to_string(),
                &self.cwd,
                &self.session_id,
                None,
            )
            .await
            .map_err(|err| anyhow!("{err}"))?;
        parse_plugin_model_records(&self.provider_id, &raw)
    }

    pub(crate) async fn complete_with_stream_events(
        &self,
        messages: &[Message],
        system: &str,
        tools: &[ToolSpec],
        options: &ProviderRequestOptions,
        on_text: &mut TextCallback<'_>,
        on_stream_event: &mut StreamEventCallback<'_>,
    ) -> Result<Completion> {
        let permissions = self
            .manager
            .plugin_permissions(&self.plugin_id.0)
            .ok_or_else(|| anyhow!("model_provider plugin '{}' is not active", self.plugin_id))?;

        let serialized_tools = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema,
                })
            })
            .collect::<Vec<_>>();

        let request_payload = json!({
            "provider": self.provider_id,
            "model": self.model,
            "system": system,
            "messages": messages,
            "tools": serialized_tools,
            "maxTokens": options.max_tokens,
            "temperature": options.temperature,
            "sessionId": options.session_id,
        });

        let build_raw = self
            .manager
            .invoke_seam_on_plugin(
                &self.plugin_id.0,
                "model_provider",
                "build_request",
                &request_payload.to_string(),
                &self.cwd,
                options.session_id.as_deref().unwrap_or(&self.session_id),
                None,
            )
            .await
            .map_err(|err| anyhow!("{err}"))?;

        let build_val: Value = serde_json::from_str(&build_raw)
            .context("invalid JSON returned by model_provider build_request")?;

        let parsed_envelope = if let Some(http_req) = extract_http_request_spec(&build_val)? {
            let http_resp = execute_plugin_http_request(&http_req, &permissions)
                .await
                .map_err(|err| wasm_err_to_plugin(self.plugin_id.clone(), err))
                .map_err(|err| anyhow!("{err}"))?;

            let resp_payload = json!({
                "status": http_resp.status,
                "headers": http_resp.headers,
                "body": String::from_utf8_lossy(&http_resp.body),
                "bodyBytes": http_resp.body,
            });
            let parse_raw = self
                .manager
                .invoke_seam_on_plugin(
                    &self.plugin_id.0,
                    "model_provider",
                    "parse_response",
                    &resp_payload.to_string(),
                    &self.cwd,
                    options.session_id.as_deref().unwrap_or(&self.session_id),
                    None,
                )
                .await
                .map_err(|err| anyhow!("{err}"))?;
            serde_json::from_str::<Value>(&parse_raw)
                .context("invalid JSON returned by model_provider parse_response")?
        } else {
            build_val
        };

        emit_and_decode_plugin_completion(parsed_envelope, on_text, on_stream_event)
    }
}

fn extract_http_request_spec(val: &Value) -> Result<Option<HostHttpRequest>> {
    let candidate = if let Some(inner) = val.get("httpRequest") {
        inner
    } else if val.get("url").is_some() && val.get("method").is_some() {
        val
    } else {
        return Ok(None);
    };

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct FlexibleHttpReq {
        method: String,
        url: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        body: Option<Value>,
        #[serde(default, alias = "secret_header_envs")]
        secret_header_envs: Vec<(String, String)>,
        #[serde(default, alias = "timeout_ms")]
        timeout_ms: Option<u32>,
    }

    let parsed: FlexibleHttpReq = serde_json::from_value(candidate.clone())
        .context("invalid model_provider HTTP request specification")?;
    let body_bytes = match parsed.body {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.into_bytes()),
        Some(Value::Array(arr)) => {
            if arr.iter().all(|v| v.as_u64().is_some_and(|n| n <= 255)) {
                Some(
                    arr.iter()
                        .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                        .collect(),
                )
            } else {
                Some(serde_json::to_vec(&Value::Array(arr))?)
            }
        }
        Some(other) => Some(serde_json::to_vec(&other)?),
    };

    Ok(Some(HostHttpRequest {
        method: parsed.method,
        url: parsed.url,
        headers: parsed.headers,
        body: body_bytes,
        secret_header_envs: parsed.secret_header_envs,
        timeout_ms: parsed.timeout_ms,
    }))
}

fn emit_and_decode_plugin_completion(
    envelope: Value,
    on_text: &mut TextCallback<'_>,
    on_stream_event: &mut StreamEventCallback<'_>,
) -> Result<Completion> {
    let completion_val = envelope.get("completion").unwrap_or(&envelope);

    on_stream_event(AssistantStreamEvent::Start)?;

    if let Some(events) = envelope.get("streamEvents").and_then(Value::as_array) {
        for raw_ev in events {
            let ev: AssistantStreamEvent = serde_json::from_value(raw_ev.clone())
                .context("invalid AssistantStreamEvent from model_provider plugin")?;
            if let AssistantStreamEvent::TextDelta { delta, .. } = &ev {
                on_text(delta)?;
            }
            on_stream_event(ev)?;
        }
    }

    let text = completion_val
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let mut content = Vec::new();
    let mut tool_calls = Vec::new();

    if !text.is_empty() {
        if envelope.get("streamEvents").is_none() {
            on_stream_event(AssistantStreamEvent::TextStart { content_index: 0 })?;
            on_text(&text)?;
            on_stream_event(AssistantStreamEvent::TextDelta {
                content_index: 0,
                delta: text.clone(),
            })?;
            on_stream_event(AssistantStreamEvent::TextEnd {
                content_index: 0,
                content: text.clone(),
            })?;
        }
        content.push(PiAssistantContent::Text(PiTextContent {
            text: text.clone(),
            text_signature: None,
        }));
    }

    if let Some(raw_calls) = completion_val.get("toolCalls").and_then(Value::as_array) {
        for (idx, raw_call) in raw_calls.iter().enumerate() {
            let id = raw_call
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("plugin-call")
                .to_owned();
            let name = raw_call
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("model_provider toolCall missing name"))?
                .to_owned();
            let input = raw_call
                .get("input")
                .or_else(|| raw_call.get("arguments"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let content_index = content.len() + idx;
            if envelope.get("streamEvents").is_none() {
                on_stream_event(AssistantStreamEvent::ToolCallStart {
                    content_index,
                    id: id.clone(),
                    name: name.clone(),
                    arguments: input.to_string(),
                })?;
                on_stream_event(AssistantStreamEvent::ToolCallEnd {
                    content_index,
                    id: id.clone(),
                    name: name.clone(),
                    arguments: input.clone(),
                    arguments_error: None,
                })?;
            }
            let input_map = input
                .as_object()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect();
            content.push(PiAssistantContent::ToolCall(PiToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: input_map,
                thought_signature: None,
                namespace: None,
                arguments_error: None,
            }));
            tool_calls.push(ToolCall {
                id,
                name,
                input,
                arguments_error: None,
            });
        }
    }

    let stop_reason = completion_val
        .get("stopReason")
        .or_else(|| completion_val.get("stop_reason"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            Some(if tool_calls.is_empty() {
                "stop".to_owned()
            } else {
                "toolUse".to_owned()
            })
        });

    let usage: Option<ProviderUsage> = completion_val
        .get("usage")
        .filter(|v| !v.is_null())
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .context("invalid usage in model_provider completion")?;

    let error_message = completion_val
        .get("errorMessage")
        .or_else(|| completion_val.get("error_message"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let response_id = completion_val
        .get("responseId")
        .or_else(|| completion_val.get("response_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    if envelope.get("streamEvents").is_none() {
        on_stream_event(AssistantStreamEvent::Done {
            stop_reason: stop_reason.clone(),
            usage: usage.clone(),
        })?;
    }

    Ok(Completion {
        text,
        tool_calls,
        usage,
        cost_multiplier: None,
        stop_reason,
        response_id,
        content,
        response_model: None,
        raw_stop_reason: None,
        error_message,
        stream_error: None,
        end_turn: None,
        provider_thinking_level: None,
        diagnostics: Vec::new(),
        responses_compaction: None,
        responses_timing: Vec::new(),
    })
}

pub(crate) fn parse_plugin_model_records(provider_id: &str, raw: &str) -> Result<Vec<ModelRecord>> {
    let val: Value = serde_json::from_str(raw).context("invalid list_models JSON")?;
    let items = val
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| val.as_array())
        .ok_or_else(|| {
            anyhow!("model_provider list_models must return an array or {{\"models\": [...]}}")
        })?;

    let mut records = Vec::with_capacity(items.len());
    for item in items {
        if let Ok(full) = serde_json::from_value::<ModelRecord>(item.clone()) {
            records.push(full);
            continue;
        }
        let obj = item
            .as_object()
            .ok_or_else(|| anyhow!("model record entry must be an object"))?;
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("model record missing 'id'"))?
            .to_owned();
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_owned();
        let context_window = obj
            .get("contextWindow")
            .and_then(Value::as_u64)
            .unwrap_or(128_000);
        let max_output_tokens = obj
            .get("maxTokens")
            .or_else(|| obj.get("maxOutputTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(8_192);
        let reasoning = obj
            .get("reasoning")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        records.push(ModelRecord {
            provider: obj
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or(provider_id)
                .to_owned(),
            id,
            name,
            api: obj
                .get("api")
                .and_then(Value::as_str)
                .unwrap_or("plugin-seam")
                .to_owned(),
            base_url: obj
                .get("baseUrl")
                .and_then(Value::as_str)
                .map(str::to_owned),
            context_window,
            max_output_tokens,
            capabilities: ModelCapabilities {
                input_modalities: vec!["text".to_owned()],
                output_modalities: vec!["text".to_owned()],
                reasoning,
                tools: Some(true),
                structured_output: None,
            },
            cost: ModelCost::default(),
            thinking_level_map: None,
            prompt_cache: None,
            input_limits: None,
            headers: BTreeMap::new(),
            compat: None,
            extra: BTreeMap::new(),
        });
    }
    Ok(records)
}

/// Queries all active `context_indexer` seam plugins and aggregates their results.
pub(crate) async fn query_context_index_plugins(
    manager: &PluginManager,
    query: &str,
    limit: usize,
    cwd: &Path,
    session_id: &str,
    actions: Option<Arc<PluginActions>>,
) -> PluginResult<Value> {
    let payload_json = json!({
        "query": query,
        "limit": limit,
    })
    .to_string();

    let snapshot = manager.snapshot();
    let mut results = Vec::new();
    let mut found_any = false;

    for (id, entry) in &snapshot.active_plugins {
        let contrib = &entry.contributions;
        if !contrib.manifest.permissions.allows_seam("context_indexer") {
            continue;
        }
        let Some(host) = contrib.host.as_ref() else {
            continue;
        };
        found_any = true;
        let raw = host
            .invoke_seam_with_actions(
                "context_indexer",
                "query",
                &payload_json,
                cwd,
                session_id,
                actions.clone(),
                contrib.manifest.permissions.clone(),
            )
            .await?;
        let parsed: Value = serde_json::from_str(&raw).map_err(|err| {
            PluginError::for_plugin(
                PluginErrorCode::Runtime,
                id.as_str(),
                format!("invalid context_indexer JSON: {err}"),
            )
        })?;
        if let Some(arr) = parsed.get("results").and_then(Value::as_array) {
            results.extend(arr.iter().cloned());
        } else if let Some(arr) = parsed.as_array() {
            results.extend(arr.iter().cloned());
        } else {
            results.push(parsed);
        }
    }

    if !found_any {
        return Err(PluginError::new(
            PluginErrorCode::Unsupported,
            "no active plugin provides the 'context_indexer' seam",
        ));
    }

    results.truncate(limit.max(1));
    Ok(json!({ "results": results }))
}
