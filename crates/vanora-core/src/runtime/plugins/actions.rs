//! Session-scoped actions exposed to plugin code.

use std::{
    collections::HashSet,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock, atomic::AtomicU32},
    time::Duration,
};

use serde_json::{Value, json};

use super::{PluginError, PluginErrorCode, PluginPermissions, PluginResult, SessionAccess};
use crate::runtime::{
    AgentQueueHandle, CancellationToken, InteractionClient, ModelImageResizeOptions,
    VanoraSettings,
    mcp::McpClientManager,
    model::ToolCall,
    permissions::SessionPermissions,
    tool_command::{SandboxPermissions, ToolCommandExecutor, ToolCommandRequest},
    tool_fs::{ToolPath, ToolWorkspace},
    tools,
};

pub(crate) type SamplingCallback =
    Arc<dyn Fn(Value) -> Pin<Box<dyn Future<Output = PluginResult<Value>> + Send>> + Send + Sync>;

pub(crate) type SubagentCallback =
    Arc<dyn Fn(Value) -> Pin<Box<dyn Future<Output = PluginResult<Value>> + Send>> + Send + Sync>;

pub(crate) type NotificationCallback = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Lazily materializes serialized session messages only if a plugin actually
/// calls `"session.messages"`, avoiding an eager full-transcript JSON copy on
/// every prompt turn.
pub(crate) struct LazySessionMessages {
    cached: OnceLock<Vec<Value>>,
    loader: Box<dyn Fn() -> Vec<Value> + Send + Sync>,
}

impl LazySessionMessages {
    pub(crate) fn from_values(values: Vec<Value>) -> Self {
        let cached = OnceLock::new();
        let _ = cached.set(values);
        Self {
            cached,
            loader: Box::new(Vec::new),
        }
    }

    pub(crate) fn lazy(loader: impl Fn() -> Vec<Value> + Send + Sync + 'static) -> Self {
        Self {
            cached: OnceLock::new(),
            loader: Box::new(loader),
        }
    }

    pub(crate) fn get(&self) -> &[Value] {
        self.cached.get_or_init(&self.loader)
    }
}

pub(crate) struct PluginActions {
    pub session_info: Value,
    pub session_messages: LazySessionMessages,
    pub persistence: Option<crate::runtime::Persistence>,
    pub session_entries: Arc<Mutex<crate::runtime::storage::transcript::SessionSnapshot>>,
    pub model_info: Value,
    pub settings: Option<Arc<VanoraSettings>>,
    pub workspace: ToolWorkspace,
    pub command_executor: Arc<dyn ToolCommandExecutor>,
    pub interaction: Option<InteractionClient>,
    pub queue: Option<AgentQueueHandle>,
    pub permissions: SessionPermissions,
    pub allowed_tools: Mutex<HashSet<String>>,
    pub mcp: McpClientManager,
    pub cancellation: CancellationToken,
    pub image_resize: Option<ModelImageResizeOptions>,
    pub plugin_auto_turns: Arc<AtomicU32>,
    pub llm_sampler: Option<SamplingCallback>,
    pub subagent_runner: Option<SubagentCallback>,
    pub notification_sink: Option<NotificationCallback>,
}

