//! MCP stdio client used by the built-in tool dispatcher.
//!
//! User-level servers are configured in `~/.vanora/mcp.json` using the
//! standard `mcpServers` shape. Only stdio servers are supported here.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fmt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

use crate::{ConstrainedSampling, model::ToolSpec, tools::ToolResult};

const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOOL_LIST_PAGES: usize = 100;

/// MCP stdio server definitions, loaded from `~/.vanora/mcp.json`.
#[derive(Clone, Debug, Default)]
pub struct McpConfig {
    pub servers: BTreeMap<String, McpServerConfig>,
    invalid_servers: Vec<(String, String)>,
}

/// A configured MCP server. `command` is executed directly, without a shell.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(rename = "type", default)]
    pub transport_type: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub url: Option<String>,
}

impl McpConfig {
    /// Load the user MCP file. A missing file means that MCP is disabled.
    pub fn load_default() -> Result<Self> {
        let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) else {
            return Ok(Self::default());
        };
        let path = PathBuf::from(home).join(".vanora").join("mcp.json");
        Self::load_from_path(&path)
    }

    /// Load an MCP file at an explicit path.
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("read MCP config {}", path.display()));
            }
        };
        let raw: Value = serde_json::from_slice(&raw)
            .with_context(|| format!("parse MCP config {}", path.display()))?;
        Self::from_value(raw).with_context(|| format!("parse MCP config {}", path.display()))
    }

    fn from_value(value: Value) -> Result<Self> {
        let config = value
            .as_object()
            .context("MCP config must be a JSON object")?;
        let Some(servers) = config.get("mcpServers") else {
            return Ok(Self::default());
        };
        let servers = servers
            .as_object()
            .context("MCP config mcpServers must be a JSON object")?;

        let mut parsed = Self::default();
        for (name, value) in servers {
            match serde_json::from_value::<McpServerConfig>(value.clone()) {
                Ok(server) => {
                    parsed.servers.insert(name.clone(), server);
                }
                Err(error) => parsed
                    .invalid_servers
                    .push((name.clone(), error.to_string())),
            }
        }
        Ok(parsed)
    }
}

/// Owns the connected server processes for one agent session.
pub(crate) struct McpClientManager {
    config: McpConfig,
    working_directory: PathBuf,
    clients: Vec<McpClient>,
    definitions: Vec<ToolSpec>,
    routes: HashMap<String, (usize, String)>,
    diagnostics: Vec<String>,
    connected: bool,
}

impl McpClientManager {
    pub(crate) fn new(config: McpConfig, working_directory: PathBuf) -> Self {
        Self {
            config,
            working_directory,
            clients: Vec::new(),
            definitions: Vec::new(),
            routes: HashMap::new(),
            diagnostics: Vec::new(),
            connected: false,
        }
    }

    pub(crate) fn empty(working_directory: PathBuf) -> Self {
        Self::new(McpConfig::default(), working_directory)
    }

