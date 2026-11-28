//! T1-style external process runtime.
//!
//! The child speaks length-prefixed JSON over stdin/stdout. It receives
//! registration requests and events, and can call back into the host through
//! `action` messages. This is intentionally a narrow protocol, not a Node or Pi
//! compatibility layer.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Stdio,
};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
};

use super::{
    CommandOutcome, PluginActions, PluginCommandSpec, PluginError, PluginErrorCode,
    PluginEventName, PluginId, PluginManifest, PluginPermissions, PluginResult, PluginRuntime,
    PluginToolSpec,
};
use crate::tools::ToolResult;

const MAX_FRAME_BYTES: usize = 1024 * 1024;
const STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

struct ProcessIo {
    _child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    next_id: u64,
    tainted: bool,
}

/// Marks the length-prefixed stdin/stdout stream tainted and terminates the
/// child if an in-flight request is cancelled, times out, or fails mid-frame.
struct RequestTaintGuard<'a> {
    io: &'a mut ProcessIo,
    completed: bool,
}

impl<'a> RequestTaintGuard<'a> {
    fn new(io: &'a mut ProcessIo) -> Self {
        Self {
            io,
            completed: false,
        }
    }

    fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for RequestTaintGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.io.tainted = true;
            let _ = self.io._child.start_kill();
        }
    }
}

pub(crate) struct ProcessHost {
    plugin: PluginId,
    io: Mutex<ProcessIo>,
    tools: Vec<PluginToolSpec>,
    commands: Vec<PluginCommandSpec>,
    events: Vec<PluginEventName>,
}