impl PluginActions {
    pub(crate) async fn call(
        &self,
        method: &str,
        params: Value,
        permissions: &PluginPermissions,
    ) -> PluginResult<Value> {
        match method {
            "tools.list" => Ok(self.tools_list()),
            "tools.call" => self.tools_call(params, permissions).await,
            "session.info" => {
                self.require_session_read(permissions)?;
                Ok(self.session_info.clone())
            }
            "session.messages" => {
                self.require_session_read(permissions)?;
                let messages = self.session_messages.get();
                let total = messages.len();
                let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .min(1000) as usize;
                let page = messages
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .cloned()
                    .collect::<Vec<_>>();
                Ok(json!({ "messages": page, "total": total }))
            }
            "session.entries" => {
                self.require_session_read(permissions)?;
                self.session_entries()
            }
            "session.appendUsage" => {
                if !permissions.append_usage {
                    return Err(PluginError::new(
                        PluginErrorCode::PermissionDenied,
                        "plugin did not request appendUsage permission",
                    ));
                }
                let data = usage_entry(params)?;
                let session_id = self
                    .session_entries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .id
                    .to_string();
                if self.session_info["id"] != session_id {
                    return Err(PluginError::new(
                        PluginErrorCode::InvalidState,
                        "plugin session changed",
                    ));
                }
                crate::runtime::append_session_entry(
                    self.persistence.as_ref(),
                    &self.session_entries,
                    crate::runtime::session_read::MODEL_USAGE_ENTRY_KIND,
                    data,
                )
                .map_err(|err| {
                    PluginError::new(PluginErrorCode::Io, format!("record plugin usage: {err:#}"))
                })?;
                Ok(Value::Null)
            }
            "model.info" => Ok(self.model_info.clone()),
            "settings.get" => {
                let key = params
                    .get("key")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("settings.get requires a key"))?;
                Ok(self
                    .settings
                    .as_ref()
                    .map(|settings| settings.value_for_key(key))
                    .unwrap_or(Value::Null))
            }
            "exec" => self.exec(params, permissions).await,
            other => Err(PluginError::new(
                PluginErrorCode::Unsupported,
                format!("unsupported plugin action {other:?}"),
            )),
        }
    }

    /// The session's permissions with the limits of the current run. The copy
    /// dates from the start of the run, and a collaborator can join it later.
    fn run_permissions(&self) -> SessionPermissions {
        let mut permissions = self.permissions.clone();
        if let Some(multi_user) = self
            .interaction
            .as_ref()
            .and_then(InteractionClient::multi_user)
        {
            permissions.collaborator_run = multi_user.is_collaborator_run();
            permissions.multi_user_privacy |= multi_user.is_privacy_enforced();
        }
        permissions
    }

    fn require_session_read(&self, permissions: &PluginPermissions) -> PluginResult<()> {
        if permissions.session == SessionAccess::Read {
            Ok(())
        } else {
            Err(PluginError::new(
                PluginErrorCode::PermissionDenied,
                "plugin did not request session read permission",
            ))
        }
    }

    fn tools_list(&self) -> Value {
        let mut tools = tools::definitions()
            .into_iter()
            .filter(|tool| tools::is_stateless_tool(&tool.name))
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "schema": tool.input_schema,
                    "source": "builtin",
                })
            })
            .collect::<Vec<_>>();
        tools.extend(self.mcp.definitions().iter().map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "schema": tool.input_schema,
                "source": "mcp",
            })
        }));
        Value::Array(tools)
    }

    async fn tools_call(
        &self,
        params: Value,
        permissions: &PluginPermissions,
    ) -> PluginResult<Value> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("tools.call requires a name"))?;
        if !permissions.tools.iter().any(|allowed| allowed == "*")
            && !permissions.tools.iter().any(|allowed| allowed == name)
        {
            return Err(PluginError::new(
                PluginErrorCode::PermissionDenied,
                format!("plugin is not allowed to call tool {name:?}"),
            ));
        }
        let mcp_tool = self.mcp.definitions().iter().any(|tool| tool.name == name);
        if !tools::is_stateless_tool(name) && !mcp_tool {
            return Err(PluginError::new(
                PluginErrorCode::Unsupported,
                format!("tool {name:?} is not callable from a plugin"),
            ));
        }
        let input = match params.get("input") {
            None => json!({}),
            Some(input) if input.is_object() => input.clone(),
            Some(_) => return Err(invalid("tools.call input must be an object")),
        };
        let mut call = ToolCall {
            id: "plugin-action".to_owned(),
            name: name.to_owned(),
            input,
            arguments_error: None,
        };
        let root = self
            .workspace
            .local_root()
            .ok_or_else(|| invalid("plugin actions require a local workspace"))?;
        let mut permissions = self.run_permissions();
        permissions.sandbox_active = self.command_executor.confinement().is_sandboxed();
        permissions.sandbox_refusal = self.command_executor.sandbox_refusal().map(str::to_owned);
        tools::prepare_plugin_call(
            &mut call,
            &self.mcp,
            &permissions,
            crate::runtime::sandbox::resources::AccessReview::new(self.interaction.as_ref(), false),
        )
        .map_err(|error| invalid(&error.to_string()))?;
        // `authorize` may await an interactive decision. Clone the approval
        // set instead of holding a non-Send std::sync guard across that await.
        let mut allowed = self
            .allowed_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let authorized = match tools::authorize(
            &call,
            &root,
            &mut permissions,
            self.interaction.as_ref(),
            &mut allowed,
            &self.cancellation,
            None,
        )
        .await
        {
            Ok(authorized) => authorized,
            Err(error) => {
                return Err(PluginError::new(
                    PluginErrorCode::PermissionDenied,
                    format!("tool {name:?} was not authorized: {error:#}"),
                ));
            }
        };
        self.allowed_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(allowed);
        let mut emit = |_event: crate::runtime::AgentEvent| Ok(());
        let result = tools::execute_parallel_tool(
            authorized.with_action_review_origin(crate::runtime::action_review::Origin::Plugin),
            &root,
            &self.workspace,
            &self.command_executor,
            self.interaction.as_ref(),
            self.queue.as_ref(),
            &self.mcp,
            &self.cancellation,
            self.image_resize.as_ref(),
            &mut emit,
        )
        .await;
        Ok(json!({
            "content": result.content,
            "details": result.details,
            "isError": result.is_error,
        }))
    }

    fn session_entries(&self) -> PluginResult<Value> {
        if let Some(persistence) = &self.persistence
            && persistence.is_persisted()
        {
            let snapshot = persistence.store.load(persistence.id).map_err(|error| {
                PluginError::new(
                    PluginErrorCode::Io,
                    format!("load session entries: {error}"),
                )
            })?;
            let entries = serde_json::to_value(&snapshot.entries).map_err(|error| {
                PluginError::new(
                    PluginErrorCode::Runtime,
                    format!("cannot serialize session entries: {error}"),
                )
            })?;
            return Ok(json!({ "entries": entries, "total": snapshot.entries.len() }));
        }
        let snapshot = self
            .session_entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries = serde_json::to_value(&snapshot.entries).map_err(|error| {
            PluginError::new(
                PluginErrorCode::Runtime,
                format!("cannot serialize session entries: {error}"),
            )
        })?;
        Ok(json!({ "entries": entries, "total": snapshot.entries.len() }))
    }

    async fn exec(&self, params: Value, permissions: &PluginPermissions) -> PluginResult<Value> {
        if !permissions.exec {
            return Err(PluginError::new(
                PluginErrorCode::PermissionDenied,
                "plugin did not request exec permission",
            ));
        }
        let command = params
            .get("command")
            .and_then(Value::as_str)
            .filter(|command| !command.trim().is_empty())
            .ok_or_else(|| invalid("exec requires a command"))?;
        let args = params
            .get("args")
            .and_then(Value::as_array)
            .map(|args| {
                args.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let options = params.get("options").cloned().unwrap_or_else(|| json!({}));
        let workspace_root = self
            .workspace
            .local_root()
            .ok_or_else(|| invalid("exec requires a local workspace"))?
            .canonicalize()
            .map_err(|error| {
                PluginError::new(
                    PluginErrorCode::Io,
                    format!("cannot resolve workspace root: {error}"),
                )
            })?;
        let cwd = match options.get("cwd") {
            None | Some(Value::Null) => workspace_root.clone(),
            Some(Value::String(raw)) => {
                if raw.trim().is_empty() {
                    return Err(invalid("exec cwd must not be empty"));
                }
                let requested = PathBuf::from(raw);
                let candidate = if requested.is_absolute() {
                    requested
                } else {
                    workspace_root.join(requested)
                };
                let canonical = candidate.canonicalize().map_err(|error| {
                    PluginError::new(
                        PluginErrorCode::Io,
                        format!("cannot resolve exec cwd {}: {error}", candidate.display()),
                    )
                })?;
                if !canonical.is_dir() {
                    return Err(invalid("exec cwd must be a directory"));
                }
                let simplified_root = dunce::simplified(&workspace_root);
                let simplified_cwd = dunce::simplified(&canonical);
                let Ok(relative) = simplified_cwd.strip_prefix(simplified_root) else {
                    return Err(PluginError::new(
                        PluginErrorCode::PermissionDenied,
                        "exec cwd escapes the session working directory",
                    ));
                };
                if relative.components().any(|component| {
                    matches!(
                        component,
                        std::path::Component::Normal(name)
                            if name.to_string_lossy().eq_ignore_ascii_case(".git")
                                || name.to_string_lossy().eq_ignore_ascii_case(".vanora")
                    )
                }) {
                    return Err(PluginError::new(
                        PluginErrorCode::PermissionDenied,
                        "exec cwd cannot target protected directory (.git or .vanora)",
                    ));
                }
                canonical
            }
            Some(_) => return Err(invalid("exec cwd must be a string")),
        };
        let timeout_ms = options
            .get("timeoutMs")
            .and_then(Value::as_u64)
            .unwrap_or(30_000)
            .clamp(1, 300_000);
        let shell = crate::runtime::tool_shell::ToolShell::for_confinement(
            self.command_executor.confinement(),
        );
        let command_line = shell_command_for(command, &args, shell.kind());

        let call = ToolCall {
            id: "plugin-exec".to_owned(),
            name: "bash".to_owned(),
            input: json!({ "command": command_line }),
            arguments_error: None,
        };
        let mut session_permissions = self.run_permissions();
        // Never assume confinement if the actual executor is unconfined.
        session_permissions.sandbox_active = self.command_executor.confinement().is_sandboxed();
        session_permissions.sandbox_refusal =
            self.command_executor.sandbox_refusal().map(str::to_owned);
        let mut allowed = self
            .allowed_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Err(error) = tools::authorize(
            &call,
            &cwd,
            &mut session_permissions,
            self.interaction.as_ref(),
            &mut allowed,
            &self.cancellation,
            None,
        )
        .await
        {
            return Err(PluginError::new(
                PluginErrorCode::PermissionDenied,
                format!("plugin exec was not authorized: {error:#}"),
            ));
        }
        self.allowed_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(allowed);

        let output = tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => {
                return Err(PluginError::new(
                    PluginErrorCode::Timeout,
                    "plugin exec was cancelled",
                ));
            }
            result = self.command_executor.execute(ToolCommandRequest {
                command: command_line,
                working_directory: ToolPath::new(cwd.to_string_lossy().into_owned()),
                timeout: Some(Duration::from_millis(timeout_ms)),
                sandbox_permissions: SandboxPermissions::UseDefault,
            }) => {
                result.map_err(|error| {
                    PluginError::new(
                        PluginErrorCode::Io,
                        format!("plugin exec failed: {error:#}"),
                    )
                })?
            }
        };
        Ok(json!({
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
            "exitCode": output.exit_code,
            "truncated": output.truncated,
        }))
    }
}