    pub(crate) async fn connect(&mut self) -> Result<()> {
        if self.connected {
            return Ok(());
        }
        let mut clients = Vec::new();
        let mut definitions = Vec::new();
        let mut routes = HashMap::new();
        let mut used_names = HashSet::new();

        for (server_name, error) in &self.config.invalid_servers {
            self.diagnostics.push(format!(
                "MCP server {server_name:?} skipped: invalid configuration: {error}"
            ));
        }

        for (server_name, config) in &self.config.servers {
            if config.enabled == Some(false) {
                continue;
            }
            if let Err(error) = validate_server(server_name, config) {
                self.diagnostics
                    .push(format!("MCP server {server_name:?} skipped: {error:#}"));
                continue;
            }
            let command = config.command.as_deref().unwrap_or_default();
            let client =
                match McpClient::connect(server_name, config, command, &self.working_directory)
                    .await
                    .with_context(|| format!("connect MCP stdio server {server_name:?}"))
                {
                    Ok(client) => client,
                    Err(error) => {
                        self.diagnostics
                            .push(format!("MCP server {server_name:?} skipped: {error:#}"));
                        continue;
                    }
                };
            let tools = match client
                .list_tools()
                .await
                .with_context(|| format!("list tools from MCP stdio server {server_name:?}"))
            {
                Ok(tools) => tools,
                Err(error) => {
                    self.diagnostics
                        .push(format!("MCP server {server_name:?} skipped: {error:#}"));
                    continue;
                }
            };
            let client_index = clients.len();

            let malformed_tool = tools.iter().find_map(|tool| {
                if !tool.is_object() {
                    return Some("entry is not an object");
                }
                if tool
                    .get("name")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    return Some("tool has no valid name");
                }
                if !tool.get("inputSchema").is_some_and(Value::is_object) {
                    return Some("tool inputSchema is missing or is not an object");
                }
                None
            });
            if let Some(reason) = malformed_tool {
                self.diagnostics.push(format!(
                    "MCP server {server_name:?} skipped: tools/list {reason}"
                ));
                continue;
            }

            for tool in tools {
                let server_tool_name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
                let exposed_name = unique_tool_name(server_name, server_tool_name, &mut used_names);
                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("MCP tool")
                    .to_owned();
                let input_schema = tool["inputSchema"].clone();
                definitions.push(ToolSpec {
                    name: exposed_name.clone(),
                    description,
                    input_schema,
                    constrained_sampling: None::<ConstrainedSampling>,
                });
                routes.insert(exposed_name, (client_index, server_tool_name.to_owned()));
            }
            clients.push(client);
        }

        self.clients = clients;
        self.definitions = definitions;
        self.routes = routes;
        self.connected = true;
        Ok(())
    }

    pub(crate) fn take_diagnostics(&mut self) -> Vec<String> {
        std::mem::take(&mut self.diagnostics)
    }

    pub(crate) fn definitions(&self) -> &[ToolSpec] {
        &self.definitions
    }

    pub(crate) async fn call_tool(&mut self, exposed_name: &str, arguments: &Value) -> ToolResult {
        let Some((client_index, server_tool_name)) = self.routes.get(exposed_name).cloned() else {
            return ToolResult {
                content: format!("unknown MCP tool {exposed_name:?}"),
                is_error: true,
            };
        };
        let Some(arguments) = arguments.as_object() else {
            return ToolResult {
                content: "MCP tool arguments must be a JSON object".to_owned(),
                is_error: true,
            };
        };
        match self.clients[client_index]
            .call_tool(&server_tool_name, Value::Object(arguments.clone()))
            .await
        {
            Ok(result) => {
                let content = mcp_result_content(&result);
                ToolResult {
                    content,
                    is_error: result
                        .get("isError")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                }
            }
            Err(error) => ToolResult {
                content: format!("MCP tool call failed: {error:#}"),
                is_error: true,
            },
        }
    }
}

struct McpClient {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_request_id: u64,
    poisoned: bool,
}

impl McpClient {
    async fn connect(
        server_name: &str,
        config: &McpServerConfig,
        command: &str,
        working_directory: &Path,
    ) -> Result<Self> {
        let cwd = config
            .cwd
            .as_ref()
            .map(|cwd| {
                if cwd.is_absolute() {
                    cwd.clone()
                } else {
                    working_directory.join(cwd)
                }
            })
            .unwrap_or_else(|| working_directory.to_path_buf());
        let mut process = Command::new(command);
        process
            .args(&config.args)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // MCP stdout is protocol-only; discard stderr so a server cannot
            // write control sequences into the local TUI's terminal.
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (key, value) in &config.env {
            process.env(
                key,
                expand_environment(value).with_context(|| {
                    format!("expand environment value {key:?} for MCP server {server_name:?}")
                })?,
            );
        }
        let mut child = process
            .spawn()
            .with_context(|| format!("spawn command {command:?} in {}", cwd.display()))?;
        let stdin = child
            .stdin
            .take()
            .context("MCP server stdin was not piped")?;
        let stdout = child
            .stdout
            .take()
            .context("MCP server stdout was not piped")?;
        let mut client = Self {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout),
            next_request_id: 1,
            poisoned: false,
        };