impl ProcessHost {
    pub(crate) async fn spawn(manifest: &PluginManifest, root: &Path) -> PluginResult<Self> {
        if manifest.api_version != 1 {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.name.clone(),
                format!("unsupported apiVersion {}", manifest.api_version),
            ));
        }
        let command = match &manifest.runtime {
            Some(PluginRuntime::Process { command }) if !command.is_empty() => command,
            _ => {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidManifest,
                    manifest.name.clone(),
                    "process runtime requires a non-empty command",
                ));
            }
        };
        let program = root.join(&command[0]);
        let program = if program.exists() {
            program
        } else {
            PathBuf::from(&command[0])
        };
        let mut process = Command::new(&program);
        process
            .env_remove(crate::OSC7577_TOKEN_ENV)
            .args(&command[1..])
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            process.process_group(0);
        }
        let mut child = process.spawn().map_err(|error| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.name.clone(),
                format!("cannot spawn plugin process {}: {error}", program.display()),
            )
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            PluginError::for_plugin(
                PluginErrorCode::Runtime,
                manifest.name.clone(),
                "plugin stdin was not piped",
            )
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            PluginError::for_plugin(
                PluginErrorCode::Runtime,
                manifest.name.clone(),
                "plugin stdout was not piped",
            )
        })?;
        let plugin = PluginId::from(manifest.name.clone());
        let io = ProcessIo {
            _child: child,
            stdin,
            stdout,
            next_id: 1,
            tainted: false,
        };
        let host = Self {
            plugin,
            io: Mutex::new(io),
            tools: Vec::new(),
            commands: Vec::new(),
            events: Vec::new(),
        };

        let initialized = tokio::time::timeout(STARTUP_TIMEOUT, async {
            let mut io = host.io.lock().await;
            let id = next_id(&mut io);
            write_message(
                &mut io,
                &json!({
                    "type": "initialize",
                    "id": id,
                    "apiVersion": 1,
                    "plugin": {
                        "name": manifest.name,
                        "version": manifest.version,
                        "root": root.to_string_lossy(),
                    },
                    "cwd": root.to_string_lossy(),
                    "permissions": manifest.permissions,
                }),
            )
            .await?;
            loop {
                let message = read_message(&mut io).await?;
                match message.get("type").and_then(Value::as_str) {
                    Some("initialized") => return Ok::<_, PluginError>(message),
                    Some("log") => log_message(&message),
                    Some(_) => {
                        return Err(PluginError::for_plugin(
                            PluginErrorCode::InvalidManifest,
                            manifest.name.clone(),
                            "plugin process sent an unexpected startup message",
                        ));
                    }
                    None => {
                        return Err(PluginError::for_plugin(
                            PluginErrorCode::InvalidManifest,
                            manifest.name.clone(),
                            "plugin process sent a message without a type",
                        ));
                    }
                }
            }
        })
        .await
        .map_err(|_| {
            PluginError::for_plugin(
                PluginErrorCode::Timeout,
                manifest.name.clone(),
                "plugin process did not initialize in time",
            )
        })??;
        let raw: RawRegistrations = serde_json::from_value(initialized).map_err(|error| {
            PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.name.clone(),
                format!("invalid process registrations: {error}"),
            )
        })?;
        let mut host = host;
        host.tools = convert_tools(raw.tools, &manifest.name)?;
        host.commands = convert_commands(raw.commands, &manifest.name)?;
        host.events = convert_events(raw.events, &manifest.name)?;
        Ok(host)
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
        actions: Option<std::sync::Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<ToolResult> {
        let value = self
            .request(
                "executeTool",
                &json!({
                    "name": name,
                    "args": args,
                    "cwd": cwd.to_string_lossy(),
                    "sessionId": session_id,
                }),
                actions,
                permissions,
            )
            .await?;
        Ok(ToolResult {
            content: value
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            is_error: value
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            content_blocks: Vec::new(),
            details: value.get("details").cloned(),
            usage: None,
            ordered_content: None,
            codemode_value: None,
        })
    }

    pub(crate) async fn execute_command_with_actions(
        &self,
        name: &str,
        args: &str,
        cwd: &Path,
        session_id: &str,
        actions: Option<std::sync::Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<CommandOutcome> {
        let value = self
            .request(
                "executeCommand",
                &json!({
                    "name": name,
                    "args": args,
                    "cwd": cwd.to_string_lossy(),
                    "sessionId": session_id,
                }),
                actions,
                permissions,
            )
            .await?;
        Ok(CommandOutcome {
            prompt: value
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    pub(crate) async fn dispatch_with_actions(
        &self,
        event: PluginEventName,
        payload: Value,
        cwd: &Path,
        session_id: &str,
        actions: Option<std::sync::Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<Value> {
        self.request(
            "event",
            &json!({
                "event": event_name(event),
                "payload": payload,
                "cwd": cwd.to_string_lossy(),
                "sessionId": session_id,
            }),
            actions,
            permissions,
        )
        .await
    }

    async fn request(
        &self,
        kind: &str,
        body: &Value,
        actions: Option<std::sync::Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<Value> {
        self.request_with_timeout(kind, body, actions, permissions, REQUEST_TIMEOUT)
            .await
    }

    async fn request_with_timeout(
        &self,
        kind: &str,
        body: &Value,
        actions: Option<std::sync::Arc<PluginActions>>,
        permissions: PluginPermissions,
        request_timeout: std::time::Duration,
    ) -> PluginResult<Value> {
        tokio::time::timeout(request_timeout, async {
            let mut io = self.io.lock().await;
            if io.tainted {
                return Err(self.protocol_error(
                    "plugin process transport is closed after a previous incomplete request",
                ));
            }
            let mut guard = RequestTaintGuard::new(&mut io);
            let id = next_id(guard.io);
            let mut message = body.clone();
            message["type"] = Value::String(kind.to_owned());
            message["id"] = Value::from(id);
            write_message(guard.io, &message).await?;
            loop {
                let message = read_message(guard.io).await?;
                match message.get("type").and_then(Value::as_str) {
                    Some("result") => {
                        if message.get("id").and_then(Value::as_u64) != Some(id) {
                            return Err(
                                self.protocol_error("plugin result id does not match request")
                            );
                        }
                        guard.complete();
                        if let Some(error) = message.get("error") {
                            return Err(self.protocol_error(&format!("plugin error: {error}")));
                        }
                        return Ok(message.get("value").cloned().unwrap_or(Value::Null));
                    }
                    Some("action") => {
                        self.handle_action(guard.io, &message, actions.as_ref(), &permissions)
                            .await?;
                    }
                    Some("log") => log_message(&message),
                    Some(other) => {
                        return Err(
                            self.protocol_error(&format!("unexpected plugin message {other:?}"))
                        );
                    }
                    None => return Err(self.protocol_error("plugin message has no type")),
                }
            }
        })
        .await
        .map_err(|_| {
            PluginError::for_plugin(
                PluginErrorCode::Timeout,
                self.plugin.clone(),
                "plugin process request timed out",
            )
        })?
    }

    async fn handle_action(
        &self,
        io: &mut ProcessIo,
        message: &Value,
        actions: Option<&std::sync::Arc<PluginActions>>,
        permissions: &PluginPermissions,
    ) -> PluginResult<()> {
        let id = message
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| self.protocol_error("action has no id"))?;
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        let result = match actions {
            Some(actions) => actions.call(method, params, permissions).await,
            None => Err(self.protocol_error("plugin action context is unavailable")),
        };
        let response = match result {
            Ok(value) => json!({ "type": "actionResult", "id": id, "value": value }),
            Err(error) => json!({
                "type": "actionResult",
                "id": id,
                "error": error.to_string(),
            }),
        };
        write_message(io, &response).await
    }

    #[cfg(test)]
    pub(crate) async fn shutdown(&mut self) {
        let mut io = self.io.lock().await;
        let id = next_id(&mut io);
        let _ = write_message(&mut io, &json!({ "type": "shutdown", "id": id })).await;
        let _ = io._child.start_kill();
    }

    fn protocol_error(&self, message: &str) -> PluginError {
        PluginError::for_plugin(PluginErrorCode::Runtime, self.plugin.clone(), message)
    }
}

fn next_id(io: &mut ProcessIo) -> u64 {
    let id = io.next_id;
    io.next_id = io.next_id.saturating_add(1);
    id
}

async fn write_message(io: &mut ProcessIo, message: &Value) -> PluginResult<()> {
    let bytes = serde_json::to_vec(message).map_err(|error| {
        PluginError::new(
            PluginErrorCode::Runtime,
            format!("cannot serialize plugin message: {error}"),
        )
    })?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(PluginError::new(
            PluginErrorCode::ResourceLimit,
            "plugin message exceeds frame limit",
        ));
    }
    io.stdin
        .write_all(&(bytes.len() as u32).to_le_bytes())
        .await
        .map_err(io_error)?;
    io.stdin.write_all(&bytes).await.map_err(io_error)?;
    io.stdin.flush().await.map_err(io_error)?;
    Ok(())
}

async fn read_message(io: &mut ProcessIo) -> PluginResult<Value> {
    let mut length = [0_u8; 4];
    io.stdout.read_exact(&mut length).await.map_err(io_error)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(PluginError::new(
            PluginErrorCode::ResourceLimit,
            "plugin message exceeds frame limit",
        ));
    }
    let mut bytes = vec![0_u8; length];
    io.stdout.read_exact(&mut bytes).await.map_err(io_error)?;
    serde_json::from_slice(&bytes).map_err(|error| {
        PluginError::new(
            PluginErrorCode::InvalidManifest,
            format!("invalid plugin message: {error}"),
        )
    })
}

fn io_error(error: std::io::Error) -> PluginError {
    PluginError::new(PluginErrorCode::Io, format!("plugin process I/O: {error}"))
}

fn log_message(message: &Value) {
    let level = message
        .get("level")
        .and_then(Value::as_str)
        .unwrap_or("info");
    let text = message
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    eprintln!("vanora plugin process: [{level}] {text}");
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

fn default_parameters() -> Value {
    json!({ "type": "object" })
}

fn convert_tools(raw: Vec<RawTool>, plugin: &str) -> PluginResult<Vec<PluginToolSpec>> {
    let mut names = HashSet::new();
    raw.into_iter()
        .map(|tool| {
            if tool.name.is_empty() || !names.insert(tool.name.clone()) {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidManifest,
                    plugin,
                    "process tool names must be non-empty and unique",
                ));
            }
            let execution_mode = match tool.execution_mode.as_deref() {
                None | Some("sequential") => crate::ToolExecutionMode::Sequential,
                Some("parallel") => crate::ToolExecutionMode::Parallel,
                Some(other) => {
                    return Err(PluginError::for_plugin(
                        PluginErrorCode::InvalidManifest,
                        plugin,
                        format!("invalid executionMode {other:?}"),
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

fn convert_commands(raw: Vec<RawCommand>, plugin: &str) -> PluginResult<Vec<PluginCommandSpec>> {
    let mut names = HashSet::new();
    raw.into_iter()
        .map(|command| {
            if command.name.is_empty() || !names.insert(command.name.clone()) {
                return Err(PluginError::for_plugin(
                    PluginErrorCode::InvalidManifest,
                    plugin,
                    "process command names must be non-empty and unique",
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

fn convert_events(raw: Vec<String>, plugin: &str) -> PluginResult<Vec<PluginEventName>> {
    let mut events = Vec::new();
    for name in raw {
        let event = event_from_str(&name).ok_or_else(|| {
            PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                plugin,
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

    #[tokio::test]
    async fn process_runtime_registers_and_executes_tools_and_commands() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("plugin.py"),
            r#"
import json
import struct
import sys

def read():
    header = sys.stdin.buffer.read(4)
    if not header:
        sys.exit(0)
    length = struct.unpack("<I", header)[0]
    return json.loads(sys.stdin.buffer.read(length))

def write(message):
    data = json.dumps(message).encode()
    sys.stdout.buffer.write(struct.pack("<I", len(data)) + data)
    sys.stdout.buffer.flush()

while True:
    message = read()
    kind = message.get("type")
    if kind == "initialize":
        write({
            "type": "initialized",
            "tools": [
                {
                    "name": "hello",
                    "description": "Say hello",
                    "parameters": {"type": "object"},
                },
                {
                    "name": "read_fixture",
                    "description": "Read through the host",
                    "parameters": {"type": "object"},
                },
            ],
            "commands": [{"name": "greet", "description": "Greet"}],
            "events": [],
        })
    elif kind == "executeTool":
        if message.get("name") == "read_fixture":
            write({
                "type": "action",
                "id": 900,
                "method": "tools.call",
                "params": {"name": "read", "input": {"path": "input.txt"}},
            })
            while True:
                reply = read()
                if reply.get("type") == "actionResult" and reply.get("id") == 900:
                    write({
                        "type": "result",
                        "id": message["id"],
                        "value": {"content": reply["value"]["content"]},
                    })
                    break
        else:
            name = message.get("args", {}).get("name", "world")
            write({
                "type": "result",
                "id": message["id"],
                "value": {"content": "hello " + name},
            })
    elif kind == "executeCommand":
        write({
            "type": "result",
            "id": message["id"],
            "value": {"prompt": "Handled " + message.get("args", "")},
        })
    elif kind == "shutdown":
        break
    else:
        write({"type": "result", "id": message.get("id"), "value": {}})
"#,
        )
        .unwrap();
        std::fs::write(directory.path().join("input.txt"), "hello action").unwrap();
        let manifest = PluginManifest {
            api_version: 1,
            name: "process-test".to_owned(),
            version: "0.1.0".to_owned(),
            description: None,
            runtime: Some(PluginRuntime::Process {
                command: vec!["python3".to_owned(), "plugin.py".to_owned()],
            }),
            tui: None,
            resources: Default::default(),
            permissions: Default::default(),
        };
        let mut host = ProcessHost::spawn(&manifest, directory.path())
            .await
            .unwrap();
        assert_eq!(host.tools()[0].name, "hello");
        assert_eq!(host.commands()[0].name, "greet");
        let result = host
            .execute_tool_with_actions(
                "hello",
                json!({"name": "Ada"}),
                directory.path(),
                "s1",
                None,
                PluginPermissions::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.content, "hello Ada");
        let command = host
            .execute_command_with_actions(
                "greet",
                "Ada",
                directory.path(),
                "s1",
                None,
                PluginPermissions::default(),
            )
            .await
            .unwrap();
        assert_eq!(command.prompt.as_deref(), Some("Handled Ada"));

        let actions = std::sync::Arc::new(crate::plugins::PluginActions {
            session_info: json!({
                "id": "s1",
                "cwd": directory.path().to_string_lossy(),
                "name": "test",
                "model": {"provider": "test", "id": "model"},
                "thinkingLevel": null,
                "mode": "headless"
            }),
            session_messages: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            session_entries: std::sync::Arc::new(std::sync::Mutex::new(
                vanora_session::SessionSnapshot {
                    id: vanora_session::SessionId::new(),
                    created_at_ms: 0,
                    metadata: vanora_session::SessionMetadata::new(json!({})),
                    entries: Vec::new(),
                    active_leaf: None,
                },
            )),
            model_info: json!({"provider": "test", "id": "model", "name": "Model"}),
            settings: None,
            workspace: crate::tool_fs::ToolWorkspace::local(directory.path()).unwrap(),
            command_executor: std::sync::Arc::new(
                crate::tool_command::LocalToolCommandExecutor::default(),
            ),
            interaction: None,
            queue: None,
            permissions: crate::permissions::SessionPermissions::new(
                crate::legacy_permission_preset(crate::PermissionMode::Allow),
                crate::permissions::PermissionRules::empty(),
                false,
            ),
            allowed_tools: std::sync::Mutex::new(std::collections::HashSet::new()),
            mcp: crate::mcp::McpClientManager::empty(directory.path().to_path_buf()),
            cancellation: crate::CancellationToken::new(),
            image_resize: None,
        });
        let permissions = PluginPermissions {
            tools: vec!["read".to_owned()],
            ..Default::default()
        };
        let read = host
            .execute_tool_with_actions(
                "read_fixture",
                json!({}),
                directory.path(),
                "s1",
                Some(actions),
                permissions,
            )
            .await
            .unwrap();
        assert_eq!(read.content, "hello action");
        host.shutdown().await;

        let mut manager = super::super::PluginManager::empty();
        manager
            .load_plugin(manifest, directory.path().to_path_buf())
            .await
            .unwrap();
        let result = manager
            .execute_tool_with_actions(
                "hello",
                json!({"name": "manager"}),
                directory.path(),
                "s1",
                None,
            )
            .await
            .unwrap();
        assert_eq!(result.content, "hello manager");
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn timed_out_request_taints_transport_so_subsequent_calls_cannot_desync() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("slow_plugin.py");
        std::fs::write(
            &script,
            r#"import json, struct, sys, time

def read():
    header = sys.stdin.buffer.read(4)
    if len(header) < 4:
        return None
    size = struct.unpack("<I", header)[0]
    return json.loads(sys.stdin.buffer.read(size).decode("utf-8"))

def write(value):
    data = json.dumps(value).encode("utf-8")
    sys.stdout.buffer.write(struct.pack("<I", len(data)))
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()

while True:
    message = read()
    if message is None:
        break
    kind = message.get("type")
    if kind == "initialize":
        write({"type": "initialized", "id": message["id"], "tools": [], "commands": [], "events": []})
    elif kind == "executeTool":
        time.sleep(0.5)
        write({"type": "result", "id": message["id"], "value": {"content": "late"}})
"#,
        )
        .unwrap();
        let manifest = PluginManifest {
            api_version: 1,
            name: "slow-plugin".to_owned(),
            version: "0.1.0".to_owned(),
            description: None,
            runtime: Some(PluginRuntime::Process {
                command: vec!["python3".to_owned(), "slow_plugin.py".to_owned()],
            }),
            tui: None,
            resources: Default::default(),
            permissions: Default::default(),
        };

        let mut host = ProcessHost::spawn(&manifest, directory.path())
            .await
            .unwrap();
        let error = host
            .request_with_timeout(
                "executeTool",
                &json!({"name": "slow", "args": {}, "cwd": ".", "sessionId": "s1"}),
                None,
                PluginPermissions::default(),
                std::time::Duration::from_millis(50),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, PluginErrorCode::Timeout);

        let second = host
            .request(
                "executeTool",
                &json!({"name": "slow", "args": {}, "cwd": ".", "sessionId": "s1"}),
                None,
                PluginPermissions::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(second.code, PluginErrorCode::Runtime);
        assert!(second.message.contains("closed"), "{}", second.message);
        host.shutdown().await;
    }
}
