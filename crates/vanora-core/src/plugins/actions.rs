//! Session-scoped actions exposed to plugin code.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Value, json};

use super::{PluginError, PluginErrorCode, PluginPermissions, PluginResult, SessionAccess};
use crate::{
    AgentQueueHandle, CancellationToken, InteractionClient, ModelImageResizeOptions,
    VanoraSettings,
    mcp::McpClientManager,
    model::ToolCall,
    permissions::SessionPermissions,
    tool_command::{SandboxPermissions, ToolCommandExecutor, ToolCommandRequest},
    tool_fs::{ToolPath, ToolWorkspace},
    tools,
};

pub(crate) struct PluginActions {
    pub session_info: Value,
    pub session_messages: Arc<Mutex<Vec<Value>>>,
    pub session_entries: Arc<Mutex<vanora_session::SessionSnapshot>>,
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
        let call = ToolCall {
            id: "plugin-action".to_owned(),
            name: name.to_owned(),
            input,
            arguments_error: None,
        };
        let root = self
            .workspace
            .local_root()
            .ok_or_else(|| invalid("plugin actions require a local workspace"))?;
        let mut permissions = self.permissions.clone();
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
        let mut emit = |_event: crate::AgentEvent| Ok(());
        let result = tools::execute_parallel_tool(
            authorized,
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
        let cwd = options
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .or_else(|| self.workspace.local_root())
            .ok_or_else(|| invalid("exec requires a working directory"))?;
        let timeout_ms = options
            .get("timeoutMs")
            .and_then(Value::as_u64)
            .unwrap_or(30_000)
            .clamp(1, 300_000);
        let command_line = shell_command(command, &args);
        let output = self
            .command_executor
            .execute(ToolCommandRequest {
                command: command_line,
                working_directory: ToolPath::new(cwd.to_string_lossy().into_owned()),
                timeout: Some(Duration::from_millis(timeout_ms)),
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await
            .map_err(|error| {
                PluginError::new(
                    PluginErrorCode::Io,
                    format!("plugin exec failed: {error:#}"),
                )
            })?;
        Ok(json!({
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
            "exitCode": output.exit_code,
            "truncated": false,
        }))
    }
}

fn shell_command(command: &str, args: &[String]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(shell_quote(command));
    parts.extend(args.iter().map(|arg| shell_quote(arg)));
    parts.join(" ")
}

fn shell_quote(value: &str) -> String {
    if value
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