        let result = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": LATEST_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name":"vanora","version":env!("CARGO_PKG_VERSION")}
                }),
            )
            .await
            .context("initialize MCP connection")?;
        let selected_version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .context("MCP initialize result has no protocolVersion")?;
        if !matches!(
            selected_version,
            "2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05"
        ) {
            bail!("MCP server selected unsupported protocol version {selected_version:?}");
        }
        if result
            .get("capabilities")
            .and_then(Value::as_object)
            .is_none()
            || result
                .pointer("/serverInfo/name")
                .and_then(Value::as_str)
                .is_none()
            || result
                .pointer("/serverInfo/version")
                .and_then(Value::as_str)
                .is_none()
        {
            bail!("MCP initialize result must include capabilities and serverInfo.name");
        }
        client.notify("notifications/initialized").await?;
        Ok(client)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        if self.poisoned {
            bail!("MCP connection is unusable after a previous incomplete request");
        }
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let result = timeout(REQUEST_TIMEOUT, async {
            self.write_message(&request).await?;
            self.read_response(id).await
        })
        .await;
        match result {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => {
                if error.downcast_ref::<McpRemoteError>().is_none() {
                    self.poisoned = true;
                }
                Err(error)
            }
            Err(_) => {
                self.poisoned = true;
                bail!(
                    "MCP request {method:?} timed out after {} seconds",
                    REQUEST_TIMEOUT.as_secs()
                )
            }
        }
    }

    async fn notify(&mut self, method: &str) -> Result<()> {
        timeout(
            REQUEST_TIMEOUT,
            self.write_message(&json!({"jsonrpc":"2.0","method":method})),
        )
        .await
        .with_context(|| format!("MCP notification {method:?} timed out"))?
    }

    async fn write_message(&mut self, value: &Value) -> Result<()> {
        let mut message = serde_json::to_vec(value).context("encode MCP JSON-RPC message")?;
        if message.len() > MAX_MESSAGE_BYTES {
            bail!("MCP JSON-RPC message exceeds {} bytes", MAX_MESSAGE_BYTES);
        }
        message.push(b'\n');
        self.stdin
            .write_all(&message)
            .await
            .context("write MCP JSON-RPC message")?;
        self.stdin
            .flush()
            .await
            .context("flush MCP JSON-RPC message")
    }

    async fn read_response(&mut self, expected_id: u64) -> Result<Value> {
        loop {
            let mut line = Vec::new();
            loop {
                let available = self
                    .stdout
                    .fill_buf()
                    .await
                    .context("read MCP stdio response")?;
                if available.is_empty() {
                    self.poisoned = true;
                    if line.is_empty() {
                        bail!("MCP server closed stdout before replying");
                    }
                    bail!("MCP server closed stdout in the middle of a JSON-RPC line");
                }
                let newline = available.iter().position(|byte| *byte == b'\n');
                let chunk_length = newline.map_or(available.len(), |index| index + 1);
                if line.len().saturating_add(chunk_length) > MAX_MESSAGE_BYTES {
                    self.poisoned = true;
                    bail!("MCP response exceeds {} bytes", MAX_MESSAGE_BYTES);
                }
                line.extend_from_slice(&available[..chunk_length]);
                self.stdout.consume(chunk_length);
                if newline.is_some() {
                    break;
                }
            }
            let message: Value =
                serde_json::from_slice(&line).context("parse MCP JSON-RPC line")?;
            if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
                bail!("MCP server sent a message without jsonrpc=\"2.0\"");
            }
            let Some(id) = message.get("id").and_then(Value::as_u64) else {
                // Notifications and requests initiated by the server are outside the
                // capabilities Vanora advertises during initialize.
                continue;
            };
            if id != expected_id {
                continue;
            }
            if let Some(error) = message.get("error") {
                return Err(anyhow::Error::new(McpRemoteError {
                    code: error
                        .get("code")
                        .and_then(Value::as_i64)
                        .unwrap_or_default(),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                        .to_owned(),
                }));
            }
            return message
                .get("result")
                .cloned()
                .context("MCP JSON-RPC response has no result");
        }
    }

    async fn list_tools(&mut self) -> Result<Vec<Value>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut cursors = HashSet::new();
        for _ in 0..MAX_TOOL_LIST_PAGES {
            let mut params = serde_json::Map::new();
            if let Some(cursor_value) = &cursor {
                params.insert("cursor".to_owned(), Value::String(cursor_value.clone()));
            }
            let page = self.request("tools/list", Value::Object(params)).await?;
            let page_tools = page
                .get("tools")
                .and_then(Value::as_array)
                .context("MCP tools/list result has no tools array")?;
            tools.extend(page_tools.iter().cloned());
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_owned);
            let Some(next_cursor) = cursor.as_ref() else {
                return Ok(tools);
            };
            if !cursors.insert(next_cursor.clone()) {
                bail!("MCP tools/list returned duplicate cursor {next_cursor:?}");
            }
        }
        bail!("MCP tools/list exceeded {MAX_TOOL_LIST_PAGES} pages")
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
            .await
    }
}