fn shell_command_for(
    command: &str,
    args: &[String],
    kind: crate::runtime::tool_shell::ToolShellKind,
) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(shell_quote_for(command, kind));
    parts.extend(args.iter().map(|arg| shell_quote_for(arg, kind)));
    if matches!(
        kind,
        crate::runtime::tool_shell::ToolShellKind::WindowsPowerShell
    ) {
        format!("& {}", parts.join(" "))
    } else {
        parts.join(" ")
    }
}

fn is_powershell_single_quote(character: char) -> bool {
    matches!(
        character,
        '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}'
    )
}

fn shell_quote_for(value: &str, kind: crate::runtime::tool_shell::ToolShellKind) -> String {
    if matches!(
        kind,
        crate::runtime::tool_shell::ToolShellKind::WindowsPowerShell
    ) {
        let mut quoted = String::with_capacity(value.len() + 2);
        quoted.push('\'');
        for character in value.chars() {
            quoted.push(character);
            if is_powershell_single_quote(character) {
                quoted.push(character);
            }
        }
        quoted.push('\'');
        quoted
    } else if !value.is_empty()
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_./:@".contains(character))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn usage_entry(params: Value) -> PluginResult<Value> {
    #[derive(serde::Deserialize)]
    struct Record {
        kind: String,
        provider: String,
        model: String,
        note: Option<String>,
        usage: Value,
    }

    let record: Record = serde_json::from_value(params)
        .map_err(|err| invalid(&format!("invalid usage record: {err}")))?;
    if [&record.kind, &record.provider, &record.model]
        .iter()
        .any(|s| s.trim().is_empty())
    {
        return Err(invalid("usage requires a kind, provider and model"));
    }
    // Keep only billing fields and normalize native provider counts to the session format.
    let mut usage = json!({});
    for (field, native) in [
        ("input", "input_tokens"),
        ("output", "output_tokens"),
        ("cacheRead", "cache_read_tokens"),
        ("cacheWrite", "cache_write_tokens"),
        ("cacheWrite1h", "cache_write_1h_tokens"),
        ("reasoning", "reasoning_tokens"),
        ("imageOutput", "image_output_tokens"),
        ("totalTokens", "total_tokens"),
    ] {
        if let Some(count) = record.usage.get(field).or_else(|| record.usage.get(native)) {
            usage[field] = json!(
                count
                    .as_u64()
                    .ok_or_else(|| invalid("usage counts must be nonnegative integers"))?
            );
        }
    }
    if usage.get("input").is_none() || usage.get("output").is_none() {
        return Err(invalid("usage requires input and output token counts"));
    }
    if let Some(cost) = record.usage.get("cost").filter(|value| !value.is_null()) {
        if cost.get("total").is_none() {
            return Err(invalid("usage cost requires a total"));
        }
        for key in ["input", "output", "cacheRead", "cacheWrite", "total"] {
            if let Some(amount) = cost.get(key) {
                if amount
                    .as_f64()
                    .is_none_or(|value| !value.is_finite() || value < 0.0)
                {
                    return Err(invalid("usage costs must be finite and nonnegative"));
                }
                usage["cost"][key] = amount.clone();
            }
        }
        if let Some(flag) = cost["totalFromProvider"].as_bool() {
            usage["cost"]["totalFromProvider"] = json!(flag);
        }
    }
    Ok(json!({
        "reason": "plugin", "kind": record.kind, "note": record.note,
        "provider": record.provider, "modelId": record.model, "usage": usage,
    }))
}

