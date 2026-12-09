//! Session-scoped actions exposed to plugin code.

use std::{
    collections::HashSet,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, atomic::AtomicU32},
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

pub(crate) struct PluginActions {
    pub session_info: Value,
    pub session_messages: Arc<Mutex<Vec<Value>>>,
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
                let messages = self
                    .session_messages
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let total = messages.len();
                let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .min(1000) as usize;
                let page = messages
                    .into_iter()
                    .skip(offset)
                    .take(limit)
                    .collect::<Vec<_>>();
                Ok(json!({ "messages": page, "total": total }))
            }
            "session.entries" => {
                self.require_session_read(permissions)?;
                self.session_entries()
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
        let input = params
            .get("input")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let mut call = ToolCall {
            id: "plugin-action".to_owned(),
            name: name.to_owned(),
            input,
            arguments_error: None,
        };
        tools::coerce_call_for_known_tool(&mut call, &self.mcp, None);
        let root = self
            .workspace
            .local_root()
            .ok_or_else(|| invalid("plugin actions require a local workspace"))?;
        let mut permissions = self.permissions.clone();
        permissions.sandbox_active = self.command_executor.confinement().is_sandboxed();
        permissions.sandbox_refusal = self.command_executor.sandbox_refusal().map(str::to_owned);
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
        let command_line = shell_command(command, &args);

        let call = ToolCall {
            id: "plugin-exec".to_owned(),
            name: "bash".to_owned(),
            input: json!({ "command": command_line }),
            arguments_error: None,
        };
        let mut session_permissions = self.permissions.clone();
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
            "truncated": false,
        }))
    }
}

fn shell_command(command: &str, args: &[String]) -> String {
    shell_command_for(
        command,
        args,
        crate::runtime::tool_shell::tool_shell().kind(),
    )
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
            session_messages: Arc::new(Mutex::new(Vec::new())),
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
        assert_eq!(
            shell_quote_for("a'b", crate::runtime::tool_shell::ToolShellKind::UnixBash),
            "'a'\\''b'"
        );
        assert_eq!(
            shell_quote_for(
                "a'b",
                crate::runtime::tool_shell::ToolShellKind::WindowsPowerShell
            ),
            "'a''b'"
        );
        assert_eq!(
            shell_quote_for(
                "it\u{2019}s $(calc)",
                crate::runtime::tool_shell::ToolShellKind::WindowsPowerShell
            ),
            "'it\u{2019}\u{2019}s $(calc)'"
        );
        assert_eq!(
            shell_command_for(
                r"C:\Program Files\Git\bin\git.exe",
                &["@types/node".to_owned(), "it's ok".to_owned()],
                crate::runtime::tool_shell::ToolShellKind::WindowsPowerShell
            ),
            r"& 'C:\Program Files\Git\bin\git.exe' '@types/node' 'it''s ok'"
        );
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
        let cancel = actions.cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel.cancel();
        });
        let plugin_perms = PluginPermissions {
            exec: true,
            ..Default::default()
        };
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            actions.call(
                "exec",
                json!({ "command": "sh", "args": ["-c", "sleep 5"] }),
                &plugin_perms,
            ),
        )
        .await
        .expect("cancelled plugin exec must return promptly")
        .expect_err("cancelled plugin exec must error");
        assert_eq!(err.code, PluginErrorCode::Timeout);
    }
}