#[derive(Debug)]
struct McpRemoteError {
    code: i64,
    message: String,
}

impl fmt::Display for McpRemoteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "MCP JSON-RPC error {}: {}",
            self.code, self.message
        )
    }
}

impl std::error::Error for McpRemoteError {}

fn expand_environment(value: &str) -> Result<String> {
    let mut output = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        output.push_str(&rest[..start]);
        rest = &rest[start + 2..];
        let end = rest
            .find('}')
            .context("unterminated `${NAME}` environment reference")?;
        let name = &rest[..end];
        if name.is_empty() {
            bail!("environment reference has an empty variable name");
        }
        output.push_str(
            &env::var(name).with_context(|| format!("environment variable {name:?} is not set"))?,
        );
        rest = &rest[end + 1..];
    }
    output.push_str(rest);
    Ok(output)
}

fn validate_server(name: &str, server: &McpServerConfig) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_-".contains(character))
    {
        bail!("server name must use only ASCII letters, digits, '_' or '-'");
    }
    if server
        .transport_type
        .as_deref()
        .is_some_and(|kind| kind != "stdio")
    {
        bail!("unsupported transport; only stdio is supported");
    }
    if server.url.is_some() {
        bail!("URL transports are not supported; only stdio is supported");
    }
    let command = server.command.as_deref().context("needs a command")?;
    if command.trim().is_empty() {
        bail!("command cannot be empty");
    }
    Ok(())
}

fn unique_tool_name(server: &str, tool: &str, used: &mut HashSet<String>) -> String {
    let base = format!("mcp__{}__{}", sanitize_name(server), sanitize_name(tool));
    if used.insert(base.clone()) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}__{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}

fn sanitize_name(value: &str) -> String {
    let sanitized = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if sanitized.is_empty() {
        "tool".to_owned()
    } else {
        sanitized
    }
}

fn mcp_result_content(result: &Value) -> String {
    let mut parts = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|block| match block.get("type").and_then(Value::as_str) {
            Some("text") => block
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            Some("image") => format!(
                "[MCP image result: {}]",
                block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown MIME type")
            ),
            _ => serde_json::to_string(block).unwrap_or_else(|_| "[MCP content]".to_owned()),
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.is_empty()
        && let Some(structured) = result.get("structuredContent")
    {
        parts.push(serde_json::to_string_pretty(structured).unwrap_or_default());
    }
    if parts.is_empty() {
        "MCP tool returned no content".to_owned()
    } else {
        parts.join("\n")
    }
}