fn invalid(message: &str) -> PluginError {
    PluginError::new(PluginErrorCode::InvalidParams, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::permissions::{
        ApprovalPolicy, PermissionAxes, PermissionPreset, PermissionRules, SandboxMode,
    };

    fn make_actions(root: &std::path::Path, permissions: SessionPermissions) -> PluginActions {
        PluginActions {
            session_info: json!({ "id": "s1" }),
            session_messages: LazySessionMessages::from_values(Vec::new()),
            persistence: None,
            session_entries: Arc::new(Mutex::new(
                crate::runtime::storage::transcript::SessionSnapshot {
                    id: crate::runtime::storage::transcript::SessionId::new(),
                    created_at_ms: 0,
                    metadata: crate::runtime::storage::transcript::SessionMetadata::new(json!({})),
                    entries: Vec::new(),
                    active_leaf: None,
                },
            )),
            model_info: json!({}),
            settings: None,
            workspace: ToolWorkspace::local(root).expect("workspace"),
            command_executor: Arc::new(
                crate::runtime::tool_command::LocalToolCommandExecutor::default(),
            ),
            interaction: None,
            queue: None,
            permissions,
            allowed_tools: Mutex::new(HashSet::new()),
            mcp: McpClientManager::empty(root.to_path_buf()),
            cancellation: CancellationToken::new(),
            image_resize: None,
            plugin_auto_turns: Arc::new(AtomicU32::new(0)),
            llm_sampler: None,
            subagent_runner: None,
            notification_sink: None,
        }
    }

    #[tokio::test]
    async fn exec_validates_cwd_and_enforces_session_permissions() {
        let directory = tempfile::tempdir().expect("tempdir");
        let base = directory.path().canonicalize().expect("base");
        let root = base.join("workspace");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("sub")).expect("sub");
        std::fs::create_dir_all(root.join(".vanora")).expect(".vanora");
        std::fs::create_dir_all(&outside).expect("outside");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("escape")).expect("symlink");

        let plugin_perms = PluginPermissions {
            exec: true,
            ..Default::default()
        };

        // FullAccess still rejects cwd escaping the workspace or targeting `.vanora`.
        let full = make_actions(
            &root,
            SessionPermissions::new(
                PermissionPreset::FullAccess,
                PermissionRules::empty(),
                false,
            ),
        );
        for bad_cwd in [
            outside.to_string_lossy().into_owned(),
            "../outside".to_owned(),
            ".vanora".to_owned(),
        ] {
            let err = full
                .call(
                    "exec",
                    json!({ "command": "true", "options": { "cwd": bad_cwd } }),
                    &plugin_perms,
                )
                .await
                .expect_err("disallowed cwd must be rejected");
            assert_eq!(err.code, PluginErrorCode::PermissionDenied);
        }
        #[cfg(unix)]
        {
            let err = full
                .call(
                    "exec",
                    json!({ "command": "true", "options": { "cwd": "escape" } }),
                    &plugin_perms,
                )
                .await
                .expect_err("symlinked cwd escaping workspace must be rejected");
            assert_eq!(err.code, PluginErrorCode::PermissionDenied);
        }

        // Valid workspace subdirectory succeeds under FullAccess.
        let ok = full
            .call(
                "exec",
                json!({ "command": "sh", "args": ["-c", "printf ok"], "options": { "cwd": "sub" } }),
                &plugin_perms,
            )
            .await
            .expect("valid workspace exec");
        assert_eq!(ok["stdout"], json!("ok"));

        // Plan mode without a sandbox denies exec.
        let mut plan_perms = SessionPermissions::new(
            PermissionPreset::AskForApproval,
            PermissionRules::empty(),
            false,
        );
        plan_perms.enter_plan();
        let plan_actions = make_actions(&root, plan_perms);
        let err = plan_actions
            .call("exec", json!({ "command": "true" }), &plugin_perms)
            .await
            .expect_err("plan mode without sandbox must deny exec");
        assert_eq!(err.code, PluginErrorCode::PermissionDenied);

        // ApprovalPolicy::Never without a sandbox denies exec even if sandbox_active flag was stale.
        let never_actions = make_actions(
            &root,
            SessionPermissions::from_axes(
                PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never),
                PermissionRules::empty(),
                true,
            ),
        );
        let err = never_actions
            .call("exec", json!({ "command": "true" }), &plugin_perms)
            .await
            .expect_err("unconfined exec under Never must be denied");
        assert_eq!(err.code, PluginErrorCode::PermissionDenied);

        // Explicit deny rule blocks exec even under FullAccess.
        let denied_actions = make_actions(
            &root,
            SessionPermissions::new(
                PermissionPreset::FullAccess,
                PermissionRules::from_json(r#"{"deny":["Bash(rm:*)"]}"#).expect("rules"),
                false,
            ),
        );
        let err = denied_actions
            .call(
                "exec",
                json!({ "command": "/bin/rm", "args": ["-rf", "/"] }),
                &plugin_perms,
            )
            .await
            .expect_err("deny rule must block plugin exec");
        assert_eq!(err.code, PluginErrorCode::PermissionDenied);
    }

    #[test]
    fn shell_quote_for_uses_powershell_single_quote_escaping() {
        // PowerShell quoting is a pure string transform; the Unix path is
        // observed through a real exec below.
        assert_eq!(
            shell_quote_for(
                "a'b",
                crate::runtime::tool_shell::ToolShellKind::WindowsPowerShell
            ),
            "'a''b'"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plugin_exec_quotes_unix_arguments() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical");
        let actions = make_actions(
            &root,
            SessionPermissions::new(
                PermissionPreset::FullAccess,
                PermissionRules::empty(),
                false,
            ),
        );
        let plugin_perms = PluginPermissions {
            exec: true,
            ..Default::default()
        };
        let output = actions
            .call(
                "exec",
                json!({ "command": "printf", "args": ["%s", "a'b"] }),
                &plugin_perms,
            )
            .await
            .unwrap();
        assert_eq!(output["stdout"], json!("a'b"));
    }

    #[tokio::test]
    async fn plugin_exec_honors_cancellation_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical");
        let actions = make_actions(
            &root,
            SessionPermissions::new(
                PermissionPreset::FullAccess,
                PermissionRules::empty(),
                false,
            ),
        );
        actions.cancellation.cancel();
        let plugin_perms = PluginPermissions {
            exec: true,
            ..Default::default()
        };
        // The command never runs: the cancelled token wins the biased select
        // before the executor is asked to start it. It only has to be one the
        // shared authorization path accepts, and `sleep` is refused there as an
        // explicit model wait.
        let err = actions
            .call("exec", json!({ "command": "true" }), &plugin_perms)
            .await
            .expect_err("cancelled plugin exec must error");
        assert_eq!(err.code, PluginErrorCode::Timeout);
    }
}
