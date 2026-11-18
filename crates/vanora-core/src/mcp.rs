//! MCP client used by the built-in tool dispatcher.
//!
//! User-level servers are configured in `~/.vanora/mcp.json` using the
//! standard `mcpServers` shape. Stdio and Streamable HTTP servers are supported.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fmt,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::Poll,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use reqwest::{Client as HttpClient, Response, header};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::{Instant, timeout, timeout_at},
};

use crate::{
    CancellationToken, ConstrainedSampling, InteractionClient, InteractionKind,
    InteractionResponse, PermissionDecision, PermissionMode,
    model::{PiImageContent, PiInputContent, ToolSpec},
    tools::ToolResult,
};

const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const MAX_ERROR_MESSAGE_CHARS: usize = 500;
const MAX_TOOL_LIST_PAGES: usize = 1_000;
const MAX_RESOURCE_LIST_PAGES: usize = 1_000;
const MAX_AGGREGATED_RESOURCE_LIST_BYTES: usize = 1024 * 1024;
const MAX_MCP_OUTPUT_BYTES: usize = 20 * 1024;
const MCP_DIRECT_STARTUP_WAIT: Duration = Duration::from_secs(10);
const MCP_CONNECT_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(250), Duration::from_secs(1)];
const MAX_TOOL_NAME_LENGTH: usize = 64;
const CANCELLATION_NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(1);

/// MCP server definitions loaded from user and trusted project configuration.
#[derive(Clone, Debug)]
pub struct McpConfig {
    pub servers: BTreeMap<String, McpServerConfig>,
    /// Pi's top-level `autoEnableCodemode` switch. Vanora always declares its
    /// built-in `codemode` tool, so the manager reports when this is false
    /// instead of silently ignoring the setting.
    pub auto_enable_codemode: bool,
    invalid_servers: Vec<(String, String)>,
    project_config: Option<ProjectMcpConfig>,
    diagnostics: Vec<String>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            servers: BTreeMap::new(),
            auto_enable_codemode: true,
            invalid_servers: Vec::new(),
            project_config: None,
            diagnostics: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct ProjectMcpConfig {
    path: PathBuf,
    servers: BTreeMap<String, ProjectMcpServerEntry>,
    invalid_servers: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
enum ProjectMcpServerEntry {
    Defined(Box<McpServerConfig>),
    Override(ProjectMcpServerOverride),
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectMcpServerOverride {
    enabled: Option<bool>,
    exposure: Option<McpToolExposure>,
    tool_exposure: Option<IndexMap<String, McpToolExposure>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProjectMcpPolicy {
    Allow,
    ReadOnly,
}

impl ProjectMcpServerEntry {
    fn starts_server(&self) -> bool {
        match self {
            Self::Defined(server) => server.enabled != Some(false),
            Self::Override(overrides) => overrides.enabled == Some(true),
        }
    }

    fn permission_summary(&self, name: &str, global: Option<&McpServerConfig>) -> Value {
        match self {
            Self::Defined(server) => server_permission_summary(name, server),
            Self::Override(overrides) => json!({
                "name": name,
                "overrides": {
                    "enabled": overrides.enabled,
                    "exposure": overrides.exposure,
                    "toolExposure": overrides.tool_exposure,
                },
                "globalServer": global.map(|server| server_permission_summary(name, server)),
            }),
        }
    }
}

fn server_permission_summary(name: &str, server: &McpServerConfig) -> Value {
    json!({
        "name": name,
        "transport": if server.url.is_some() { "http" } else { "stdio" },
        "command": &server.command,
        "args": &server.args,
        "cwd": &server.cwd,
        "endpoint": server.url.as_deref().map(redacted_endpoint),
        "environmentVariableNames": server.env.keys().collect::<Vec<_>>(),
        "headerNames": server.headers.keys().collect::<Vec<_>>(),
    })
}

fn redacted_endpoint(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<invalid URL>".to_owned();
    };
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit('@')
        .next()
        .unwrap_or_default();
    format!("{scheme}://{authority}")
}

fn mcp_server_namespace(name: &str) -> String {
    name.replace('-', "_")
}

/// How an MCP tool is made available to the model.
///
/// This matches Pi's server-wide and per-tool MCP exposure modes.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpToolExposure {
    /// Keep tool schemas out of model requests; scripts can discover them from CodeMode.
    #[default]
    #[serde(alias = "codemode-deferred")]
    Codemode,
    /// Keep schemas out of model requests until `tool_search` loads them.
    Deferred,
    /// Include schemas in every model request.
    Direct,
    /// Do not make the tool callable from the model or CodeMode.
    Hidden,
}

/// A configured MCP server. `command` is executed directly, without a shell.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Human-readable server description, shown by `describeNamespace()`.
    #[serde(default)]
    pub description: Option<String>,
    /// Tool exposure. Pi defaults to CodeMode so large server schemas are not
    /// sent to the model on every request.
    #[serde(default)]
    pub exposure: Option<McpToolExposure>,
    /// Exposure overrides keyed by exact tool name or a `*` wildcard pattern.
    /// Exact names win over patterns, and the first matching pattern in
    /// configuration order wins, matching Pi.
    #[serde(default)]
    pub tool_exposure: IndexMap<String, McpToolExposure>,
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
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub timeout: Option<f64>,
    /// Provider-token authentication (`auth.provider` in Pi). It is parsed so
    /// unsupported credentials are reported instead of silently ignored.
    #[serde(default)]
    pub auth: Option<McpAuthConfig>,
    // Recognize this field so OAuth configuration is rejected explicitly instead
    // of being silently ignored by serde.
    #[serde(default)]
    pub oauth: Option<Value>,
}

/// Pi's provider-token authentication shape for HTTP MCP servers.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpAuthConfig {
    pub provider: String,
}

fn apply_auto_enable_codemode(config: &mut McpConfig, value: Option<&Value>, source: &str) {
    let Some(value) = value else {
        return;
    };
    match value.as_bool() {
        Some(enabled) => config.auto_enable_codemode = enabled,
        None => config
            .diagnostics
            .push(format!("{source} autoEnableCodemode must be a boolean")),
    }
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

    /// Load the user MCP file and record a project-local overlay for the
    /// configured working directory. The overlay is held until the runtime
    /// obtains permission to apply it, since a project file may start commands.
    pub fn load_for_project(project_dir: &Path) -> Result<Self> {
        let mut config = Self::load_default()?;
        let path = project_dir.join(".vanora").join("mcp.json");
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(config),
            Err(error) => {
                config.diagnostics.push(format!(
                    "could not read project MCP config {}: {error}",
                    path.display()
                ));
                return Ok(config);
            }
        };
        let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw);
        let value: Value = match serde_json::from_slice(raw) {
            Ok(value) => value,
            Err(error) => {
                config.diagnostics.push(format!(
                    "could not parse project MCP config {}: {error}",
                    path.display()
                ));
                return Ok(config);
            }
        };
        let Some(object) = value.as_object() else {
            config.diagnostics.push(format!(
                "project MCP config {} must be a JSON object",
                path.display()
            ));
            return Ok(config);
        };
        apply_auto_enable_codemode(
            &mut config,
            object.get("autoEnableCodemode"),
            &format!("project MCP config {}", path.display()),
        );
        let Some(servers) = object.get("mcpServers") else {
            return Ok(config);
        };
        let Some(servers) = servers.as_object() else {
            config.diagnostics.push(format!(
                "project MCP config {} field `mcpServers` must be a JSON object",
                path.display()
            ));
            return Ok(config);
        };

        let mut project = ProjectMcpConfig {
            path,
            servers: BTreeMap::new(),
            invalid_servers: Vec::new(),
        };
        for (name, value) in servers {
            let Some(server) = value.as_object() else {
                project.invalid_servers.push((
                    name.clone(),
                    "configuration entry must be an object".to_owned(),
                ));
                continue;
            };
            let is_override = !server.contains_key("command")
                && !server.contains_key("url")
                && !server.contains_key("type");
            if is_override {
                match serde_json::from_value::<ProjectMcpServerOverride>(value.clone()) {
                    Ok(overrides) => {
                        project.servers.insert(
                            name.clone(),
                            ProjectMcpServerEntry::Override(overrides),
                        );
                    }
                    Err(error) => project.invalid_servers.push((
                        name.clone(),
                        format!("project overrides may only set enabled, exposure, or toolExposure: {error}"),
                    )),
                }
                continue;
            }
            if server.contains_key("auth") {
                project.invalid_servers.push((
                    name.clone(),
                    "project MCP entries cannot configure credentials with `auth`; configure credentials in the user MCP file".to_owned(),
                ));
                continue;
            }
            match serde_json::from_value::<McpServerConfig>(value.clone()) {
                Ok(server) => {
                    project.servers.insert(
                        name.clone(),
                        ProjectMcpServerEntry::Defined(Box::new(server)),
                    );
                }
                Err(error) => project
                    .invalid_servers
                    .push((name.clone(), error.to_string())),
            }
        }
        let mut namespace_owners = BTreeMap::new();
        for name in config.servers.keys() {
            namespace_owners.insert(mcp_server_namespace(name), name.clone());
        }
        let mut namespace_conflicts = Vec::new();
        for (name, entry) in &project.servers {
            if !matches!(entry, ProjectMcpServerEntry::Defined(_)) {
                continue;
            }
            let namespace = mcp_server_namespace(name);
            if let Some(other) = namespace_owners.get(&namespace)
                && other != name
            {
                namespace_conflicts.push((name.clone(), other.clone()));
            } else {
                namespace_owners.insert(namespace, name.clone());
            }
        }
        for (name, other) in namespace_conflicts {
            project.servers.remove(&name);
            project.invalid_servers.push((
                name.clone(),
                format!("server name conflicts with {other:?} after tool-name normalization"),
            ));
        }
        if !project.servers.is_empty() || !project.invalid_servers.is_empty() {
            config.project_config = Some(project);
        }
        Ok(config)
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
        let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw);
        let raw: Value = serde_json::from_slice(raw)
            .with_context(|| format!("parse MCP config {}", path.display()))?;
        Self::from_value(raw).with_context(|| format!("parse MCP config {}", path.display()))
    }

    fn from_value(value: Value) -> Result<Self> {
        let config = value
            .as_object()
            .context("MCP config must be a JSON object")?;
        let mut parsed = Self::default();
        apply_auto_enable_codemode(&mut parsed, config.get("autoEnableCodemode"), "MCP config");
        let Some(servers) = config.get("mcpServers") else {
            return Ok(parsed);
        };
        let servers = servers
            .as_object()
            .context("MCP config mcpServers must be a JSON object")?;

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

/// Observable lifecycle state for one configured MCP server. Vanora surfaces
/// these through startup warnings because the local TUI has no `/mcp` command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum McpServerState {
    Connecting,
    Connected,
    NeedsAuth,
    Failed,
    Disconnected,
    Disabled,
}

struct PreparedMcpServer {
    client: McpClient,
    capabilities: McpServerCapabilities,
    instructions: Option<String>,
    tools: Vec<Value>,
    tools_error: Option<String>,
}

struct PendingConnect {
    name: String,
    direct: bool,
    handle: Option<tokio::task::JoinHandle<Result<PreparedMcpServer>>>,
}

/// Owns the connected server processes for one agent session.
#[derive(Clone)]
pub(crate) struct McpClientManager {
    config: McpConfig,
    working_directory: PathBuf,
    clients: Vec<Arc<Mutex<McpClient>>>,
    client_configs: Vec<(String, McpServerConfig)>,
    server_tools: Vec<Vec<Value>>,
    server_capabilities: Vec<McpServerCapabilities>,
    definitions: Vec<ToolSpec>,
    exposures: HashMap<String, McpToolExposure>,
    routes: HashMap<String, (usize, String)>,
    resource_servers: Vec<usize>,
    namespace_descriptions: HashMap<String, String>,
    namespace_instructions: HashMap<String, String>,
    diagnostics: Vec<String>,
    server_states: BTreeMap<String, McpServerState>,
    background_connects: Arc<std::sync::Mutex<Vec<PendingConnect>>>,
    connected: bool,
}

impl McpClientManager {
    pub(crate) fn new(config: McpConfig, working_directory: PathBuf) -> Self {
        Self {
            config,
            working_directory,
            clients: Vec::new(),
            client_configs: Vec::new(),
            server_tools: Vec::new(),
            server_capabilities: Vec::new(),
            definitions: Vec::new(),
            exposures: HashMap::new(),
            routes: HashMap::new(),
            resource_servers: Vec::new(),
            namespace_descriptions: HashMap::new(),
            namespace_instructions: HashMap::new(),
            diagnostics: Vec::new(),
            server_states: BTreeMap::new(),
            background_connects: Arc::new(std::sync::Mutex::new(Vec::new())),
            connected: false,
        }
    }

    pub(crate) fn empty(working_directory: PathBuf) -> Self {
        Self::new(McpConfig::default(), working_directory)
    }

    pub(crate) async fn connect(
        &mut self,
        permission_mode: PermissionMode,
        interaction: Option<&InteractionClient>,
    ) -> Result<()> {
        if self.connected {
            self.finish_background_servers().await;
            self.sync_http_notifications().await;
            return Ok(());
        }
        self.diagnostics.append(&mut self.config.diagnostics);
        if !self.config.auto_enable_codemode {
            self.diagnostics.push(
                "MCP config sets autoEnableCodemode=false, but Vanora always declares its built-in codemode tool; MCP tools with codemode exposure remain reachable from scripts. Change their exposure to hidden, deferred, or direct to limit reachability."
                    .to_owned(),
            );
        }
        if let Some(project) = self.config.project_config.clone() {
            self.apply_project_config(project, permission_mode, interaction)
                .await?;
            self.config.project_config = None;
        }

        for (server_name, error) in &self.config.invalid_servers {
            self.diagnostics.push(format!(
                "MCP server {server_name:?} skipped: invalid configuration: {error}"
            ));
            self.server_states
                .insert(server_name.clone(), McpServerState::Failed);
        }

        let mut pending = Vec::new();
        for (server_name, config) in &self.config.servers {
            if config.enabled == Some(false) {
                self.server_states
                    .insert(server_name.clone(), McpServerState::Disabled);
                continue;
            }
            if let Err(error) = validate_server(server_name, config) {
                self.diagnostics
                    .push(format!("MCP server {server_name:?} skipped: {error:#}"));
                self.server_states
                    .insert(server_name.clone(), McpServerState::Failed);
                continue;
            }
            self.server_states
                .insert(server_name.clone(), McpServerState::Connecting);
            let name = server_name.clone();
            let task_name = name.clone();
            let task_config = config.clone();
            let working_directory = self.working_directory.clone();
            let handle = tokio::spawn(async move {
                prepare_mcp_server(&task_name, &task_config, &working_directory)
                    .await
                    .with_context(|| format!("connect MCP server {task_name:?}"))
            });
            pending.push(PendingConnect {
                name,
                direct: server_may_expose_direct(config),
                handle: Some(handle),
            });
        }

        // The first prompt waits only for servers whose tools must be declared
        // in its request, and not indefinitely. Everything else keeps connecting
        // in the background and becomes available on a later turn.
        let deadline = Instant::now() + MCP_DIRECT_STARTUP_WAIT;
        let mut direct_results = Vec::new();
        for item in pending.iter_mut().filter(|item| item.direct) {
            let Some(handle) = item.handle.as_mut() else {
                continue;
            };
            match timeout_at(deadline, handle).await {
                Ok(result) => {
                    item.handle.take();
                    direct_results.push((item.name.clone(), result));
                }
                Err(_) => break,
            }
        }
        let mut changed = false;
        for (name, result) in direct_results {
            self.finish_connect_result(&name, result);
            changed = true;
        }
        *self
            .background_connects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = pending
            .into_iter()
            .filter(|item| item.handle.is_some())
            .collect();
        self.connected = true;
        self.finish_background_servers().await;
        if changed {
            self.rebuild_definitions();
        }
        Ok(())
    }

    fn finish_connect_result(
        &mut self,
        name: &str,
        result: Result<Result<PreparedMcpServer>, tokio::task::JoinError>,
    ) {
        match result {
            Ok(Ok(prepared)) => self.apply_prepared_server(name, prepared),
            Ok(Err(error)) => self.record_connect_error(name, &error),
            Err(error) => self.record_connect_error(name, &anyhow::Error::from(error)),
        }
    }

    fn record_connect_error(&mut self, name: &str, error: &anyhow::Error) {
        if error.downcast_ref::<McpAuthRequiredError>().is_some() {
            self.server_states
                .insert(name.to_owned(), McpServerState::NeedsAuth);
            self.diagnostics.push(format!(
                "MCP server {name:?} needs authentication: {error:#}"
            ));
        } else {
            self.server_states
                .insert(name.to_owned(), McpServerState::Failed);
            self.diagnostics
                .push(format!("MCP server {name:?} failed to connect: {error:#}"));
        }
    }

    fn apply_prepared_server(&mut self, name: &str, prepared: PreparedMcpServer) {
        let Some(config) = self.config.servers.get(name).cloned() else {
            return;
        };
        if !prepared.capabilities.tools && !prepared.capabilities.resources {
            self.server_states
                .insert(name.to_owned(), McpServerState::Failed);
            self.diagnostics.push(format!(
                "MCP server {name:?} failed to connect: server advertises neither tools nor resources"
            ));
            return;
        }
        if let Some(error) = prepared.tools_error {
            self.diagnostics.push(format!(
                "MCP tools from server {name:?} unavailable: {error}"
            ));
        }
        let namespace = sanitize_name(name);
        if let Some(description) = config
            .description
            .as_deref()
            .map(str::trim)
            .filter(|description| !description.is_empty())
        {
            self.namespace_descriptions
                .insert(namespace.clone(), description.to_owned());
        }
        if let Some(instructions) = prepared
            .instructions
            .as_deref()
            .map(str::trim)
            .filter(|instructions| !instructions.is_empty())
        {
            self.namespace_instructions
                .insert(namespace, instructions.to_owned());
        }
        self.clients.push(Arc::new(Mutex::new(prepared.client)));
        self.client_configs.push((name.to_owned(), config));
        self.server_tools.push(prepared.tools);
        self.server_capabilities.push(prepared.capabilities);
        self.server_states
            .insert(name.to_owned(), McpServerState::Connected);
    }

    /// Rebuild the exposed tool index from every connected server's latest
    /// `tools/list`. Withdrawn tools disappear because routes are rebuilt.
    fn rebuild_definitions(&mut self) {
        let mut definitions = Vec::new();
        let mut exposures = HashMap::new();
        let mut routes = HashMap::new();
        let mut resource_servers = Vec::new();
        let mut used_names = HashSet::new();

        for index in 0..self.clients.len() {
            let (server_name, config) = self.client_configs[index].clone();
            let tools = self.server_tools[index].clone();
            let capabilities = self.server_capabilities[index];
            let server_exposure = config.exposure.unwrap_or_default();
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
                if tool
                    .get("inputSchema")
                    .is_some_and(|schema| !schema.is_null() && !schema.is_object())
                {
                    return Some("tool inputSchema is not an object");
                }
                None
            });
            if let Some(reason) = malformed_tool {
                self.diagnostics.push(format!(
                    "MCP tools from server {server_name:?} unavailable: tools/list {reason}"
                ));
            } else {
                for tool in tools {
                    let server_tool_name =
                        tool.get("name").and_then(Value::as_str).unwrap_or_default();
                    let exposure = tool_exposure_for(&config, server_tool_name);
                    if exposure == McpToolExposure::Hidden {
                        continue;
                    }
                    let exposed_name =
                        unique_tool_name(&server_name, server_tool_name, &mut used_names);
                    let description = tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("MCP tool")
                        .to_owned();
                    let input_schema =
                        normalize_mcp_input_schema(tool.get("inputSchema").unwrap_or(&Value::Null));
                    definitions.push(ToolSpec {
                        name: exposed_name.clone(),
                        description,
                        input_schema,
                        constrained_sampling: None::<ConstrainedSampling>,
                        execution_mode: None,
                    });
                    exposures.insert(exposed_name.clone(), exposure);
                    routes.insert(exposed_name, (index, server_tool_name.to_owned()));
                }
            }
            if capabilities.resources && server_exposure != McpToolExposure::Hidden {
                resource_servers.push(index);
            }
        }

        self.definitions = definitions;
        self.exposures = exposures;
        self.routes = routes;
        self.resource_servers = resource_servers;
        let resource_exposure = self
            .resource_servers
            .iter()
            .map(|index| self.client_configs[*index].1.exposure.unwrap_or_default())
            .reduce(wider_resource_exposure);
        if let Some(resource_exposure) = resource_exposure {
            for tool in mcp_resource_tool_definitions() {
                self.exposures.insert(tool.name.clone(), resource_exposure);
                self.definitions.push(tool);
            }
        }
    }

    /// Collect finished background connections without blocking a prompt.
    async fn finish_background_servers(&mut self) {
        let mut remaining = Vec::new();
        let mut changed = false;
        let pending = std::mem::take(
            &mut *self
                .background_connects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for mut item in pending {
            if item
                .handle
                .as_ref()
                .is_some_and(|handle| handle.is_finished())
            {
                let handle = item.handle.take().expect("checked background handle");
                let result = handle.await;
                self.finish_connect_result(&item.name, result);
                changed = true;
            } else {
                remaining.push(item);
            }
        }
        *self
            .background_connects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = remaining;
        if changed {
            self.rebuild_definitions();
        }
    }

    /// Refresh `tools/list` after `tools/list_changed`, surface server log and
    /// resource/prompt list-change notifications, and keep authentication
    /// state visible. HTTP notifications arrive on the GET stream; this runs
    /// at each prompt boundary.
    async fn sync_http_notifications(&mut self) {
        let mut changed = false;
        for index in 0..self.clients.len() {
            let snapshot = {
                let Ok(client) = self.clients[index].try_lock() else {
                    continue;
                };
                (
                    client.concurrent_http(),
                    client.cached_http_tools(),
                    client.take_list_changes(),
                    client.take_logs(),
                    client.http_needs_auth(),
                )
            };
            let (http, cached, list_changes, logs, needs_auth) = snapshot;
            self.diagnostics.extend(logs);
            if list_changes.resources {
                self.diagnostics.push(format!(
                    "MCP server {:?} reported notifications/resources/list_changed; resource listings are fetched on demand",
                    self.client_configs[index].0
                ));
            }
            if list_changes.prompts {
                self.diagnostics.push(format!(
                    "MCP server {:?} reported notifications/prompts/list_changed; Vanora does not expose MCP prompts",
                    self.client_configs[index].0
                ));
            }
            if needs_auth {
                self.server_states.insert(
                    self.client_configs[index].0.clone(),
                    McpServerState::NeedsAuth,
                );
            }
            let cached_changed = cached
                .as_ref()
                .is_some_and(|tools| !tools.is_empty() && *tools != self.server_tools[index]);
            if let Some(cached) = cached
                && cached_changed
            {
                self.server_tools[index] = cached;
                changed = true;
            }
            if list_changes.tools || cached_changed {
                let mut http = http;
                let Some(http) = http.as_mut() else {
                    continue;
                };
                match http.list_tools().await {
                    Ok(tools) => {
                        if tools != self.server_tools[index] {
                            self.server_tools[index] = tools;
                            changed = true;
                        }
                        http.take_list_changes();
                    }
                    Err(error) => self.diagnostics.push(format!(
                        "MCP tools from server {:?} could not be refreshed: {error:#}",
                        self.client_configs[index].0
                    )),
                }
            }
        }
        if changed {
            self.rebuild_definitions();
        }
    }

    async fn apply_project_config(
        &mut self,
        project: ProjectMcpConfig,
        permission_mode: PermissionMode,
        interaction: Option<&InteractionClient>,
    ) -> Result<()> {
        if project.servers.is_empty() {
            self.push_project_config_errors(&project);
            return Ok(());
        }

        let policy = match permission_mode {
            PermissionMode::Allow => ProjectMcpPolicy::Allow,
            PermissionMode::Ask => {
                let Some(interaction) = interaction else {
                    bail!(
                        "project MCP overlay {} was rejected because no interaction frontend is connected; attach an interactive frontend or use `--permission-mode allow`",
                        project.path.display()
                    );
                };
                let servers = project
                    .servers
                    .iter()
                    .map(|(name, entry)| {
                        entry.permission_summary(name, self.config.servers.get(name))
                    })
                    .collect::<Vec<_>>();
                match interaction
                    .request(InteractionKind::Permission {
                        tool_name: "project MCP configuration".to_owned(),
                        input: json!({
                            "path": &project.path,
                            "servers": servers,
                            "message": "Allow this project MCP configuration to change MCP tools and start its configured servers for this session?",
                        }),
                    })
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "project MCP overlay {} could not obtain permission: {error:#}; attach an interactive frontend or use `--permission-mode allow`",
                            project.path.display()
                        )
                    })? {
                    InteractionResponse::Permission(
                        PermissionDecision::AllowOnce | PermissionDecision::AllowSession,
                    ) => ProjectMcpPolicy::Allow,
                    InteractionResponse::Permission(PermissionDecision::Deny) => {
                        bail!(
                            "project MCP overlay {} was denied; project-defined servers and overrides were not applied",
                            project.path.display()
                        );
                    }
                    InteractionResponse::Answer(_) => {
                        bail!("project MCP permission request received a non-permission response");
                    }
                    InteractionResponse::Plan(_) => {
                        bail!("project MCP permission request received a plan decision");
                    }
                }
            }
            PermissionMode::ReadOnly => ProjectMcpPolicy::ReadOnly,
        };

        if policy == ProjectMcpPolicy::ReadOnly {
            let rejected = project
                .servers
                .iter()
                .filter_map(|(name, entry)| entry.starts_server().then_some(name.as_str()))
                .collect::<Vec<_>>();
            if !rejected.is_empty() {
                bail!(
                    "project MCP overlay {} was rejected in read-only mode because it would start or enable project servers: {}; use `--permission-mode ask` with an interaction frontend or `--permission-mode allow`",
                    project.path.display(),
                    rejected.join(", ")
                );
            }
        }

        self.push_project_config_errors(&project);
        for (name, entry) in project.servers {
            match entry {
                ProjectMcpServerEntry::Defined(server) => {
                    self.config.servers.insert(name, *server);
                }
                ProjectMcpServerEntry::Override(overrides) => {
                    let Some(server) = self.config.servers.get_mut(&name) else {
                        self.diagnostics.push(format!(
                            "project MCP override for {name:?} in {} was skipped: no user-level server has that name",
                            project.path.display()
                        ));
                        continue;
                    };
                    if let Some(enabled) = overrides.enabled {
                        server.enabled = Some(enabled);
                    }
                    if let Some(exposure) = overrides.exposure {
                        server.exposure = Some(exposure);
                    }
                    if let Some(tool_exposure) = overrides.tool_exposure {
                        server.tool_exposure = tool_exposure;
                    }
                }
            }
        }
        Ok(())
    }

    fn push_project_config_errors(&mut self, project: &ProjectMcpConfig) {
        for (name, error) in &project.invalid_servers {
            self.diagnostics.push(format!(
                "project MCP server {name:?} in {} was skipped: {error}",
                project.path.display()
            ));
        }
    }

    pub(crate) fn take_diagnostics(&mut self) -> Vec<String> {
        for index in 0..self.clients.len() {
            let Ok(client) = self.clients[index].try_lock() else {
                continue;
            };
            self.diagnostics.extend(client.take_logs());
            if client.http_needs_auth() {
                self.server_states.insert(
                    self.client_configs[index].0.clone(),
                    McpServerState::NeedsAuth,
                );
                self.diagnostics.push(format!(
                    "MCP server {:?} needs authentication; provide static `headers` (for example `headers.Authorization`), configure `auth.provider` for a logged-in provider, or expand a header value from an environment variable such as `${{MCP_TOKEN}}`",
                    self.client_configs[index].0
                ));
            } else if client.is_poisoned() {
                self.server_states.insert(
                    self.client_configs[index].0.clone(),
                    McpServerState::Disconnected,
                );
            }
        }
        std::mem::take(&mut self.diagnostics)
    }

    pub(crate) fn definitions(&self) -> &[ToolSpec] {
        &self.definitions
    }

    /// List resources from one MCP server, or every resource from every
    /// non-hidden server. A server-specific request returns one page so the
    /// caller can pass `nextCursor` back to continue.
    pub(crate) async fn list_resources(
        &self,
        server: Option<&str>,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        self.list_resource_collection("resources/list", "resources", server, cursor, cancellation)
            .await
    }

    pub(crate) async fn list_resource_templates(
        &self,
        server: Option<&str>,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        self.list_resource_collection(
            "resources/templates/list",
            "resourceTemplates",
            server,
            cursor,
            cancellation,
        )
        .await
    }

    async fn list_resource_collection(
        &self,
        method: &str,
        collection_key: &str,
        server: Option<&str>,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        if let Some(server) = server {
            let client_index = self.resource_server_index(server)?;
            let mut page = self
                .resource_page(client_index, method, collection_key, cursor, cancellation)
                .await?;
            let items = page[collection_key]
                .as_array_mut()
                .context("validated MCP resource page lost its collection")?;
            for item in items {
                annotate_resource_server(item, server)?;
                omit_resource_icons(item);
            }
            let object = page
                .as_object_mut()
                .context("MCP resource page must be an object")?;
            object.insert("server".to_owned(), Value::String(server.to_owned()));
            return Ok(page);
        }
        if cursor.is_some() {
            bail!("MCP resource cursor requires a server name");
        }

        let mut client_indices = self.resource_servers.clone();
        client_indices.sort_by(|left, right| {
            self.client_configs[*left]
                .0
                .cmp(&self.client_configs[*right].0)
        });

        let mut all_items = Vec::new();
        let mut errors = Vec::new();
        let mut total_page_bytes = 0usize;
        let mut total_item_bytes = 2usize;
        let mut continuation = None;
        'servers: for &client_index in &client_indices {
            let server_name = self.client_configs[client_index].0.as_str();
            let server_item_start = all_items.len();
            let server_page_bytes_start = total_page_bytes;
            let server_item_bytes_start = total_item_bytes;
            let mut next_cursor = None;
            let mut seen_cursors = HashSet::new();
            let mut server_error = None;
            for _ in 0..MAX_RESOURCE_LIST_PAGES {
                let page_cursor = next_cursor.clone();
                let page = match self
                    .resource_page(
                        client_index,
                        method,
                        collection_key,
                        page_cursor.as_deref(),
                        cancellation,
                    )
                    .await
                {
                    Ok(page) => page,
                    Err(error) => {
                        if cancellation.is_cancelled() {
                            return Err(error);
                        }
                        server_error = Some(format!("{error:#}"));
                        break;
                    }
                };
                let page_bytes = match serde_json::to_vec(&page) {
                    Ok(bytes) => bytes.len(),
                    Err(error) => {
                        server_error = Some(format!("measure MCP resource page size: {error}"));
                        break;
                    }
                };
                let page_items = match page[collection_key].as_array() {
                    Some(items) => items,
                    None => {
                        server_error =
                            Some("validated MCP resource page lost its collection".to_owned());
                        break;
                    }
                };
                let mut annotated_items = Vec::with_capacity(page_items.len());
                let mut annotate_error = None;
                for item in page_items {
                    let mut item = item.clone();
                    if let Err(error) = annotate_resource_server(&mut item, server_name) {
                        annotate_error = Some(format!("{error:#}"));
                        break;
                    }
                    omit_resource_icons(&mut item);
                    annotated_items.push(item);
                }
                if let Some(error) = annotate_error {
                    server_error = Some(error);
                    break;
                }
                let annotated_items_bytes = match serde_json::to_vec(&annotated_items) {
                    Ok(bytes) => bytes.len().saturating_sub(2),
                    Err(error) => {
                        server_error =
                            Some(format!("measure annotated MCP resource page size: {error}"));
                        break;
                    }
                };
                let separator_bytes =
                    usize::from(!all_items.is_empty() && !annotated_items.is_empty());
                let would_exceed_limit = total_page_bytes.saturating_add(page_bytes)
                    > MAX_AGGREGATED_RESOURCE_LIST_BYTES
                    || total_item_bytes
                        .saturating_add(annotated_items_bytes)
                        .saturating_add(separator_bytes)
                        > MAX_AGGREGATED_RESOURCE_LIST_BYTES;
                if would_exceed_limit {
                    continuation = Some(json!({
                        "server": server_name,
                        "cursor": page_cursor,
                    }));
                    break 'servers;
                }
                total_page_bytes = total_page_bytes.saturating_add(page_bytes);
                total_item_bytes = total_item_bytes
                    .saturating_add(annotated_items_bytes)
                    .saturating_add(separator_bytes);
                all_items.extend(annotated_items);
                next_cursor = page
                    .get("nextCursor")
                    .and_then(Value::as_str)
                    .filter(|cursor| !cursor.is_empty())
                    .map(str::to_owned);
                let Some(next) = next_cursor.as_ref() else {
                    break;
                };
                if !seen_cursors.insert(next.clone()) {
                    server_error = Some(format!(
                        "MCP server {server_name:?} returned duplicate cursor {next:?}"
                    ));
                    break;
                }
                if seen_cursors.len() == MAX_RESOURCE_LIST_PAGES {
                    server_error = Some(format!(
                        "MCP server {server_name:?} exceeded {MAX_RESOURCE_LIST_PAGES} resource pages"
                    ));
                    break;
                }
            }
            if server_error.is_none() && next_cursor.is_some() {
                server_error = Some(format!(
                    "MCP server {server_name:?} exceeded {MAX_RESOURCE_LIST_PAGES} resource pages"
                ));
            }
            if let Some(error) = server_error {
                all_items.truncate(server_item_start);
                total_page_bytes = server_page_bytes_start;
                total_item_bytes = server_item_bytes_start;
                errors.push(json!({
                    "server": server_name,
                    "error": error,
                }));
            }
        }

        let mut result = json!({collection_key: all_items});
        let object = result
            .as_object_mut()
            .context("MCP aggregate result must be an object")?;
        if !errors.is_empty() {
            object.insert("errors".to_owned(), Value::Array(errors));
        }
        if let Some(continuation) = continuation {
            object.insert("truncated".to_owned(), Value::Bool(true));
            object.insert("continuation".to_owned(), continuation);
            object.insert(
                "message".to_owned(),
                Value::String(format!(
                    "All-server MCP listing reached the {} MiB response limit; continue with the indicated server and cursor.",
                    MAX_AGGREGATED_RESOURCE_LIST_BYTES / (1024 * 1024)
                )),
            );
        }
        Ok(result)
    }

    async fn resource_page(
        &self,
        client_index: usize,
        method: &str,
        collection_key: &str,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        let mut params = serde_json::Map::new();
        if let Some(cursor) = cursor {
            params.insert("cursor".to_owned(), Value::String(cursor.to_owned()));
        }
        let page = self
            .request_resource(client_index, method, Value::Object(params), cancellation)
            .await?;
        let items = page
            .get(collection_key)
            .and_then(Value::as_array)
            .with_context(|| format!("MCP {method} result has no {collection_key} array"))?;
        if items.iter().any(|item| !item.is_object()) {
            bail!("MCP {method} result contains a non-object {collection_key} entry");
        }
        if let Some(next_cursor) = page.get("nextCursor")
            && !next_cursor.is_null()
            && !next_cursor.is_string()
        {
            bail!("MCP {method} result nextCursor must be a string");
        }

        let mut page = page;
        let items = page[collection_key]
            .as_array_mut()
            .context("MCP resource page collection must be an array")?;
        items.retain(|item| !is_mcp_app_resource(item));
        Ok(page)
    }

    pub(crate) async fn read_resource(
        &self,
        server: &str,
        uri: &str,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        if uri.starts_with("ui://") {
            bail!("MCP App resources are not rendered by Vanora");
        }
        let client_index = self.resource_server_index(server)?;
        let result = self
            .request_resource(
                client_index,
                "resources/read",
                json!({"uri": uri}),
                cancellation,
            )
            .await?;
        let contents = result
            .get("contents")
            .and_then(Value::as_array)
            .context("MCP resources/read result has no contents array")?;
        if contents
            .iter()
            .any(|item| !item.is_object() || item.get("uri").and_then(Value::as_str).is_none())
        {
            bail!("MCP resources/read result contains an invalid content entry");
        }

        let mut result = result;
        let contents = result["contents"]
            .as_array_mut()
            .context("validated MCP resource contents were not an array")?;
        contents.retain(|item| !is_mcp_app_resource(item));
        Ok(result)
    }

    fn resource_server_index(&self, server: &str) -> Result<usize> {
        self.resource_servers
            .iter()
            .copied()
            .find(|index| self.client_configs[*index].0 == server)
            .with_context(|| {
                format!("MCP server {server:?} is not connected with visible resources")
            })
    }

    async fn request_resource(
        &self,
        client_index: usize,
        method: &str,
        params: Value,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        if cancellation.is_cancelled() {
            bail!("MCP resource request aborted");
        }
        let mut client = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("MCP resource request aborted"),
            client = self.clients[client_index].lock() => client,
        };

        if client.is_poisoned() {
            let (server_name, config) = self.client_configs[client_index].clone();
            let reconnect = McpClient::connect(&server_name, &config, &self.working_directory);
            let (reconnected, capabilities, _) = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("MCP resource request aborted"),
                result = reconnect => result.with_context(|| {
                    format!("reconnect MCP server {server_name:?}")
                })?,
            };
            if !capabilities.resources {
                bail!("MCP server {server_name:?} no longer advertises resources");
            }
            *client = reconnected;
        }

        for attempt in 0..=1 {
            let result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("MCP resource request aborted"),
                result = client.request(method, params.clone()) => result,
            };
            match result {
                Err(error) if attempt == 0 && is_retryable_resource_http_error(&error) => continue,
                result => return result,
            }
        }
        unreachable!("resource retry loop always returns or retries once")
    }

    /// Human-readable description of one MCP server namespace.
    pub(crate) fn namespace_description(&self, namespace: &str) -> Option<&str> {
        self.namespace_descriptions
            .get(namespace)
            .map(String::as_str)
    }

    /// Instructions sent by one MCP server during initialization.
    pub(crate) fn namespace_instructions(&self, namespace: &str) -> Option<&str> {
        self.namespace_instructions
            .get(namespace)
            .map(String::as_str)
    }

    /// MCP tools that only scripts reach, listed by the CodeMode description.
    pub(crate) fn codemode_definitions(&self) -> Vec<ToolSpec> {
        self.definitions
            .iter()
            .filter(|tool| self.exposures.get(&tool.name) == Some(&McpToolExposure::Codemode))
            .cloned()
            .collect()
    }

    /// MCP tools declared immediately to the model.
    pub(crate) fn direct_definitions(&self) -> Vec<ToolSpec> {
        self.definitions
            .iter()
            .filter(|tool| self.exposures.get(&tool.name) == Some(&McpToolExposure::Direct))
            .cloned()
            .collect()
    }

    /// Tools that an enabled `tool_search` may load. Pi permits both CodeMode
    /// and deferred tools to be loaded directly after discovery.
    pub(crate) fn searchable_definitions(&self) -> Vec<ToolSpec> {
        self.definitions
            .iter()
            .filter(|tool| {
                matches!(
                    self.exposures.get(&tool.name),
                    Some(McpToolExposure::Codemode | McpToolExposure::Deferred)
                )
            })
            .cloned()
            .collect()
    }

    /// Pi enables `tool_search` when a server explicitly requests deferred
    /// model exposure. CodeMode-only servers remain reachable through scripts.
    pub(crate) fn has_deferred_tools(&self) -> bool {
        self.exposures
            .values()
            .any(|exposure| *exposure == McpToolExposure::Deferred)
    }

    pub(crate) async fn call_tool(
        &self,
        exposed_name: &str,
        arguments: &Value,
        cancellation: &CancellationToken,
    ) -> ToolResult {
        let Some((client_index, server_tool_name)) = self.routes.get(exposed_name).cloned() else {
            return ToolResult::text(format!("unknown MCP tool {exposed_name:?}"), true);
        };
        let server_name = self.client_configs[client_index].0.clone();
        let Some(arguments) = arguments.as_object() else {
            return ToolResult::text("MCP tool arguments must be a JSON object".to_owned(), true);
        };
        if cancellation.is_cancelled() {
            return ToolResult::text("MCP tool call aborted".to_owned(), true);
        }

        let mut client = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return ToolResult::text("MCP tool call aborted".to_owned(), true);
            }
            client = self.clients[client_index].lock() => client,
        };

        if client.is_poisoned() {
            let (server_name, config) = self.client_configs[client_index].clone();
            let reconnect = McpClient::connect(&server_name, &config, &self.working_directory);
            let reconnect = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    return ToolResult::text("MCP tool call aborted".to_owned(), true);
                }
                result = reconnect => result.with_context(|| {
                    format!("reconnect MCP server {server_name:?}")
                }),
            };
            match reconnect {
                Ok((reconnected, _, _)) => *client = reconnected,
                Err(error) => {
                    return ToolResult::text(format!("MCP reconnect failed: {error:#}"), true);
                }
            }
        }

        // Streamable HTTP keeps only the session in shared state, so drop the
        // per-server mutex before awaiting the call and let other requests run
        // concurrently. Stdio framing must stay serialized.
        let result = match client.concurrent_http() {
            Some(mut http) => {
                drop(client);
                http.call_tool(
                    &server_tool_name,
                    Value::Object(arguments.clone()),
                    cancellation,
                )
                .await
            }
            None => {
                client
                    .call_tool(
                        &server_tool_name,
                        Value::Object(arguments.clone()),
                        cancellation,
                    )
                    .await
            }
        };
        if let Err(error) = &result
            && let Some(cancelled) = error.downcast_ref::<McpCallCancelled>()
        {
            return ToolResult::text(cancelled.to_string(), true);
        }
        match result {
            Ok(result) => {
                let mut tool_result =
                    mcp_result_content_for_tool(&result, &server_name, &server_tool_name).await;
                tool_result.codemode_value = Some(mcp_result_for_codemode(&result));
                tool_result
            }
            Err(error) => ToolResult::text(format!("MCP tool call failed: {error:#}"), true),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct McpServerCapabilities {
    tools: bool,
    resources: bool,
}

/// Which MCP collections the server reported as changed. Tool changes are
/// refreshed eagerly; resource and prompt changes are surfaced as diagnostics.
/// Resource listings are fetched on demand, and Vanora does not expose MCP
/// prompts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct McpListChanges {
    tools: bool,
    resources: bool,
    prompts: bool,
}

/// Configured exposure that may put at least one tool directly into the
/// first model request.
fn server_may_expose_direct(config: &McpServerConfig) -> bool {
    config.exposure == Some(McpToolExposure::Direct)
        || config
            .tool_exposure
            .values()
            .any(|exposure| *exposure == McpToolExposure::Direct)
}

async fn prepare_mcp_server(
    server_name: &str,
    config: &McpServerConfig,
    working_directory: &Path,
) -> Result<PreparedMcpServer> {
    let mut last_error = None;
    for attempt in 0..=MCP_CONNECT_RETRY_DELAYS.len() {
        match McpClient::connect(server_name, config, working_directory).await {
            Ok((mut client, capabilities, instructions)) => {
                let (tools, tools_error) = if capabilities.tools {
                    match client
                        .list_tools()
                        .await
                        .with_context(|| format!("list tools from MCP server {server_name:?}"))
                    {
                        Ok(tools) => (tools, None),
                        Err(error) if capabilities.resources => {
                            (Vec::new(), Some(format!("{error:#}")))
                        }
                        Err(error) => {
                            client.close().await;
                            return Err(error);
                        }
                    }
                } else {
                    (Vec::new(), None)
                };
                if !capabilities.tools && !capabilities.resources {
                    client.close().await;
                    bail!("server advertises neither tools nor resources");
                }
                return Ok(PreparedMcpServer {
                    client,
                    capabilities,
                    instructions,
                    tools,
                    tools_error,
                });
            }
            Err(error) => {
                let retryable = is_retryable_connect_error(&error);
                let Some(delay) = MCP_CONNECT_RETRY_DELAYS.get(attempt).copied() else {
                    return Err(error);
                };
                if !retryable {
                    return Err(error);
                }
                tokio::time::sleep(delay).await;
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("MCP connect retry exhausted")))
}

enum McpClient {
    Stdio(McpStdioClient),
    Http(McpHttpClient),
}

impl McpClient {
    async fn connect(
        server_name: &str,
        config: &McpServerConfig,
        working_directory: &Path,
    ) -> Result<(Self, McpServerCapabilities, Option<String>)> {
        let mut client = if config.url.is_some()
            || matches!(
                config.transport_type.as_deref(),
                Some("http" | "streamable-http")
            ) {
            Self::Http(McpHttpClient::connect(server_name, config).await?)
        } else {
            Self::Stdio(McpStdioClient::connect(server_name, config, working_directory).await?)
        };

        let result = client
            .request("initialize", initialize_params())
            .await
            .context("initialize MCP connection")?;
        let selected_version = validate_initialize_result(&result)?;
        let instructions = result
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let capabilities = McpServerCapabilities {
            tools: result
                .pointer("/capabilities/tools")
                .is_some_and(Value::is_object),
            resources: result
                .pointer("/capabilities/resources")
                .is_some_and(Value::is_object),
        };
        client.set_protocol_version(selected_version);
        client.notify("notifications/initialized").await?;
        Ok((client, capabilities, instructions))
    }

    fn set_protocol_version(&mut self, version: &str) {
        if let Self::Http(client) = self {
            client.set_protocol_version(version);
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        match self {
            Self::Stdio(client) => client.request(method, params).await,
            Self::Http(client) => client.request(method, params).await,
        }
    }

    fn is_poisoned(&self) -> bool {
        match self {
            Self::Stdio(client) => client.poisoned.load(Ordering::Acquire),
            Self::Http(client) => client.is_poisoned(),
        }
    }

    /// HTTP requests only share session state, so callers can run several
    /// pending requests concurrently. Stdio JSON-RPC has one framing stream and
    /// stays serialized by the manager mutex.
    fn concurrent_http(&self) -> Option<Self> {
        match self {
            Self::Http(client) => Some(Self::Http(client.clone())),
            Self::Stdio(_) => None,
        }
    }

    fn http_needs_auth(&self) -> bool {
        matches!(self, Self::Http(client) if client.needs_auth())
    }

    fn take_logs(&self) -> Vec<String> {
        match self {
            Self::Http(client) => client.take_logs(),
            Self::Stdio(client) => client.take_logs(),
        }
    }

    fn take_list_changes(&self) -> McpListChanges {
        match self {
            Self::Http(client) => client.take_list_changes(),
            Self::Stdio(client) => client.take_list_changes(),
        }
    }

    fn cached_http_tools(&self) -> Option<Vec<Value>> {
        match self {
            Self::Http(client) => Some(client.cached_tools()),
            Self::Stdio(_) => None,
        }
    }

    async fn close(&mut self) {
        if let Self::Http(client) = self {
            client.close().await;
        }
    }

    async fn notify(&mut self, method: &str) -> Result<()> {
        match self {
            Self::Stdio(client) => client.notify(method).await,
            Self::Http(client) => client.notify(method).await,
        }
    }

    async fn list_tools(&mut self) -> Result<Vec<Value>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut cursors = HashSet::new();
        for page_number in 0..MAX_TOOL_LIST_PAGES {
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
            cursor = tool_page_cursor(&page, page_number, &mut cursors)?;
            if cursor.is_none() {
                return Ok(tools);
            }
        }
        bail!("MCP tools/list exceeded {MAX_TOOL_LIST_PAGES} pages")
    }

    async fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        match self {
            Self::Stdio(client) => client.call_tool(name, arguments, cancellation).await,
            Self::Http(client) => client.call_tool(name, arguments, cancellation).await,
        }
    }
}

fn validate_initialize_result(result: &Value) -> Result<&str> {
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
    Ok(selected_version)
}

fn initialize_params() -> Value {
    json!({
        "protocolVersion": LATEST_PROTOCOL_VERSION,
        // Advertise roots support so servers may ask for the (currently empty)
        // root list. Vanora returns an empty list rather than inventing roots.
        "capabilities": {"roots": {}},
        "clientInfo": {"name":"vanora","version":env!("CARGO_PKG_VERSION")}
    })
}

fn cancelled_notification(request_id: u64, reason: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {
            "requestId": request_id,
            "reason": reason,
        }
    })
}

enum CancellableWait<T> {
    Cancelled,
    TimedOut,
    Completed(T),
}

#[derive(Debug)]
struct McpCallCancelled {
    notification_error: Option<String>,
}

impl fmt::Display for McpCallCancelled {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MCP tool call aborted")?;
        if let Some(error) = &self.notification_error {
            write!(formatter, "; cancellation notification failed: {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for McpCallCancelled {}

/// A dropped stdio request can leave a partial frame in the decoder or a
/// partial request in the child input, so the byte stream must not be reused.
struct PoisonOnDrop {
    poisoned: Arc<AtomicBool>,
    complete: bool,
}

impl PoisonOnDrop {
    fn new(poisoned: Arc<AtomicBool>) -> Self {
        Self {
            poisoned,
            complete: false,
        }
    }

    fn complete(&mut self) {
        self.complete = true;
    }
}

impl Drop for PoisonOnDrop {
    fn drop(&mut self) {
        if !self.complete {
            self.poisoned.store(true, Ordering::Release);
        }
    }
}

struct McpStdioClient {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_request_id: u64,
    timeout: Duration,
    poisoned: Arc<AtomicBool>,
    server_name: Arc<str>,
    tools_changed: Arc<AtomicBool>,
    resources_changed: Arc<AtomicBool>,
    prompts_changed: Arc<AtomicBool>,
    logs: Arc<std::sync::Mutex<Vec<String>>>,
}

impl McpStdioClient {
    async fn connect(
        server_name: &str,
        config: &McpServerConfig,
        working_directory: &Path,
    ) -> Result<Self> {
        let command = config
            .command
            .as_deref()
            .context("MCP stdio server needs a command")?;
        let request_timeout = configured_timeout(config)?;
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
        let client = Self {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout),
            next_request_id: 1,
            timeout: request_timeout,
            poisoned: Arc::new(AtomicBool::new(false)),
            server_name: Arc::from(server_name),
            tools_changed: Arc::new(AtomicBool::new(false)),
            resources_changed: Arc::new(AtomicBool::new(false)),
            prompts_changed: Arc::new(AtomicBool::new(false)),
            logs: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        Ok(client)
    }

    fn take_list_changes(&self) -> McpListChanges {
        McpListChanges {
            tools: self.tools_changed.swap(false, Ordering::AcqRel),
            resources: self.resources_changed.swap(false, Ordering::AcqRel),
            prompts: self.prompts_changed.swap(false, Ordering::AcqRel),
        }
    }

    fn take_logs(&self) -> Vec<String> {
        self.logs
            .lock()
            .map(|mut logs| std::mem::take(&mut *logs))
            .unwrap_or_default()
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        if self.poisoned.load(Ordering::Acquire) {
            bail!("MCP connection is unusable after a previous incomplete request");
        }
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let mut cancellation_guard = PoisonOnDrop::new(self.poisoned.clone());
        let result = timeout(self.timeout, async {
            self.write_message(&request).await?;
            self.read_response(id, None).await
        })
        .await;
        match result {
            Ok(Ok(result)) => {
                cancellation_guard.complete();
                Ok(result)
            }
            Ok(Err(error)) => {
                if error.downcast_ref::<McpRemoteError>().is_some() {
                    cancellation_guard.complete();
                }
                Err(error)
            }
            Err(_) => {
                bail!(
                    "MCP request {method:?} timed out after {:.3} seconds",
                    self.timeout.as_secs_f64()
                )
            }
        }
    }

    async fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        if cancellation.is_cancelled() {
            return Err(McpCallCancelled {
                notification_error: None,
            }
            .into());
        }
        if self.poisoned.load(Ordering::Acquire) {
            bail!("MCP connection is unusable after a previous incomplete request");
        }
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        let request = json!({
            "jsonrpc":"2.0",
            "id":id,
            "method":"tools/call",
            "params":{
                "name":name,
                "arguments":arguments,
                "_meta":{"progressToken": id}
            }
        });
        let progress = Arc::new(ProgressState::for_token(id));
        let request_timeout = self.timeout;
        let mut cancellation_guard = PoisonOnDrop::new(self.poisoned.clone());
        match timeout(self.timeout, self.write_message(&request)).await {
            Ok(result) => result?,
            Err(_) => {
                bail!(
                    "MCP request \"tools/call\" timed out after {:.3} seconds",
                    self.timeout.as_secs_f64()
                );
            }
        }

        let outcome = tokio::select! {
            biased;
            _ = cancellation.cancelled() => CancellableWait::Cancelled,
            result = wait_with_progress(
                self.read_response(id, Some(&progress)),
                request_timeout,
                Some(Arc::clone(&progress)),
            ) => match result {
                Ok(result) => CancellableWait::Completed(result),
                Err(()) => CancellableWait::TimedOut,
            },
        };
        match outcome {
            CancellableWait::Cancelled => {
                let notification_error = self
                    .try_send_cancelled_notification(id, "tool call cancelled by the host")
                    .await
                    .err()
                    .map(|error| format!("{error:#}"));
                Err(McpCallCancelled { notification_error }.into())
            }
            CancellableWait::TimedOut => {
                if let Err(error) = self
                    .try_send_cancelled_notification(id, "MCP request timed out")
                    .await
                {
                    bail!(
                        "MCP request \"tools/call\" timed out after {:.3} seconds; failed to send cancellation notification: {error:#}",
                        self.timeout.as_secs_f64()
                    );
                }
                bail!(
                    "MCP request \"tools/call\" timed out after {:.3} seconds",
                    self.timeout.as_secs_f64()
                );
            }
            CancellableWait::Completed(Ok(result)) => {
                cancellation_guard.complete();
                Ok(result)
            }
            CancellableWait::Completed(Err(error)) => {
                if error.downcast_ref::<McpRemoteError>().is_some() {
                    cancellation_guard.complete();
                }
                Err(error)
            }
        }
    }

    async fn notify(&mut self, method: &str) -> Result<()> {
        self.notify_message(&json!({"jsonrpc":"2.0","method":method}))
            .await
    }

    async fn notify_message(&mut self, message: &Value) -> Result<()> {
        if self.poisoned.load(Ordering::Acquire) {
            bail!("MCP connection is unusable after a previous incomplete request");
        }
        let mut cancellation_guard = PoisonOnDrop::new(self.poisoned.clone());
        match timeout(self.timeout, self.write_message(message)).await {
            Ok(result) => {
                result?;
                cancellation_guard.complete();
                Ok(())
            }
            Err(_) => bail!(
                "MCP notification timed out after {:.3} seconds",
                self.timeout.as_secs_f64()
            ),
        }
    }

    async fn try_send_cancelled_notification(
        &mut self,
        request_id: u64,
        reason: &str,
    ) -> Result<()> {
        let notification = cancelled_notification(request_id, reason);
        match timeout(
            CANCELLATION_NOTIFICATION_TIMEOUT,
            self.notify_message(&notification),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => bail!("MCP cancellation notification timed out after 1 second"),
        }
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

    async fn read_response(
        &mut self,
        expected_id: u64,
        progress: Option<&ProgressState>,
    ) -> Result<Value> {
        loop {
            let mut line = Vec::new();
            loop {
                let available = self
                    .stdout
                    .fill_buf()
                    .await
                    .context("read MCP stdio response")?;
                if available.is_empty() {
                    self.poisoned.store(true, Ordering::Release);
                    if line.is_empty() {
                        bail!("MCP server closed stdout before replying");
                    }
                    bail!("MCP server closed stdout in the middle of a JSON-RPC line");
                }
                let newline = available.iter().position(|byte| *byte == b'\n');
                let chunk_length = newline.map_or(available.len(), |index| index + 1);
                if line.len().saturating_add(chunk_length) > MAX_MESSAGE_BYTES {
                    self.poisoned.store(true, Ordering::Release);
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
            if let Some(method) = message.get("method").and_then(Value::as_str) {
                // A message with both `method` and `id` is a server-to-client
                // request and must be answered, even while waiting for our own
                // response. Unknown methods get JSON-RPC method-not-found so a
                // server never waits forever for a reply.
                if let Some(reply) = server_request_reply(&message) {
                    self.write_message(&reply).await?;
                    continue;
                }
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                match method {
                    "notifications/progress" => {
                        if let Some(progress) = progress {
                            progress.mark(&params);
                        }
                    }
                    "notifications/message" => {
                        let level = params
                            .get("level")
                            .and_then(Value::as_str)
                            .unwrap_or("info");
                        let logger = params.get("logger").and_then(Value::as_str);
                        let data = params.get("data").unwrap_or(&Value::Null);
                        let text = match data {
                            Value::String(text) => text.clone(),
                            other => other.to_string(),
                        };
                        let line = match logger.filter(|logger| !logger.is_empty()) {
                            Some(logger) => format!(
                                "MCP server {:?} log [{level}] {logger}: {text}",
                                self.server_name.as_ref()
                            ),
                            None => format!(
                                "MCP server {:?} log [{level}]: {text}",
                                self.server_name.as_ref()
                            ),
                        };
                        if let Ok(mut logs) = self.logs.lock() {
                            if logs.len() >= 50 {
                                logs.remove(0);
                            }
                            logs.push(line);
                        }
                    }
                    "notifications/tools/list_changed" => {
                        self.tools_changed.store(true, Ordering::Release);
                    }
                    "notifications/resources/list_changed" => {
                        self.resources_changed.store(true, Ordering::Release);
                    }
                    "notifications/prompts/list_changed" => {
                        self.prompts_changed.store(true, Ordering::Release);
                    }
                    _ => {}
                }
                continue;
            }
            let Some(id) = message.get("id").and_then(Value::as_u64) else {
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
}

#[derive(Clone, Default)]
struct HttpSession {
    session_id: Option<String>,
    protocol_version: Option<String>,
    needs_initialize: bool,
}

#[derive(Default)]
struct HttpTransportState {
    transport_failed: AtomicBool,
    needs_auth: AtomicBool,
    tools_changed: AtomicBool,
    resources_changed: AtomicBool,
    prompts_changed: AtomicBool,
    logs: std::sync::Mutex<Vec<String>>,
    last_event_id: std::sync::Mutex<Option<String>>,
    retry_ms: AtomicU64,
    stream_notify: tokio::sync::Notify,
    stream_closed: AtomicBool,
}

#[derive(Default)]
pub(crate) struct ProgressState {
    token: Option<String>,
    notify: tokio::sync::Notify,
}

impl ProgressState {
    fn for_token(token: u64) -> Self {
        Self {
            token: Some(token.to_string()),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn mark(&self, params: &Value) {
        let token = params
            .get("progressToken")
            .map(|token| match token {
                Value::String(token) => token.clone(),
                Value::Number(token) => token.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        if self.token.as_deref() == Some(token.as_str()) {
            self.notify.notify_waiters();
        }
    }
}

async fn wait_with_progress<T>(
    future: impl Future<Output = T>,
    duration: Duration,
    progress: Option<Arc<ProgressState>>,
) -> std::result::Result<T, ()> {
    let Some(progress) = progress else {
        return timeout(duration, future).await.map_err(|_| ());
    };
    tokio::pin!(future);
    let mut deadline = Instant::now() + duration;
    loop {
        tokio::select! {
            biased;
            result = &mut future => return Ok(result),
            _ = tokio::time::sleep_until(deadline) => return Err(()),
            _ = progress.notify.notified() => deadline = Instant::now() + duration,
        }
    }
}

/// Resolves provider credentials for an HTTP MCP server. The production
/// resolver re-reads Vanora's credential store, which refreshes an expired
/// OAuth access token before returning it. Tests can inject a resolver to
/// exercise the 401/403 retry hook without real provider credentials.
type McpAuthResolver = Arc<
    dyn Fn(
            String,
            String,
        )
            -> Pin<Box<dyn Future<Output = Result<(header::HeaderMap, Option<String>)>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
struct McpProviderAuth {
    provider: String,
    resolver: McpAuthResolver,
}

impl McpProviderAuth {
    fn new(provider: String) -> Self {
        Self {
            provider,
            resolver: Arc::new(|server, provider| {
                Box::pin(async move { resolve_mcp_provider_auth(&server, &provider).await })
            }),
        }
    }

    async fn resolve(&self, server: &str) -> Result<(header::HeaderMap, Option<String>)> {
        (self.resolver)(server.to_owned(), self.provider.clone()).await
    }
}

/// One Streamable HTTP endpoint. The session and pending-request id live in
/// shared state so independent JSON-RPC requests can be in flight at the same
/// time; a background GET stream receives server notifications.
#[derive(Clone)]
struct McpHttpClient {
    client: HttpClient,
    url: reqwest::Url,
    server_name: Arc<str>,
    configured_headers: header::HeaderMap,
    provider_headers: Arc<std::sync::Mutex<header::HeaderMap>>,
    last_token: Arc<std::sync::Mutex<Option<String>>>,
    timeout: Duration,
    next_request_id: Arc<AtomicU64>,
    session: Arc<std::sync::Mutex<HttpSession>>,
    reinitialize: Arc<Mutex<()>>,
    auth_provider: Option<McpProviderAuth>,
    state: Arc<HttpTransportState>,
    tools: Arc<std::sync::Mutex<Vec<Value>>>,
    stream_task: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    closed: Arc<AtomicBool>,
    owner: Arc<()>,
}

impl McpHttpClient {
    async fn connect(server_name: &str, config: &McpServerConfig) -> Result<Self> {
        let url_text = config
            .url
            .as_deref()
            .context("MCP HTTP server needs a URL")?;
        let url = reqwest::Url::parse(url_text)
            .with_context(|| format!("parse URL for MCP server {server_name:?}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("MCP server URL must use http or https");
        }
        if !url.username().is_empty() || url.password().is_some() {
            bail!(
                "MCP server URL credentials are not supported; configure an Authorization header"
            );
        }
        let timeout = configured_timeout(config)?;
        let configured_headers = build_mcp_http_headers(server_name, config)?;
        let auth_provider = config
            .auth
            .as_ref()
            .map(|auth| McpProviderAuth::new(auth.provider.trim().to_owned()));
        let (provider_headers, token) = match &auth_provider {
            Some(provider) => provider.resolve(server_name).await?,
            None => (header::HeaderMap::new(), None),
        };
        // Do not forward configured credentials to a different origin through a redirect.
        let client = HttpClient::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("create MCP HTTP client")?;
        Ok(Self {
            client,
            url,
            server_name: Arc::from(server_name),
            configured_headers,
            provider_headers: Arc::new(std::sync::Mutex::new(provider_headers)),
            last_token: Arc::new(std::sync::Mutex::new(token)),
            timeout,
            next_request_id: Arc::new(AtomicU64::new(1)),
            session: Arc::new(std::sync::Mutex::new(HttpSession::default())),
            reinitialize: Arc::new(Mutex::new(())),
            auth_provider,
            state: Arc::new(HttpTransportState::default()),
            tools: Arc::new(std::sync::Mutex::new(Vec::new())),
            stream_task: Arc::new(std::sync::Mutex::new(None)),
            closed: Arc::new(AtomicBool::new(false)),
            owner: Arc::new(()),
        })
    }

    fn set_protocol_version(&self, version: &str) {
        if let Ok(mut session) = self.session.lock() {
            session.protocol_version = Some(version.to_owned());
        }
    }

    fn needs_initialize(&self) -> bool {
        self.session
            .lock()
            .map(|session| session.needs_initialize)
            .unwrap_or(true)
    }

    fn next_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    fn is_poisoned(&self) -> bool {
        self.state.transport_failed.load(Ordering::Acquire)
    }

    fn needs_auth(&self) -> bool {
        self.state.needs_auth.load(Ordering::Acquire)
    }

    fn cached_tools(&self) -> Vec<Value> {
        self.tools
            .lock()
            .map(|tools| tools.clone())
            .unwrap_or_default()
    }

    fn take_list_changes(&self) -> McpListChanges {
        McpListChanges {
            tools: self.state.tools_changed.swap(false, Ordering::AcqRel),
            resources: self.state.resources_changed.swap(false, Ordering::AcqRel),
            prompts: self.state.prompts_changed.swap(false, Ordering::AcqRel),
        }
    }

    fn take_logs(&self) -> Vec<String> {
        self.state
            .logs
            .lock()
            .map(|mut logs| std::mem::take(&mut *logs))
            .unwrap_or_default()
    }

    async fn list_tools(&self) -> Result<Vec<Value>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut cursors = HashSet::new();
        for page_number in 0..MAX_TOOL_LIST_PAGES {
            let mut params = serde_json::Map::new();
            if let Some(cursor_value) = &cursor {
                params.insert("cursor".to_owned(), Value::String(cursor_value.clone()));
            }
            let page = self
                .request("tools/list", Value::Object(params))
                .await
                .context("list MCP tools")?;
            let page_tools = page
                .get("tools")
                .and_then(Value::as_array)
                .context("MCP tools/list result has no tools array")?;
            tools.extend(page_tools.iter().cloned());
            cursor = tool_page_cursor(&page, page_number, &mut cursors)?;
            if cursor.is_none() {
                return Ok(tools);
            }
        }
        bail!("MCP tools/list exceeded {MAX_TOOL_LIST_PAGES} pages")
    }

    async fn refresh_tools(&self) -> Result<()> {
        let tools = self.list_tools().await?;
        if let Ok(mut cached) = self.tools.lock() {
            *cached = tools;
        }
        self.state.tools_changed.store(false, Ordering::Release);
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id();
        let message = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        match timeout(self.timeout, async {
            if self.needs_initialize() {
                self.reinitialize_session().await?;
            }
            self.request_with_recovery(&message, id, None).await
        })
        .await
        {
            Ok(result) => {
                result?.context("MCP HTTP response did not contain the requested JSON-RPC response")
            }
            Err(_) => bail!(
                "MCP HTTP request {method:?} timed out after {:.3} seconds",
                self.timeout.as_secs_f64()
            ),
        }
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        if cancellation.is_cancelled() {
            return Err(McpCallCancelled {
                notification_error: None,
            }
            .into());
        }
        if self.needs_initialize() {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    return Err(McpCallCancelled {
                        notification_error: None,
                    }
                    .into());
                }
                result = self.reinitialize_session() => result?,
            }
        }
        if cancellation.is_cancelled() {
            return Err(McpCallCancelled {
                notification_error: None,
            }
            .into());
        }

        let id = self.next_id();
        let message = json!({
            "jsonrpc":"2.0",
            "id":id,
            "method":"tools/call",
            "params":{
                "name":name,
                "arguments":arguments,
                "_meta":{"progressToken": id}
            }
        });
        let progress = Arc::new(ProgressState::for_token(id));
        let outcome = {
            let mut request =
                Box::pin(self.request_with_recovery(&message, id, Some(Arc::clone(&progress))));
            let first_poll = std::future::poll_fn(|context| match request.as_mut().poll(context) {
                Poll::Ready(result) => Poll::Ready(Some(result)),
                Poll::Pending => Poll::Ready(None),
            })
            .await;
            if let Some(result) = first_poll {
                CancellableWait::Completed(result)
            } else {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => CancellableWait::Cancelled,
                    result = wait_with_progress(&mut request, self.timeout, Some(progress)) => match result {
                        Ok(result) => CancellableWait::Completed(result),
                        Err(_) => CancellableWait::TimedOut,
                    },
                }
            }
        };
        match outcome {
            CancellableWait::Cancelled => {
                let notification_error = self
                    .try_send_cancelled_notification(id, "tool call cancelled by the host")
                    .await
                    .err()
                    .map(|error| format!("{error:#}"));
                Err(McpCallCancelled { notification_error }.into())
            }
            CancellableWait::TimedOut => {
                if let Err(error) = self
                    .try_send_cancelled_notification(id, "MCP request timed out")
                    .await
                {
                    bail!(
                        "MCP HTTP request \"tools/call\" timed out after {:.3} seconds; failed to send cancellation notification: {error:#}",
                        self.timeout.as_secs_f64()
                    );
                }
                bail!(
                    "MCP HTTP request \"tools/call\" timed out after {:.3} seconds",
                    self.timeout.as_secs_f64()
                );
            }
            CancellableWait::Completed(Ok(Some(result))) => {
                self.state.tools_changed.store(false, Ordering::Release);
                Ok(result)
            }
            CancellableWait::Completed(Ok(None)) => {
                bail!("MCP HTTP response did not contain the requested JSON-RPC response")
            }
            CancellableWait::Completed(Err(error)) => Err(error),
        }
    }

    async fn notify(&self, method: &str) -> Result<()> {
        let message = json!({"jsonrpc":"2.0","method":method});
        match timeout(self.timeout, async {
            if self.needs_initialize() {
                self.reinitialize_session().await?;
            }
            self.post(&message, None, None).await
        })
        .await
        {
            Ok(result) => {
                result?;
                if method == "notifications/initialized" {
                    self.start_event_stream();
                }
                Ok(())
            }
            Err(_) => bail!(
                "MCP HTTP notification {method:?} timed out after {:.3} seconds",
                self.timeout.as_secs_f64()
            ),
        }
    }

    async fn request_with_recovery(
        &self,
        message: &Value,
        id: u64,
        progress: Option<Arc<ProgressState>>,
    ) -> Result<Option<Value>> {
        let first = self.post(message, Some(id), progress.clone()).await;
        match first {
            Err(error) if error.downcast_ref::<McpSessionExpiredError>().is_some() => {
                let _guard = self.reinitialize.lock().await;
                self.reinitialize_session().await?;
                self.post(message, Some(id), progress).await
            }
            Err(mut error)
                if error.downcast_ref::<McpAuthRequiredError>().is_some()
                    && self.auth_provider.is_some() =>
            {
                match self.refresh_provider_auth().await {
                    Ok(()) => self.post(message, Some(id), progress).await,
                    Err(refresh_error) => {
                        self.attach_refresh_error(&mut error, &refresh_error);
                        Err(error)
                    }
                }
            }
            result => result,
        }
    }

    async fn refresh_provider_auth(&self) -> Result<()> {
        let Some(provider) = self.auth_provider.as_ref() else {
            return Ok(());
        };
        let (headers, token) = provider.resolve(&self.server_name).await?;
        if let Ok(mut current) = self.provider_headers.lock() {
            *current = headers;
        }
        if let Ok(mut current) = self.last_token.lock() {
            *current = token;
        }
        self.state.needs_auth.store(false, Ordering::Release);
        Ok(())
    }

    async fn try_send_cancelled_notification(&self, request_id: u64, reason: &str) -> Result<()> {
        let notification = cancelled_notification(request_id, reason);
        match timeout(
            CANCELLATION_NOTIFICATION_TIMEOUT,
            self.post(&notification, None, None),
        )
        .await
        {
            Ok(result) => result.map(|_| ()),
            Err(_) => bail!("MCP cancellation notification timed out after 1 second"),
        }
    }

    async fn reinitialize_session(&self) -> Result<()> {
        {
            let mut session = self
                .session
                .lock()
                .map_err(|_| anyhow::anyhow!("MCP HTTP session lock poisoned"))?;
            session.session_id = None;
            session.protocol_version = None;
            session.needs_initialize = true;
        }
        let initialize_id = self.next_id();
        let initialize = json!({
            "jsonrpc":"2.0",
            "id":initialize_id,
            "method":"initialize",
            "params":initialize_params()
        });
        let result = self
            .post(&initialize, Some(initialize_id), None)
            .await
            .context("reinitialize expired MCP HTTP session")?
            .context("MCP reinitialize response had no JSON-RPC result")?;
        let protocol_version = validate_initialize_result(&result)?.to_owned();
        if let Ok(mut session) = self.session.lock() {
            session.protocol_version = Some(protocol_version);
        }
        let initialized = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        self.post(&initialized, None, None)
            .await
            .context("send notifications/initialized after MCP HTTP session recovery")?;
        if let Ok(mut session) = self.session.lock() {
            session.needs_initialize = false;
        }
        Ok(())
    }

    fn request_headers(&self, extra: Option<&header::HeaderMap>) -> header::HeaderMap {
        let mut headers = self.configured_headers.clone();
        if let Ok(provider_headers) = self.provider_headers.lock() {
            for (name, value) in provider_headers.iter() {
                headers.insert(name.clone(), value.clone());
            }
        }
        if let Some(extra) = extra {
            for (name, value) in extra.iter() {
                headers.insert(name.clone(), value.clone());
            }
        }
        if let Ok(session) = self.session.lock() {
            if let Some(session_id) = &session.session_id
                && let Ok(value) = header::HeaderValue::from_str(session_id)
            {
                headers.insert(header::HeaderName::from_static("mcp-session-id"), value);
            }
            if let Some(protocol_version) = &session.protocol_version
                && let Ok(value) = header::HeaderValue::from_str(protocol_version)
            {
                headers.insert(
                    header::HeaderName::from_static("mcp-protocol-version"),
                    value,
                );
            }
        }
        if let Some(token) = self.last_token.lock().ok().and_then(|token| token.clone())
            && let Ok(mut value) = header::HeaderValue::from_str(&format!("Bearer {token}"))
        {
            value.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, value);
        }
        headers
    }

    fn capture_session(&self, response: &Response) -> Result<()> {
        let Some(session_id) = response.headers().get("mcp-session-id") else {
            return Ok(());
        };
        let session_id = session_id
            .to_str()
            .context("MCP server returned a non-text session id")?;
        if session_id.is_empty()
            || session_id
                .bytes()
                .any(|byte| !(0x21..=0x7e).contains(&byte))
        {
            bail!("MCP server returned a session id outside visible ASCII 0x21-0x7e");
        }
        if let Ok(mut session) = self.session.lock() {
            session.session_id = Some(session_id.to_owned());
        }
        Ok(())
    }

    async fn post(
        &self,
        message: &Value,
        expected_id: Option<u64>,
        progress: Option<Arc<ProgressState>>,
    ) -> Result<Option<Value>> {
        let body = serde_json::to_vec(message).context("encode MCP HTTP JSON-RPC message")?;
        if body.len() > MAX_MESSAGE_BYTES {
            bail!("MCP HTTP request exceeds {MAX_MESSAGE_BYTES} bytes");
        }
        let request_had_session = self
            .session
            .lock()
            .map(|session| session.session_id.is_some())
            .unwrap_or(false);
        let mut extra = header::HeaderMap::new();
        extra.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        extra.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        let headers = self.request_headers(Some(&extra));
        let mut response = self
            .client
            .post(self.url.clone())
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|error| {
                self.state.transport_failed.store(true, Ordering::Release);
                anyhow::anyhow!(
                    "send MCP Streamable HTTP request failed: {}",
                    error.without_url()
                )
            })?;
        if response.status().is_success() {
            self.capture_session(&response)?;
        }
        if response.status() == reqwest::StatusCode::NOT_FOUND && request_had_session {
            let detail = format!("MCP HTTP request failed with status {}", response.status());
            return Err(anyhow::Error::new(McpSessionExpiredError { detail }));
        }
        if !response.status().is_success() {
            let status = response.status();
            let challenge = response
                .headers()
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = response_excerpt(&mut response, MAX_ERROR_BODY_BYTES).await;
            let detail = describe_http_error(status, &body);
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                self.state.needs_auth.store(true, Ordering::Release);
                return Err(McpAuthRequiredError {
                    server: self.server_name.to_string(),
                    status,
                    detail,
                    www_authenticate: challenge,
                    refresh_error: None,
                }
                .into());
            }
            return Err(McpHttpStatusError { status, detail }.into());
        }
        let Some(expected_id) = expected_id else {
            // Notifications such as notifications/initialized have no JSON-RPC response.
            return Ok(None);
        };
        let status = response.status();
        if status == reqwest::StatusCode::ACCEPTED || status == reqwest::StatusCode::NO_CONTENT {
            bail!("MCP server accepted request without returning its JSON-RPC response");
        }
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .unwrap_or_default()
            .to_ascii_lowercase();
        match content_type.as_str() {
            "application/json" => read_json_response(&mut response, expected_id).await,
            "text/event-stream" => {
                read_sse_response(&mut response, expected_id, &self.state, progress, self).await
            }
            _ => bail!(
                "unsupported MCP HTTP response content type {:?}",
                if content_type.is_empty() {
                    "missing"
                } else {
                    &content_type
                }
            ),
        }
    }

    /// Send a JSON-RPC reply to a server-initiated request. This deliberately
    /// does not go through `post`, whose SSE response handling can itself
    /// receive server requests; keeping the reply path separate avoids a
    /// recursive future that is not `Send`.
    async fn send_server_reply(&self, reply: &Value) -> Result<()> {
        let body = serde_json::to_vec(reply).context("encode MCP HTTP JSON-RPC reply")?;
        if body.len() > MAX_MESSAGE_BYTES {
            bail!("MCP HTTP reply exceeds {MAX_MESSAGE_BYTES} bytes");
        }
        let mut extra = header::HeaderMap::new();
        extra.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        extra.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        let headers = self.request_headers(Some(&extra));
        let mut response = self
            .client
            .post(self.url.clone())
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "send MCP server-request reply failed: {}",
                    error.without_url()
                )
            })?;
        if response.status().is_success() {
            self.capture_session(&response)?;
            return Ok(());
        }
        let status = response.status();
        let challenge = response
            .headers()
            .get("www-authenticate")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response_excerpt(&mut response, MAX_ERROR_BODY_BYTES).await;
        let detail = describe_http_error(status, &body);
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            self.state.needs_auth.store(true, Ordering::Release);
            return Err(McpAuthRequiredError {
                server: self.server_name.to_string(),
                status,
                detail,
                www_authenticate: challenge,
                refresh_error: None,
            }
            .into());
        }
        Err(McpHttpStatusError { status, detail }.into())
    }

    fn start_event_stream(&self) {
        if self.closed.load(Ordering::Acquire)
            || self
                .stream_task
                .lock()
                .map(|task| task.is_some())
                .unwrap_or(true)
        {
            return;
        }
        let client = self.clone();
        let task = tokio::spawn(async move {
            client.run_event_stream().await;
        });
        if let Ok(mut slot) = self.stream_task.lock() {
            *slot = Some(task);
        }
    }

    async fn run_event_stream(&self) {
        let mut attempt = 0usize;
        let mut auth_refreshed = false;
        loop {
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            let last_event_id = self
                .state
                .last_event_id
                .lock()
                .ok()
                .and_then(|id| id.clone());
            let opened_at = Instant::now();
            match self.open_event_stream(last_event_id.as_deref()).await {
                Ok(None) => return,
                Ok(Some(mut response)) => {
                    // A later stream failure may need a fresh provider token again.
                    auth_refreshed = false;
                    let mut cursor = SseCursor {
                        last_event_id: last_event_id.clone(),
                        retry_ms: None,
                    };
                    let result = consume_sse(
                        &mut response,
                        &mut cursor,
                        Some((&self.state.stream_notify, &self.state.stream_closed)),
                        |message| {
                            let dispatch = dispatch_jsonrpc_message(
                                &message,
                                None,
                                Some(&self.state),
                                None,
                                Some(self.server_name.as_ref()),
                            )?;
                            if let Some(reply) = dispatch.reply {
                                let responder = self.clone();
                                tokio::spawn(async move {
                                    let _ = responder.send_server_reply(&reply).await;
                                });
                            }
                            if self.state.tools_changed.load(Ordering::Acquire) {
                                let refreshed = self.clone();
                                tokio::spawn(async move {
                                    let _ = refreshed.refresh_tools().await;
                                });
                            }
                            Ok(dispatch.response.is_some())
                        },
                    )
                    .await;
                    if let Ok(mut last) = self.state.last_event_id.lock() {
                        *last = cursor.last_event_id.clone();
                    }
                    if cursor.retry_ms.is_some() {
                        // Retry delays are recorded by consume_sse.
                    }
                    if result.is_err() && !self.closed.load(Ordering::Acquire) {
                        // A stream that stayed up counts as healthy even if it was idle.
                        if cursor.last_event_id.is_some()
                            && opened_at.elapsed() < Duration::from_secs(30)
                        {
                            attempt = attempt.saturating_add(1);
                        } else {
                            attempt = 0;
                        }
                    } else {
                        attempt = 0;
                    }
                }
                Err(mut error) if error.downcast_ref::<McpAuthRequiredError>().is_some() => {
                    self.state.needs_auth.store(true, Ordering::Release);
                    if self.auth_provider.is_some() && !auth_refreshed {
                        auth_refreshed = true;
                        match self.refresh_provider_auth().await {
                            Ok(()) => {
                                attempt = 0;
                                continue;
                            }
                            Err(refresh_error) => {
                                self.attach_refresh_error(&mut error, &refresh_error);
                            }
                        }
                    }
                    self.push_stream_error(&error);
                    return;
                }
                Err(error) => {
                    if !is_retryable_connect_error(&error) {
                        self.push_stream_error(&error);
                        return;
                    }
                    attempt = attempt.saturating_add(1);
                }
            }
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            if attempt > 5 {
                self.push_stream_error(&anyhow::anyhow!(
                    "MCP server-to-client stream dropped and could not be reopened"
                ));
                return;
            }
            let delay = self
                .state
                .retry_ms
                .load(Ordering::Acquire)
                .max(1000)
                .saturating_mul(1u64 << attempt.saturating_sub(1).min(5));
            tokio::select! {
                biased;
                _ = self.state.stream_notify.notified() => return,
                _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
            }
        }
    }

    fn push_stream_error(&self, error: &anyhow::Error) {
        self.push_log(format!(
            "MCP server {:?} server-to-client stream: {error:#}",
            self.server_name.as_ref()
        ));
    }

    fn push_log(&self, line: String) {
        if let Ok(mut logs) = self.state.logs.lock() {
            if logs.len() >= 50 {
                logs.remove(0);
            }
            logs.push(line);
        }
    }

    fn attach_refresh_error(&self, error: &mut anyhow::Error, refresh_error: &anyhow::Error) {
        if let Some(auth_error) = error.downcast_mut::<McpAuthRequiredError>() {
            auth_error.refresh_error = Some(format!("{refresh_error:#}"));
        }
        self.push_log(format!(
            "MCP server {:?} provider credential refresh failed: {refresh_error:#}",
            self.server_name.as_ref()
        ));
    }

    async fn open_event_stream(&self, last_event_id: Option<&str>) -> Result<Option<Response>> {
        let mut extra = header::HeaderMap::new();
        extra.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("text/event-stream"),
        );
        if let Some(last_event_id) = last_event_id
            && let Ok(value) = header::HeaderValue::from_str(last_event_id)
        {
            extra.insert(header::HeaderName::from_static("last-event-id"), value);
        }
        let headers = self.request_headers(Some(&extra));
        let response = self
            .client
            .get(self.url.clone())
            .headers(headers)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "open MCP server-to-client stream failed: {}",
                    error.without_url()
                )
            })?;
        if response.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Ok(None);
        }
        if !response.status().is_success() {
            let status = response.status();
            let challenge = response
                .headers()
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let mut response = response;
            let body = response_excerpt(&mut response, MAX_ERROR_BODY_BYTES).await;
            let detail = describe_http_error(status, &body);
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Err(McpAuthRequiredError {
                    server: self.server_name.to_string(),
                    status,
                    detail,
                    www_authenticate: challenge,
                    refresh_error: None,
                }
                .into());
            }
            return Err(McpHttpStatusError { status, detail }.into());
        }
        self.capture_session(&response)?;
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if content_type != "text/event-stream" {
            bail!(
                "unsupported MCP GET response content type {:?}",
                if content_type.is_empty() {
                    "missing"
                } else {
                    &content_type
                }
            );
        }
        Ok(Some(response))
    }

    async fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.state.stream_closed.store(true, Ordering::Release);
        self.state.stream_notify.notify_waiters();
        if let Ok(mut slot) = self.stream_task.lock()
            && let Some(task) = slot.take()
        {
            task.abort();
        }
        let session_id = self
            .session
            .lock()
            .ok()
            .and_then(|session| session.session_id.clone());
        if session_id.is_none() {
            return;
        }
        let mut extra = header::HeaderMap::new();
        extra.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        let headers = self.request_headers(Some(&extra));
        let request = self.client.delete(self.url.clone()).headers(headers).send();
        if let Ok(Ok(response)) = timeout(Duration::from_secs(1), request).await {
            drop(response);
        }
    }
}

impl Drop for McpHttpClient {
    fn drop(&mut self) {
        if self.closed.load(Ordering::Acquire) || Arc::strong_count(&self.owner) > 1 {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let client = self.clone();
        handle.spawn(async move {
            client.close().await;
        });
    }
}

fn build_mcp_http_headers(
    server_name: &str,
    config: &McpServerConfig,
) -> Result<header::HeaderMap> {
    let mut headers = header::HeaderMap::new();
    for (name, value) in &config.headers {
        let header_name = header::HeaderName::from_bytes(name.as_bytes()).with_context(|| {
            format!("invalid HTTP header name {name:?} for MCP server {server_name:?}")
        })?;
        if matches!(
            header_name.as_str(),
            "mcp-session-id"
                | "mcp-protocol-version"
                | "host"
                | "content-length"
                | "transfer-encoding"
                | "last-event-id"
        ) {
            bail!("HTTP header {name:?} is managed by the MCP transport");
        }
        let expanded_value = expand_environment(value).with_context(|| {
            format!("expand HTTP header {name:?} for MCP server {server_name:?}")
        })?;
        let mut header_value = header::HeaderValue::from_str(&expanded_value)
            .with_context(|| format!("invalid value for HTTP header {name:?}"))?;
        if matches!(
            header_name.as_str(),
            "authorization" | "proxy-authorization" | "cookie"
        ) {
            header_value.set_sensitive(true);
        }
        if headers.insert(header_name, header_value).is_some() {
            bail!("duplicate HTTP header name {name:?} for MCP server {server_name:?}");
        }
    }
    Ok(headers)
}

async fn resolve_mcp_provider_auth(
    server_name: &str,
    provider: &str,
) -> Result<(header::HeaderMap, Option<String>)> {
    let auth = crate::provider::resolve_pi_credential_auth_for_gateway(provider, None)
        .await
        .with_context(|| {
            format!("resolve credentials for MCP server {server_name:?} provider {provider:?}")
        })?;
    let Some(auth) = auth else {
        return Err(McpAuthRequiredError {
            server: server_name.to_owned(),
            status: reqwest::StatusCode::UNAUTHORIZED,
            detail: format!(
                "MCP server {server_name:?} requires authentication, but provider {provider:?} has no credential; run the provider login for {provider:?} or configure static HTTP headers"
            ),
            www_authenticate: None,
            refresh_error: None,
        }
        .into());
    };
    let mut headers = header::HeaderMap::new();
    for (name, value) in auth.headers {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            continue;
        };
        let header_name = header::HeaderName::from_bytes(name.as_bytes()).with_context(|| {
            format!("provider {provider:?} returned an invalid header name {name:?}")
        })?;
        let mut header_value = header::HeaderValue::from_str(&value).with_context(|| {
            format!("provider {provider:?} returned an invalid value for header {name:?}")
        })?;
        if matches!(
            header_name.as_str(),
            "authorization" | "proxy-authorization" | "cookie"
        ) {
            header_value.set_sensitive(true);
        }
        headers.insert(header_name, header_value);
    }
    let token = auth.api_key.filter(|token| !token.is_empty());
    if token.is_none() && headers.is_empty() {
        return Err(McpAuthRequiredError {
            server: server_name.to_owned(),
            status: reqwest::StatusCode::UNAUTHORIZED,
            detail: format!(
                "MCP server {server_name:?} requires authentication, but provider {provider:?} resolved no bearer token; run the provider login for {provider:?} or configure static HTTP headers"
            ),
            www_authenticate: None,
            refresh_error: None,
        }
        .into());
    }
    Ok((headers, token))
}

fn is_retryable_connect_error(error: &anyhow::Error) -> bool {
    if let Some(error) = error.downcast_ref::<McpHttpStatusError>() {
        return error.status == reqwest::StatusCode::REQUEST_TIMEOUT
            || error.status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || (error.status.is_server_error()
                && error.status != reqwest::StatusCode::NOT_IMPLEMENTED);
    }
    // Reqwest network failures are wrapped with context; their source is a reqwest error.
    error.chain().any(|cause| cause.is::<reqwest::Error>())
        || error.downcast_ref::<McpSessionExpiredError>().is_some()
}

async fn read_json_response(response: &mut Response, expected_id: u64) -> Result<Option<Value>> {
    let body = read_response_body(response, MAX_MESSAGE_BYTES).await?;
    let value: Value = serde_json::from_slice(&body).context("parse MCP HTTP JSON response")?;
    let messages = value
        .as_array()
        .map_or_else(|| std::slice::from_ref(&value), |items| items.as_slice());
    for message in messages {
        if let Some(result) = parse_jsonrpc_response(message, expected_id)? {
            return Ok(Some(result));
        }
    }
    Ok(None)
}

#[derive(Clone, Default)]
struct SseCursor {
    last_event_id: Option<String>,
    retry_ms: Option<u64>,
}

#[derive(Default)]
struct SseEventBuilder {
    data: Vec<u8>,
    data_line_count: usize,
    event_name: Option<String>,
    event_id: Option<String>,
}

async fn read_sse_response(
    response: &mut Response,
    expected_id: u64,
    state: &HttpTransportState,
    progress: Option<Arc<ProgressState>>,
    responder: &McpHttpClient,
) -> Result<Option<Value>> {
    let mut cursor = SseCursor {
        last_event_id: state.last_event_id.lock().ok().and_then(|id| id.clone()),
        retry_ms: None,
    };
    let mut found = None;
    consume_sse(response, &mut cursor, None, |message| {
        let dispatch = dispatch_jsonrpc_message(
            &message,
            Some(expected_id),
            Some(state),
            progress.as_deref(),
            Some(responder.server_name.as_ref()),
        )?;
        if let Some(reply) = dispatch.reply {
            let responder = responder.clone();
            tokio::spawn(async move {
                let _ = responder.send_server_reply(&reply).await;
            });
        }
        if let Some(result) = dispatch.response {
            found = Some(result);
            return Ok(true);
        }
        Ok(false)
    })
    .await?;
    if let Ok(mut last) = state.last_event_id.lock() {
        *last = cursor.last_event_id.clone();
    }
    if let Some(retry_ms) = cursor.retry_ms {
        state.retry_ms.store(retry_ms, Ordering::Release);
    }
    Ok(found)
}

/// Read an SSE body until it ends or `on_message` returns true. Event ids and
/// retry hints are recorded in `cursor` so a dropped server-to-client stream can
/// resume with `Last-Event-ID`.
async fn consume_sse<F>(
    response: &mut Response,
    cursor: &mut SseCursor,
    shutdown: Option<(&tokio::sync::Notify, &AtomicBool)>,
    mut on_message: F,
) -> Result<()>
where
    F: FnMut(Value) -> Result<bool>,
{
    let mut total_bytes = 0usize;
    let mut line = Vec::new();
    let mut event = SseEventBuilder::default();
    let mut skip_leading_lf = false;
    loop {
        if shutdown.is_some_and(|(_, closed)| closed.load(Ordering::Acquire)) {
            return Ok(());
        }
        let chunk = match shutdown {
            Some((notify, _)) => {
                tokio::select! {
                    biased;
                    _ = notify.notified() => return Ok(()),
                    chunk = response.chunk() => chunk.context("read MCP HTTP SSE response")?,
                }
            }
            None => response
                .chunk()
                .await
                .context("read MCP HTTP SSE response")?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        total_bytes = total_bytes.saturating_add(chunk.len());
        if total_bytes > MAX_MESSAGE_BYTES {
            bail!("MCP HTTP SSE response exceeds {MAX_MESSAGE_BYTES} bytes");
        }
        for byte in chunk.iter().copied() {
            if skip_leading_lf {
                skip_leading_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if byte == b'\r' || byte == b'\n' {
                if process_sse_line(&line, &mut event, cursor)?
                    && let Some(message) = event_message(&mut event)?
                    && on_message(message)?
                {
                    return Ok(());
                }
                line.clear();
                skip_leading_lf = byte == b'\r';
            } else {
                line.push(byte);
                if line.len() > MAX_MESSAGE_BYTES {
                    bail!("MCP HTTP SSE line exceeds {MAX_MESSAGE_BYTES} bytes");
                }
            }
        }
    }
    if !line.is_empty()
        && process_sse_line(&line, &mut event, cursor)?
        && let Some(message) = event_message(&mut event)?
    {
        let _ = on_message(message)?;
    }
    if let Some(message) = event_message(&mut event)? {
        let _ = on_message(message)?;
    }
    Ok(())
}

/// Returns true when the line ends an event.
fn process_sse_line(
    line: &[u8],
    event: &mut SseEventBuilder,
    cursor: &mut SseCursor,
) -> Result<bool> {
    if line.is_empty() {
        return Ok(true);
    }
    let line = std::str::from_utf8(line).context("MCP SSE event contains invalid UTF-8")?;
    if line.starts_with(':') {
        return Ok(false);
    }
    let (field, mut value) = line
        .split_once(':')
        .map_or((line, ""), |(field, value)| (field, value));
    if let Some(stripped) = value.strip_prefix(' ') {
        value = stripped;
    }
    match field {
        "data" => {
            if event.data_line_count > 0 {
                event.data.push(b'\n');
            }
            event.data.extend_from_slice(value.as_bytes());
            event.data_line_count += 1;
            if event.data.len() > MAX_MESSAGE_BYTES {
                bail!("MCP HTTP SSE event exceeds {MAX_MESSAGE_BYTES} bytes");
            }
        }
        "event" => event.event_name = Some(value.to_owned()),
        "id" => {
            if !value.contains('\0') {
                event.event_id = Some(value.to_owned());
                cursor.last_event_id = Some(value.to_owned());
            }
        }
        "retry" => {
            if value.bytes().all(|byte| byte.is_ascii_digit())
                && let Ok(delay) = value.parse::<u64>()
            {
                cursor.retry_ms = Some(delay);
            }
        }
        _ => {}
    }
    Ok(false)
}

fn event_message(event: &mut SseEventBuilder) -> Result<Option<Value>> {
    let event_name = event.event_name.take();
    let has_data = event.data_line_count > 0 && !event.data.is_empty();
    let data = std::mem::take(&mut event.data);
    event.data_line_count = 0;
    event.event_id = None;
    if !has_data || event_name.as_deref().is_some_and(|name| name != "message") {
        return Ok(None);
    }
    let value: Value =
        serde_json::from_slice(&data).context("parse MCP HTTP SSE JSON-RPC event")?;
    Ok(Some(value))
}

/// A server-to-client request and the JSON-RPC reply it requires. `None` means
/// the message is a notification (or otherwise needs no reply).
fn server_request_reply(message: &Value) -> Option<Value> {
    let id = message.get("id").filter(|id| !id.is_null())?;
    let method = message.get("method").and_then(Value::as_str)?;
    Some(match method {
        "ping" => json!({"jsonrpc":"2.0","id":id,"result":{}}),
        // Vanora does not configure filesystem roots; an empty list is the
        // valid minimal response for a client that advertises roots support.
        "roots/list" => json!({"jsonrpc":"2.0","id":id,"result":{"roots":[]}}),
        _ => json!({
            "jsonrpc":"2.0",
            "id":id,
            "error":{
                "code":-32601,
                "message":format!("Method not found: {method}")
            }
        }),
    })
}

#[derive(Default)]
struct JsonRpcDispatch {
    /// Result of a response to one of our requests.
    response: Option<Value>,
    /// Reply that must be sent back for a server-initiated request.
    reply: Option<Value>,
}

/// Handle a JSON-RPC message from a POST SSE body or the server-to-client GET
/// stream. Notifications update progress, logging, and list-change state;
/// server requests produce a reply; a response to one of our requests is
/// returned in `response`.
fn dispatch_jsonrpc_message(
    message: &Value,
    expected_id: Option<u64>,
    state: Option<&HttpTransportState>,
    progress: Option<&ProgressState>,
    server: Option<&str>,
) -> Result<JsonRpcDispatch> {
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        bail!("MCP server returned a message without jsonrpc=\"2.0\"");
    }
    if let Some(method) = message.get("method").and_then(Value::as_str) {
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "notifications/progress" => {
                if let Some(progress) = progress {
                    progress.mark(&params);
                }
            }
            "notifications/message" => {
                if let Some(state) = state {
                    let level = params
                        .get("level")
                        .and_then(Value::as_str)
                        .unwrap_or("info");
                    let logger = params.get("logger").and_then(Value::as_str);
                    let data = params.get("data").unwrap_or(&Value::Null);
                    let text = match data {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    let prefix = match server {
                        Some(server) => format!("MCP server {server:?} log"),
                        None => "MCP log".to_owned(),
                    };
                    let line = match logger.filter(|logger| !logger.is_empty()) {
                        Some(logger) => format!("{prefix} [{level}] {logger}: {text}"),
                        None => format!("{prefix} [{level}]: {text}"),
                    };
                    if let Ok(mut logs) = state.logs.lock() {
                        if logs.len() >= 50 {
                            logs.remove(0);
                        }
                        logs.push(line);
                    }
                }
            }
            "notifications/tools/list_changed" => {
                if let Some(state) = state {
                    state.tools_changed.store(true, Ordering::Release);
                }
            }
            "notifications/resources/list_changed" => {
                if let Some(state) = state {
                    state.resources_changed.store(true, Ordering::Release);
                }
            }
            "notifications/prompts/list_changed" => {
                if let Some(state) = state {
                    state.prompts_changed.store(true, Ordering::Release);
                }
            }
            _ => {}
        }
        return Ok(JsonRpcDispatch {
            response: None,
            reply: server_request_reply(message),
        });
    }
    let Some(expected_id) = expected_id else {
        return Ok(JsonRpcDispatch::default());
    };
    if message.get("id").and_then(Value::as_u64) != Some(expected_id) {
        return Ok(JsonRpcDispatch::default());
    }
    match (message.get("result"), message.get("error")) {
        (Some(result), None) => Ok(JsonRpcDispatch {
            response: Some(result.clone()),
            reply: None,
        }),
        (None, Some(error)) => Err(anyhow::Error::new(McpRemoteError {
            code: error
                .get("code")
                .and_then(Value::as_i64)
                .context("MCP JSON-RPC error has no integer code")?,
            message: error
                .get("message")
                .and_then(Value::as_str)
                .context("MCP JSON-RPC error has no message")?
                .to_owned(),
        })),
        _ => bail!("MCP JSON-RPC response must contain either result or error"),
    }
}

fn parse_jsonrpc_response(message: &Value, expected_id: u64) -> Result<Option<Value>> {
    Ok(dispatch_jsonrpc_message(message, Some(expected_id), None, None, None)?.response)
}

async fn read_response_body(response: &mut Response, max_bytes: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("read MCP HTTP response body")?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            bail!("MCP HTTP response exceeds {max_bytes} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn response_excerpt(response: &mut Response, max_bytes: usize) -> String {
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = max_bytes.saturating_sub(body.len());
        body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if body.len() >= max_bytes {
            break;
        }
    }
    String::from_utf8_lossy(&body)
        .trim()
        .chars()
        .take(MAX_ERROR_MESSAGE_CHARS)
        .collect()
}

fn describe_http_error(status: reqwest::StatusCode, excerpt: &str) -> String {
    if excerpt.is_empty() {
        format!("MCP HTTP request failed with status {status}")
    } else {
        format!("MCP HTTP request failed with status {status}: {excerpt}")
    }
}

fn configured_timeout(config: &McpServerConfig) -> Result<Duration> {
    let Some(seconds) = config.timeout else {
        return Ok(REQUEST_TIMEOUT);
    };
    if !seconds.is_finite() || seconds <= 0.0 {
        bail!("MCP server timeout must be a positive finite number of seconds");
    }
    Duration::try_from_secs_f64(seconds)
        .context("MCP server timeout is outside the supported range")
}

#[derive(Debug)]
struct McpRemoteError {
    code: i64,
    message: String,
}

#[derive(Debug)]
struct McpSessionExpiredError {
    detail: String,
}

#[derive(Debug)]
struct McpAuthRequiredError {
    server: String,
    status: reqwest::StatusCode,
    detail: String,
    www_authenticate: Option<String>,
    refresh_error: Option<String>,
}

impl fmt::Display for McpAuthRequiredError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "MCP server {:?} requires authentication (HTTP {}): {}",
            self.server, self.status, self.detail
        )?;
        if let Some(challenge) = &self.www_authenticate {
            write!(formatter, "; WWW-Authenticate: {challenge}")?;
        }
        if let Some(refresh_error) = &self.refresh_error {
            write!(
                formatter,
                "; provider credential refresh failed: {refresh_error}"
            )?;
        }
        formatter.write_str(
            "; supported credential sources: static `headers` (for example `headers.Authorization`), a provider credential through `auth.provider` (a logged-in provider token, refreshed when the OAuth credential is expired), or a header value expanded from an environment variable such as `${MCP_TOKEN}`; interactive OAuth login is not implemented",
        )
    }
}

impl std::error::Error for McpAuthRequiredError {}

#[derive(Debug)]
struct McpHttpStatusError {
    status: reqwest::StatusCode,
    detail: String,
}

impl fmt::Display for McpHttpStatusError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for McpHttpStatusError {}

impl fmt::Display for McpSessionExpiredError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "MCP HTTP session expired: {}", self.detail)
    }
}

impl std::error::Error for McpSessionExpiredError {}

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

fn tool_page_cursor(
    page: &Value,
    page_number: usize,
    cursors: &mut HashSet<String>,
) -> Result<Option<String>> {
    let Some(next_cursor) = page
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_owned)
    else {
        return Ok(None);
    };
    if !cursors.insert(next_cursor.clone()) {
        bail!("MCP tools/list returned duplicate cursor {next_cursor:?}");
    }
    if page_number + 1 >= MAX_TOOL_LIST_PAGES {
        bail!("MCP tools/list exceeded {MAX_TOOL_LIST_PAGES} pages");
    }
    Ok(Some(next_cursor))
}

/// The exposure of one server tool: an exact `toolExposure` entry, otherwise
/// the first matching `*` pattern in configuration order, otherwise the
/// server-wide `exposure`.
fn tool_exposure_for(config: &McpServerConfig, tool_name: &str) -> McpToolExposure {
    if let Some(exposure) = config.tool_exposure.get(tool_name) {
        return *exposure;
    }
    for (pattern, exposure) in &config.tool_exposure {
        if pattern.contains('*') && tool_pattern_matches(pattern, tool_name) {
            return *exposure;
        }
    }
    config.exposure.unwrap_or_default()
}

/// Pi treats `*` in a `toolExposure` key as matching any characters.
fn tool_pattern_matches(pattern: &str, tool_name: &str) -> bool {
    let source = pattern
        .split('*')
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(".*");
    regex::Regex::new(&format!("^{source}$")).is_ok_and(|regex| regex.is_match(tool_name))
}

fn validate_server(name: &str, server: &McpServerConfig) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_-".contains(character))
    {
        bail!("server name must use only ASCII letters, digits, '_' or '-'");
    }
    configured_timeout(server)?;
    let transport_type = server.transport_type.as_deref();
    let is_http =
        server.url.is_some() || matches!(transport_type, Some("http" | "streamable-http"));
    if is_http {
        if transport_type == Some("stdio") {
            bail!("type \"stdio\" cannot be combined with a URL");
        }
        if server.command.is_some() {
            bail!("HTTP MCP server cannot also configure a command");
        }
        if !server.args.is_empty() || !server.env.is_empty() || server.cwd.is_some() {
            bail!("args, env, and cwd are only valid for stdio MCP servers");
        }
        if let Some(oauth) = &server.oauth
            && !oauth.is_null()
        {
            bail!(
                "MCP OAuth client flow is not implemented; configure static HTTP headers if supported by the server"
            );
        }
        let url = server
            .url
            .as_deref()
            .context("HTTP MCP server needs a URL")?;
        let url =
            reqwest::Url::parse(url).context("MCP server URL must be a valid http or https URL")?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("MCP server URL must use http or https");
        }
        if let Some(auth) = &server.auth {
            if auth.provider.trim().is_empty() {
                bail!("auth.provider must name a provider");
            }
            if url.scheme() != "https"
                && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
            {
                bail!(
                    "auth.provider requires an https URL, or http on localhost, 127.0.0.1, or [::1]"
                );
            }
        }
        if transport_type.is_some_and(|kind| !matches!(kind, "http" | "streamable-http")) {
            bail!("unsupported HTTP MCP transport type {transport_type:?}");
        }
        return Ok(());
    }
    if let Some(kind) = transport_type
        && kind != "stdio"
    {
        if kind == "sse" {
            bail!("legacy SSE transport is not supported; use Streamable HTTP");
        }
        bail!("unsupported MCP transport type {kind:?}");
    }
    if !server.headers.is_empty() {
        bail!("headers are only valid for HTTP MCP servers");
    }
    if server.auth.is_some() {
        bail!("auth.provider is only valid for HTTP MCP servers");
    }
    if server.oauth.as_ref().is_some_and(|oauth| !oauth.is_null()) {
        bail!("OAuth configuration is only valid for HTTP MCP servers");
    }
    let command = server
        .command
        .as_deref()
        .context("needs either a command or an HTTP URL")?;
    if command.trim().is_empty() {
        bail!("command cannot be empty");
    }
    Ok(())
}

/// `mcp__<server>__<tool>` sanitized to `[A-Za-z0-9_]`. Names that do not fit in
/// 64 characters keep a stable SHA-256 prefix of their identity as a suffix. A
/// taken name also gets the hash suffix, so `a-b` and `a_b` never depend on list
/// order. Matches Pi's `createMcpToolName`.
fn unique_tool_name(server: &str, tool: &str, used: &mut HashSet<String>) -> String {
    let base = format!("mcp__{}__{}", sanitize_name(server), sanitize_name(tool));
    if base.len() <= MAX_TOOL_NAME_LENGTH && used.insert(base.clone()) {
        return base;
    }
    let hash = sha256_prefix(server, tool);
    let keep = MAX_TOOL_NAME_LENGTH.saturating_sub(hash.len() + 1);
    let mut candidate = format!("{}_{}", truncate_chars(&base, keep), hash);
    let mut extra = 2usize;
    while !used.insert(candidate.clone()) {
        candidate = format!(
            "{}_{}",
            truncate_chars(&base, keep),
            &hash[..hash.len().min(4)]
        );
        candidate.push_str(&format!("{extra:x}"));
        extra = extra.saturating_add(1);
    }
    candidate
}

fn sha256_prefix(server: &str, tool: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let digest = Sha256::digest(format!("{server}\0{tool}"));
    let mut hash = String::with_capacity(16);
    for byte in digest.iter().take(4) {
        let _ = write!(hash, "{byte:02x}");
    }
    hash
}

fn truncate_chars(value: &str, max_chars: usize) -> &str {
    value
        .char_indices()
        .nth(max_chars)
        .map_or(value, |(index, _)| &value[..index])
}

/// MCP servers may omit `type` or `properties`; every model tool API expects an
/// object schema with a properties map.
fn normalize_mcp_input_schema(schema: &Value) -> Value {
    let mut object = schema.as_object().cloned().unwrap_or_default();
    object
        .entry("type".to_owned())
        .or_insert_with(|| Value::String("object".to_owned()));
    object
        .entry("properties".to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    Value::Object(object)
}

fn mcp_resource_tool_definitions() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "list_mcp_resources".to_owned(),
            description: "List resources offered by connected MCP servers. Pass a server name to fetch one page and use nextCursor to continue; omit server to aggregate every page from every visible resource server. Aggregate results include resources from servers that succeeded and an errors list for servers that failed; listings are bounded to 1,000 pages per server. All-server results are limited to 1 MiB and include a continuation server/cursor if truncated.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "MCP server name; omit to list resources from all visible servers."},
                    "cursor": {"type": "string", "description": "Pagination cursor returned by a previous server-specific listing."}
                },
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "list_mcp_resource_templates".to_owned(),
            description: "List URI templates offered by connected MCP servers for resources that cannot be listed directly. Pass a server name to fetch one page and use nextCursor to continue; omit server to aggregate every page from every visible resource server. Aggregate results include templates from servers that succeeded and an errors list for servers that failed; listings are bounded to 1,000 pages per server. All-server results are limited to 1 MiB and include a continuation server/cursor if truncated.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "MCP server name; omit to list templates from all visible servers."},
                    "cursor": {"type": "string", "description": "Pagination cursor returned by a previous server-specific listing."}
                },
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "read_mcp_resource".to_owned(),
            description: "Read a resource by its URI from the MCP server that listed it. Text is returned as text, images as image attachments, and other binary contents as temporary file paths.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "MCP server name returned by list_mcp_resources."},
                    "uri": {"type": "string", "description": "Resource URI returned by list_mcp_resources."}
                },
                "required": ["server", "uri"],
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
    ]
}

fn wider_resource_exposure(
    current: McpToolExposure,
    candidate: McpToolExposure,
) -> McpToolExposure {
    fn rank(exposure: McpToolExposure) -> u8 {
        match exposure {
            McpToolExposure::Direct => 3,
            McpToolExposure::Codemode => 2,
            McpToolExposure::Deferred => 1,
            McpToolExposure::Hidden => 0,
        }
    }

    if rank(candidate) > rank(current) {
        candidate
    } else {
        current
    }
}

fn annotate_resource_server(item: &mut Value, server_name: &str) -> Result<()> {
    let object = item
        .as_object_mut()
        .context("MCP resource entry must be an object")?;
    object.insert("server".to_owned(), Value::String(server_name.to_owned()));
    Ok(())
}

fn omit_resource_icons(item: &mut Value) {
    if let Some(object) = item.as_object_mut() {
        object.remove("icons");
    }
}

fn is_mcp_app_resource(item: &Value) -> bool {
    let uri = item
        .get("uri")
        .or_else(|| item.get("uriTemplate"))
        .and_then(Value::as_str);
    if uri.is_some_and(|uri| uri.starts_with("ui://")) {
        return true;
    }
    item.get("mimeType")
        .and_then(Value::as_str)
        .is_some_and(|mime_type| {
            let mime_type = mime_type.to_ascii_lowercase();
            mime_type.starts_with("text/html") && mime_type.contains("profile=mcp-app")
        })
}

fn is_retryable_resource_http_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<McpHttpStatusError>()
        .is_some_and(|error| {
            error.status == reqwest::StatusCode::REQUEST_TIMEOUT
                || error.status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || error.status.is_server_error()
        })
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

fn mcp_result_for_codemode(result: &Value) -> Value {
    let mut result = result.clone();
    if let Some(object) = result.as_object_mut() {
        object.remove("_meta");
    }
    result
}

pub(crate) async fn mcp_result_content(result: &Value) -> ToolResult {
    mcp_result_content_with_context(result, None).await
}

pub(crate) async fn mcp_result_content_for_tool(
    result: &Value,
    server: &str,
    tool: &str,
) -> ToolResult {
    mcp_result_content_with_context(result, Some((server, tool))).await
}

async fn mcp_result_content_with_context(
    result: &Value,
    context: Option<(&str, &str)>,
) -> ToolResult {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let mut text_parts = Vec::new();
    let mut image_values = Vec::new();
    let mut saved_binary = Vec::new();
    let content = result.get("content").and_then(Value::as_array);
    for block in content.into_iter().flatten() {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => push_mcp_text(
                &mut text_parts,
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
            Some("image") => image_values.push(block.clone()),
            Some("audio") => {
                let mime_type = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown MIME type");
                push_mcp_text(&mut text_parts, &format!("[audio {mime_type} omitted]"));
            }
            Some("resource_link") => {
                let name = block
                    .get("title")
                    .or_else(|| block.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("resource");
                let uri = block.get("uri").and_then(Value::as_str).unwrap_or_default();
                let mut details = Vec::new();
                if let Some(mime_type) = block.get("mimeType").and_then(Value::as_str) {
                    details.push(mime_type.to_owned());
                }
                if let Some(size) = block.get("size").and_then(Value::as_u64) {
                    details.push(format_mcp_size(size));
                }
                let details = if details.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", details.join(", "))
                };
                let description = block
                    .get("description")
                    .and_then(Value::as_str)
                    .map(|description| format!(": {description}"))
                    .unwrap_or_default();
                let read = match context {
                    Some((server, _)) => {
                        format!(". Read it with read_mcp_resource (server \"{server}\")")
                    }
                    None => ". Read it with read_mcp_resource".to_owned(),
                };
                push_mcp_text(
                    &mut text_parts,
                    &format!("[Resource {uri} \"{name}\"{details}{description}{read}]"),
                );
            }
            Some("resource") => {
                let Some(resource) = block.get("resource") else {
                    push_mcp_text(&mut text_parts, "[invalid MCP resource content]");
                    continue;
                };
                if let Some(text) = resource.get("text").and_then(Value::as_str) {
                    push_mcp_text(&mut text_parts, text);
                    continue;
                }

                let uri = resource
                    .get("uri")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown URI");
                let mime_type = resource.get("mimeType").and_then(Value::as_str);
                let blob = resource.get("blob").and_then(Value::as_str);
                if mime_type.is_some_and(|mime_type| mime_type.starts_with("image/"))
                    && let (Some(mime_type), Some(blob)) = (mime_type, blob)
                {
                    image_values.push(serde_json::json!({
                        "type": "image",
                        "mimeType": mime_type,
                        "data": blob,
                    }));
                } else if mime_type.is_some_and(mcp_is_text_mime_type)
                    && let Some(blob) = blob
                {
                    match STANDARD.decode(blob) {
                        Ok(bytes) => {
                            push_mcp_text(&mut text_parts, &String::from_utf8_lossy(&bytes))
                        }
                        Err(_) => push_mcp_text(
                            &mut text_parts,
                            &format!("[binary resource {uri} has invalid base64 data]"),
                        ),
                    }
                } else if let Some(blob) = blob {
                    match STANDARD.decode(blob) {
                        Ok(bytes) => {
                            let kind = format!(
                                "{}, {}",
                                mime_type.unwrap_or("unknown type"),
                                format_mcp_size(bytes.len() as u64)
                            );
                            match save_mcp_binary_resource(&bytes, uri) {
                                Ok(path) => {
                                    saved_binary.push(path.clone());
                                    push_mcp_text(
                                        &mut text_parts,
                                        &format!(
                                            "[Binary resource {uri} ({kind}) saved to {}]",
                                            path.display()
                                        ),
                                    );
                                }
                                Err(error) => push_mcp_text(
                                    &mut text_parts,
                                    &format!(
                                        "[Binary resource {uri} ({kind}) could not be saved: {error:#}]"
                                    ),
                                ),
                            }
                        }
                        Err(_) => push_mcp_text(
                            &mut text_parts,
                            &format!("[binary resource {uri} has invalid base64 data]"),
                        ),
                    }
                } else {
                    let kind = mime_type.unwrap_or("unknown type");
                    push_mcp_text(
                        &mut text_parts,
                        &format!("[binary resource {uri} ({kind}) omitted]"),
                    );
                }
            }
            Some(kind) => {
                push_mcp_text(
                    &mut text_parts,
                    &format!("[unsupported MCP content {kind}]"),
                );
            }
            None => push_mcp_text(&mut text_parts, "[unsupported MCP content]"),
        }
    }

    // Pi falls back to structuredContent only when the server supplied no content blocks.
    if content.is_none_or(|content| content.is_empty())
        && let Some(structured) = result.get("structuredContent")
    {
        text_parts.push(serde_json::to_string_pretty(structured).unwrap_or_default());
    }

    let mut is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let content_blocks = if image_values.is_empty() {
        Vec::new()
    } else {
        match crate::parse_image_contents(&image_values) {
            Ok(raw_images) => match crate::normalize_raw_images_for_model(raw_images, None).await {
                Ok(images) => images
                    .into_iter()
                    .map(|image| {
                        PiInputContent::Image(PiImageContent {
                            data: image.data,
                            mime_type: image.mime_type,
                        })
                    })
                    .collect(),
                Err(error) => {
                    is_error = true;
                    push_mcp_text(
                        &mut text_parts,
                        &format!("[MCP image result omitted: {error:#}]"),
                    );
                    Vec::new()
                }
            },
            Err(error) => {
                is_error = true;
                push_mcp_text(
                    &mut text_parts,
                    &format!("[MCP image result omitted: {error:#}]"),
                );
                Vec::new()
            }
        }
    };

    if text_parts.is_empty() && content_blocks.is_empty() {
        text_parts.push(match context {
            Some((server, tool)) if is_error => {
                format!("MCP tool {server}/{tool} returned an error")
            }
            Some((server, tool)) => format!("MCP tool {server}/{tool} returned no content"),
            None if is_error => "MCP tool returned an error".to_owned(),
            None => "MCP tool returned no content".to_owned(),
        });
    }
    let text = text_parts.join("\n");
    let (text, truncation_details, full_output_path) =
        limit_mcp_output(text, context.map(|(server, _)| server));
    let mut details = serde_json::Map::new();
    if let Some(structured) = result.get("structuredContent") {
        details.insert("structuredContent".to_owned(), structured.clone());
    }
    if let Some((server, tool)) = context {
        details.insert("server".to_owned(), Value::String(server.to_owned()));
        details.insert("tool".to_owned(), Value::String(tool.to_owned()));
    }
    if let Some(path) = full_output_path {
        details.insert(
            "fullOutputPath".to_owned(),
            Value::String(path.display().to_string()),
        );
    }
    if !saved_binary.is_empty() {
        details.insert(
            "savedResources".to_owned(),
            Value::Array(
                saved_binary
                    .into_iter()
                    .map(|path| Value::String(path.display().to_string()))
                    .collect(),
            ),
        );
    }
    if let Some(truncation_details) = truncation_details {
        details.insert("truncation".to_owned(), truncation_details);
    }
    let details = (!details.is_empty()).then_some(Value::Object(details));
    ToolResult {
        content: text,
        is_error,
        content_blocks,
        details,
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

struct MiddleTruncation {
    content: String,
    total_bytes: usize,
    total_lines: usize,
    removed_chars: usize,
}

/// Keep the start and end of `text`, half of `max_bytes` each, and replace
/// the middle with a marker. Matches Pi's MCP result truncation.
fn truncate_middle(text: &str, max_bytes: usize) -> Option<MiddleTruncation> {
    if text.len() <= max_bytes {
        return None;
    }
    let bytes = text.as_bytes();
    let is_boundary = |index: usize| index >= bytes.len() || (bytes[index] & 0xc0) != 0x80;
    let half = max_bytes / 2;
    let mut head_end = half;
    while head_end > 0 && !is_boundary(head_end) {
        head_end -= 1;
    }
    let tail_bytes = max_bytes - half;
    let mut tail_start = bytes.len().saturating_sub(tail_bytes);
    while tail_start < bytes.len() && !is_boundary(tail_start) {
        tail_start += 1;
    }
    let removed_chars = text[head_end..tail_start].chars().count();
    let total_lines = text.split('\n').count() - usize::from(text.ends_with('\n'));
    Some(MiddleTruncation {
        content: format!(
            "{}…{removed_chars} chars truncated…{}",
            &text[..head_end],
            &text[tail_start..]
        ),
        total_bytes: text.len(),
        total_lines,
        removed_chars,
    })
}

fn limit_mcp_output(
    text: String,
    server: Option<&str>,
) -> (String, Option<Value>, Option<PathBuf>) {
    let Some(truncation) = truncate_middle(&text, MAX_MCP_OUTPUT_BYTES) else {
        return (text, None, None);
    };
    let (where_text, full_output_path) = match save_mcp_full_output(&text) {
        Ok(path) => (
            format!(
                "\n\n[Full output: {} (read it with offset/limit)]",
                path.display()
            ),
            Some(path),
        ),
        Err(error) => (
            format!("\n\n[Could not save the full output: {error:#}]"),
            None,
        ),
    };
    let tokens = truncation.total_bytes.div_ceil(4);
    let content = format!(
        "Warning: truncated output (original token count: {tokens})\nTotal output lines: {}\n\n{}{where_text}",
        truncation.total_lines, truncation.content
    );
    let details = json!({
        "truncated": true,
        "originalBytes": truncation.total_bytes,
        "originalLines": truncation.total_lines,
        "removedChars": truncation.removed_chars,
        "fullOutput": match full_output_path.as_ref() {
            Some(path) => json!({"available": true, "path": path.display().to_string()}),
            None => json!({"available": false, "reason": "could not save the full output"}),
        },
    });
    let _ = server;
    (content, Some(details), full_output_path)
}

fn save_mcp_full_output(text: &str) -> Result<PathBuf> {
    use std::io::Write as _;
    let mut file = tempfile::Builder::new()
        .prefix("vanora-mcp-output-")
        .suffix(".txt")
        .tempfile()
        .context("create MCP full-output file")?;
    file.write_all(text.as_bytes())
        .context("write MCP full-output file")?;
    let (file, path) = file.keep().context("retain MCP full-output file")?;
    drop(file);
    Ok(path)
}

fn save_mcp_binary_resource(bytes: &[u8], uri: &str) -> Result<PathBuf> {
    use std::io::Write as _;
    let extension = resource_extension(uri);
    let mut file = tempfile::Builder::new()
        .prefix("vanora-mcp-resource-")
        .suffix(&extension)
        .tempfile()
        .context("create MCP binary resource file")?;
    file.write_all(bytes)
        .context("write MCP binary resource file")?;
    let (file, path) = file.keep().context("retain MCP binary resource file")?;
    drop(file);
    Ok(path)
}

fn resource_extension(uri: &str) -> String {
    let path = uri
        .split(['?', '#'])
        .next()
        .unwrap_or(uri)
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let extension = path.rsplit_once('.').map(|(_, extension)| extension);
    extension
        .filter(|extension| {
            (1..=8).contains(&extension.len())
                && extension
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric())
        })
        .map_or_else(|| ".bin".to_owned(), |extension| format!(".{extension}"))
}

fn format_mcp_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB"];
    let mut size = bytes as f64;
    let mut unit = 0usize;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

fn push_mcp_text(parts: &mut Vec<String>, text: &str) {
    if !text.is_empty() {
        parts.push(text.to_owned());
    }
}

pub(crate) fn mcp_is_text_mime_type(mime_type: &str) -> bool {
    let mime_type = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    mime_type.starts_with("text/")
        || mime_type == "application/json"
        || mime_type.ends_with("+json")
        || mime_type.ends_with("+xml")
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, fs};

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };

    use super::*;

    fn server_config(
        exposure: Option<McpToolExposure>,
        overrides: &[(&str, McpToolExposure)],
    ) -> McpServerConfig {
        McpServerConfig {
            exposure,
            tool_exposure: overrides
                .iter()
                .map(|(pattern, exposure)| ((*pattern).to_owned(), *exposure))
                .collect(),
            ..McpServerConfig::default()
        }
    }

    #[test]
    fn tool_exposure_matches_exact_names_then_wildcard_patterns_in_order() {
        let config = server_config(
            Some(McpToolExposure::Codemode),
            &[
                ("del*", McpToolExposure::Hidden),
                ("*ete_*", McpToolExposure::Direct),
                ("delete_keep", McpToolExposure::Deferred),
            ],
        );
        assert_eq!(
            tool_exposure_for(&config, "delete_branch"),
            McpToolExposure::Hidden,
            "the first matching pattern must win"
        );
        assert_eq!(
            tool_exposure_for(&config, "delete_keep"),
            McpToolExposure::Deferred,
            "an exact name must win over patterns"
        );
        assert_eq!(
            tool_exposure_for(&config, "search_code"),
            McpToolExposure::Codemode
        );

        let parsed: McpServerConfig = serde_json::from_value(json!({
            "command": "server",
            "toolExposure": {
                "del*": "hidden",
                "*ete_*": "direct"
            }
        }))
        .unwrap();
        assert_eq!(
            tool_exposure_for(&parsed, "delete_branch"),
            McpToolExposure::Hidden,
            "deserialization must keep the first pattern in configuration order"
        );

        let wildcard = server_config(None, &[("*", McpToolExposure::Hidden)]);
        assert_eq!(
            tool_exposure_for(&wildcard, "anything"),
            McpToolExposure::Hidden
        );
        let no_overrides = server_config(None, &[]);
        assert_eq!(
            tool_exposure_for(&no_overrides, "anything"),
            McpToolExposure::Codemode
        );
    }

    #[test]
    fn loads_a_bom_and_parses_auth_and_auto_enable_codemode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mcp.json");
        fs::write(
            &path,
            b"\xef\xbb\xbf{\"autoEnableCodemode\":false,\"mcpServers\":{\"remote\":{\"type\":\"http\",\"url\":\"https://example.com/mcp\",\"auth\":{\"provider\":\"anthropic\"}}}}",
        )
        .unwrap();
        let config = McpConfig::load_from_path(&path).unwrap();
        assert!(!config.auto_enable_codemode);
        let remote = &config.servers["remote"];
        assert_eq!(
            remote.auth.as_ref().map(|auth| auth.provider.as_str()),
            Some("anthropic")
        );
        validate_server("remote", remote).expect("provider auth is supported");
    }

    #[test]
    fn auth_provider_requires_https_or_loopback() {
        let mut config: McpServerConfig = serde_json::from_value(json!({
            "type": "http",
            "url": "http://example.com/mcp",
            "auth": {"provider": "anthropic"}
        }))
        .unwrap();
        assert!(validate_server("remote", &config).is_err());
        config.url = Some("http://localhost:8080/mcp".to_owned());
        validate_server("remote", &config).unwrap();
        config.auth = Some(McpAuthConfig {
            provider: "  ".to_owned(),
        });
        assert!(validate_server("remote", &config).is_err());
    }

    #[test]
    fn invalid_auto_enable_codemode_is_reported_and_auth_shape_is_rejected() {
        let config = McpConfig::from_value(json!({
            "autoEnableCodemode": "yes",
            "mcpServers": {
                "remote": {
                    "type": "http",
                    "url": "https://example.com/mcp",
                    "auth": {}
                }
            }
        }))
        .unwrap();
        assert!(config.auto_enable_codemode);
        assert!(
            config
                .diagnostics
                .iter()
                .any(|message| message.contains("autoEnableCodemode must be a boolean")),
            "diagnostics were {:?}",
            config.diagnostics
        );
        assert_eq!(config.invalid_servers.len(), 1);
        assert!(
            config.invalid_servers[0].1.contains("provider"),
            "invalid auth error was {:?}",
            config.invalid_servers
        );
    }

    #[tokio::test]
    async fn auto_enable_codemode_is_consumed_when_connecting() {
        let config = McpConfig::from_value(json!({"autoEnableCodemode": false})).unwrap();
        let mut manager = McpClientManager::new(config, PathBuf::from("."));
        manager.connect(PermissionMode::Allow, None).await.unwrap();
        let diagnostics = manager.take_diagnostics();
        assert!(
            diagnostics
                .iter()
                .any(|message| message.contains("autoEnableCodemode=false")),
            "diagnostics were {diagnostics:?}"
        );
    }
    #[test]
    fn tool_names_are_capped_with_a_stable_sha256_suffix() {
        let mut used = HashSet::new();
        assert_eq!(
            unique_tool_name("server", "plain", &mut used),
            "mcp__server__plain"
        );

        let long_tool = "x".repeat(100);
        let mut first_used = HashSet::new();
        let first = unique_tool_name("server", &long_tool, &mut first_used);
        let mut second_used = HashSet::new();
        let second = unique_tool_name("server", &long_tool, &mut second_used);
        assert_eq!(first, second, "the hash suffix must be stable per identity");
        assert!(first.len() <= MAX_TOOL_NAME_LENGTH);
        assert!(first.starts_with("mcp__server__"));
        assert!(first.contains('_'));
        assert_ne!(first, "mcp__server__".to_owned() + &long_tool);

        let mut colliding = HashSet::new();
        let dashed = unique_tool_name("server", "a-b", &mut colliding);
        let underscored = unique_tool_name("server", "a_b", &mut colliding);
        assert_eq!(dashed, "mcp__server__a_b");
        assert_ne!(dashed, underscored);
        assert!(
            underscored.ends_with(&sha256_prefix("server", "a_b")),
            "a sanitized collision must use the identity hash: {underscored}"
        );
        assert!(dashed.len() <= MAX_TOOL_NAME_LENGTH);
        assert!(underscored.len() <= MAX_TOOL_NAME_LENGTH);
    }

    #[test]
    fn input_schemas_are_normalized_to_object_with_properties() {
        assert_eq!(
            normalize_mcp_input_schema(&json!({})),
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(
            normalize_mcp_input_schema(&json!({"properties": {"x": {"type": "string"}}})),
            json!({"type": "object", "properties": {"x": {"type": "string"}}})
        );
        assert_eq!(
            normalize_mcp_input_schema(&json!({"type": "object", "required": ["x"]})),
            json!({"type": "object", "required": ["x"], "properties": {}})
        );
    }

    #[test]
    fn tool_pagination_limits_and_duplicate_cursors_are_enforced() {
        assert_eq!(MAX_TOOL_LIST_PAGES, 1_000);
        assert_eq!(MAX_MESSAGE_BYTES, 16 * 1024 * 1024);
        assert_eq!(REQUEST_TIMEOUT, Duration::from_secs(60));

        let mut cursors = HashSet::new();
        assert_eq!(
            tool_page_cursor(&json!({"nextCursor": ""}), 0, &mut cursors).unwrap(),
            None
        );
        assert_eq!(
            tool_page_cursor(&json!({"nextCursor": "a"}), 0, &mut cursors).unwrap(),
            Some("a".to_owned())
        );
        assert!(
            tool_page_cursor(&json!({"nextCursor": "a"}), 1, &mut cursors).is_err(),
            "a duplicate cursor must stop pagination"
        );
        let mut late_cursors = HashSet::new();
        assert!(
            tool_page_cursor(
                &json!({"nextCursor": "last"}),
                MAX_TOOL_LIST_PAGES - 1,
                &mut late_cursors
            )
            .is_err(),
            "the 1,000th page must not advertise another page"
        );
    }

    #[test]
    fn middle_truncation_keeps_the_start_and_end() {
        let text = format!("start{}\u{00e9}end", "x".repeat(1_000));
        let truncation = truncate_middle(&text, 64).unwrap();
        assert!(truncation.content.starts_with("start"));
        assert!(truncation.content.ends_with("end"));
        assert!(truncation.content.contains("chars truncated"));
        assert!(truncation.content.is_char_boundary(0));
        assert_eq!(truncation.total_bytes, text.len());
        assert!(truncate_middle("short", 64).is_none());
    }

    #[tokio::test]
    async fn long_results_are_middle_truncated_and_saved_in_full() {
        let original = "a".repeat(MAX_MCP_OUTPUT_BYTES + 5_000);
        let (content, details, path) = limit_mcp_output(original.clone(), Some("server"));
        let path = path.expect("full output file");
        assert!(content.starts_with("Warning: truncated output"));
        assert!(content.contains("chars truncated"));
        assert!(content.contains("[Full output:"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        let details = details.unwrap();
        assert_eq!(details["truncated"], true);
        assert_eq!(details["originalBytes"], original.len());
    }

    #[tokio::test]
    async fn empty_error_and_resource_links_match_pi_text() {
        let error =
            mcp_result_content_for_tool(&json!({"content": [], "isError": true}), "server", "tool")
                .await;
        assert!(error.is_error);
        assert_eq!(error.content, "MCP tool server/tool returned an error");

        let linked = mcp_result_content_for_tool(
            &json!({"content": [{
                "type": "resource_link",
                "uri": "file:///tmp/report.txt",
                "name": "report",
                "mimeType": "text/plain",
                "size": 2048
            }]}),
            "server",
            "tool",
        )
        .await;
        assert!(linked.content.contains("(text/plain, 2.0 KiB)"));
        assert!(linked.content.contains("read_mcp_resource"));
        assert!(linked.content.contains("server \"server\""));
    }

    #[tokio::test]
    async fn embedded_binary_resources_are_saved_to_temp_files() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let bytes = b"binary payload";
        let result = json!({"content": [{
            "type": "resource",
            "resource": {
                "uri": "file:///tmp/archive.bin",
                "mimeType": "application/octet-stream",
                "blob": STANDARD.encode(bytes)
            }
        }]});
        let converted = mcp_result_content_for_tool(&result, "server", "tool").await;
        assert!(converted.content.contains("Binary resource"));
        assert!(converted.content.contains("saved to"));
        let details = converted.details.unwrap();
        let path = details["savedResources"][0].as_str().unwrap();
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[tokio::test]
    async fn notifications_refresh_tools_log_and_reset_progress() {
        let state = HttpTransportState::default();
        dispatch_jsonrpc_message(
            &json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}),
            None,
            Some(&state),
            None,
            Some("server"),
        )
        .unwrap();
        assert!(state.tools_changed.swap(false, Ordering::AcqRel));

        dispatch_jsonrpc_message(
            &json!({
                "jsonrpc": "2.0",
                "method": "notifications/message",
                "params": {"level": "warning", "logger": "db", "data": "slow query"}
            }),
            None,
            Some(&state),
            None,
            Some("server"),
        )
        .unwrap();
        let logs = state.logs.lock().unwrap().clone();
        assert!(logs.iter().any(|line| line.contains("slow query")
            && line.contains("[warning]")
            && line.contains("server")));

        let progress = ProgressState::for_token(7);
        let notified = progress.notify.notified();
        dispatch_jsonrpc_message(
            &json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progressToken": 7, "progress": 1}
            }),
            None,
            Some(&state),
            Some(&progress),
            Some("server"),
        )
        .unwrap();
        tokio::time::timeout(Duration::from_millis(50), notified)
            .await
            .expect("progress must reset the request timeout");
    }

    #[derive(Clone, Debug)]
    struct MockHttpRequest {
        method: String,
        path: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    impl MockHttpRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).map(String::as_str)
        }

        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).expect("mock request body is JSON")
        }
    }

    #[derive(Clone, Debug)]
    struct MockStreamEvent {
        id: Option<String>,
        value: Value,
    }

    impl MockStreamEvent {
        fn new(id: Option<&str>, value: Value) -> Self {
            Self {
                id: id.map(str::to_owned),
                value,
            }
        }
    }

    struct MockHttpState {
        requests: std::sync::Mutex<Vec<MockHttpRequest>>,
        tools: std::sync::Mutex<Vec<Value>>,
        unauthorized_initialize: AtomicBool,
        forbidden_initialize: AtomicBool,
        challenge_tools_once: AtomicBool,
        required_bearer: std::sync::Mutex<Option<String>>,
        initial_stream_events: std::sync::Mutex<Vec<MockStreamEvent>>,
        resume_stream_events: std::sync::Mutex<Vec<MockStreamEvent>>,
        drop_first_stream: AtomicBool,
        stream_connections: AtomicU64,
        stream_tx: tokio::sync::broadcast::Sender<MockStreamEvent>,
    }

    struct MockHttpServer {
        url: String,
        state: Arc<MockHttpState>,
        _task: JoinHandle<()>,
    }

    impl MockHttpServer {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock HTTP server");
            let address = listener.local_addr().expect("read mock server address");
            let (stream_tx, _) = tokio::sync::broadcast::channel(64);
            let state = Arc::new(MockHttpState {
                requests: std::sync::Mutex::new(Vec::new()),
                tools: std::sync::Mutex::new(Vec::new()),
                unauthorized_initialize: AtomicBool::new(false),
                forbidden_initialize: AtomicBool::new(false),
                challenge_tools_once: AtomicBool::new(false),
                required_bearer: std::sync::Mutex::new(None),
                initial_stream_events: std::sync::Mutex::new(Vec::new()),
                resume_stream_events: std::sync::Mutex::new(Vec::new()),
                drop_first_stream: AtomicBool::new(false),
                stream_connections: AtomicU64::new(0),
                stream_tx,
            });
            let task_state = state.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        return;
                    };
                    let state = task_state.clone();
                    tokio::spawn(async move {
                        handle_mock_http(stream, state).await;
                    });
                }
            });
            Self {
                url: format!("http://{address}/mcp"),
                state,
                _task: task,
            }
        }

        fn set_tools(&self, tools: Vec<Value>) {
            *self.state.tools.lock().expect("mock tools lock") = tools;
        }

        fn challenge_tools_once(&self) {
            self.state
                .challenge_tools_once
                .store(true, Ordering::Release);
        }

        fn require_bearer(&self, token: &str) {
            *self.state.required_bearer.lock().expect("bearer lock") = Some(token.to_owned());
        }

        fn set_unauthorized_initialize(&self) {
            self.state
                .unauthorized_initialize
                .store(true, Ordering::Release);
        }

        fn set_forbidden_initialize(&self) {
            self.state
                .forbidden_initialize
                .store(true, Ordering::Release);
        }

        fn set_initial_stream_events(&self, events: Vec<MockStreamEvent>) {
            *self
                .state
                .initial_stream_events
                .lock()
                .expect("initial events lock") = events;
        }

        fn set_drop_first_stream(&self) {
            self.state.drop_first_stream.store(true, Ordering::Release);
        }

        fn send_stream_event(&self, event: MockStreamEvent) {
            let _ = self.state.stream_tx.send(event);
        }

        async fn wait_for_request<F>(&self, mut predicate: F) -> MockHttpRequest
        where
            F: FnMut(&MockHttpRequest) -> bool,
        {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let found = self
                        .state
                        .requests
                        .lock()
                        .expect("requests lock")
                        .iter()
                        .find(|request| predicate(request))
                        .cloned();
                    if let Some(request) = found {
                        return request;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("timed out waiting for mock request")
        }

        fn requests(&self) -> Vec<MockHttpRequest> {
            self.state.requests.lock().expect("requests lock").clone()
        }
    }

    async fn handle_mock_http(mut stream: TcpStream, state: Arc<MockHttpState>) {
        let Some(request) = read_mock_request(&mut stream).await else {
            return;
        };
        if request.method == "GET" {
            let receiver = state.stream_tx.subscribe();
            state.requests.lock().expect("requests lock").push(request);
            handle_mock_stream(&mut stream, &state, receiver).await;
            return;
        }
        let method = request.method.clone();
        state
            .requests
            .lock()
            .expect("requests lock")
            .push(request.clone());
        if method == "DELETE" {
            write_mock_response(&mut stream, 204, Vec::new(), b"").await;
            return;
        }
        let message = if request.body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&request.body).unwrap_or(Value::Null)
        };
        match message.get("method").and_then(Value::as_str) {
            Some("initialize") => {
                if state.unauthorized_initialize.load(Ordering::Acquire) {
                    write_mock_unauthorized(
                        &mut stream,
                        if state.forbidden_initialize.load(Ordering::Acquire) {
                            403
                        } else {
                            401
                        },
                    )
                    .await;
                    return;
                }
                let id = message.get("id").cloned().unwrap_or(Value::Null);
                write_mock_json(
                    &mut stream,
                    200,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": LATEST_PROTOCOL_VERSION,
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "mock", "version": "1.0"}
                        }
                    }),
                    Some(("mcp-session-id", "mock-session")),
                )
                .await;
            }
            Some("notifications/initialized") => {
                write_mock_response(&mut stream, 202, Vec::new(), b"").await;
            }
            Some("tools/list") => {
                if state.challenge_tools_once.swap(false, Ordering::AcqRel) {
                    write_mock_unauthorized(&mut stream, 401).await;
                    return;
                }
                let required = state.required_bearer.lock().expect("bearer lock").clone();
                if let Some(required) = required {
                    let expected = format!("Bearer {required}");
                    if request.header("authorization") != Some(expected.as_str()) {
                        write_mock_unauthorized(&mut stream, 401).await;
                        return;
                    }
                }
                let id = message.get("id").cloned().unwrap_or(Value::Null);
                let tools = state.tools.lock().expect("mock tools lock").clone();
                write_mock_json(
                    &mut stream,
                    200,
                    &json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools}}),
                    None,
                )
                .await;
            }
            Some(method) if message.get("id").is_some() => {
                let id = message.get("id").cloned().unwrap_or(Value::Null);
                write_mock_json(
                    &mut stream,
                    200,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32601, "message": format!("Method not found: {method}")}
                    }),
                    None,
                )
                .await;
            }
            _ => {
                // A client response to a server request, or another notification.
                write_mock_response(&mut stream, 202, Vec::new(), b"").await;
            }
        }
    }

    async fn handle_mock_stream(
        stream: &mut TcpStream,
        state: &MockHttpState,
        mut receiver: tokio::sync::broadcast::Receiver<MockStreamEvent>,
    ) {
        let connection = state.stream_connections.fetch_add(1, Ordering::AcqRel);
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n",
            )
            .await
            .expect("write mock SSE headers");
        stream.flush().await.expect("flush mock SSE headers");
        let events = if connection == 0 {
            state
                .initial_stream_events
                .lock()
                .expect("initial events lock")
                .clone()
        } else {
            state
                .resume_stream_events
                .lock()
                .expect("resume events lock")
                .clone()
        };
        for event in events {
            if write_mock_sse(stream, &event).await.is_err() {
                return;
            }
        }
        if connection == 0 && state.drop_first_stream.load(Ordering::Acquire) {
            let _ = stream.shutdown().await;
            return;
        }
        loop {
            match receiver.recv().await {
                Ok(event) => {
                    if write_mock_sse(stream, &event).await.is_err() {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    async fn read_mock_request(stream: &mut TcpStream) -> Option<MockHttpRequest> {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break position;
            }
            let count = stream.read(&mut chunk).await.ok()?;
            if count == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..count]);
        };
        let header_text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().expect("request line");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().expect("request method").to_owned();
        let path = parts.next().expect("request path").to_owned();
        let mut headers = BTreeMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let content_length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let body_start = header_end + 4;
        while buffer.len() < body_start + content_length {
            let count = stream.read(&mut chunk).await.ok()?;
            if count == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..count]);
        }
        Some(MockHttpRequest {
            method,
            path,
            headers,
            body: buffer[body_start..body_start + content_length].to_vec(),
        })
    }

    async fn write_mock_response(
        stream: &mut TcpStream,
        status: u16,
        headers: Vec<(&str, String)>,
        body: &[u8],
    ) {
        let reason = match status {
            200 => "OK",
            202 => "Accepted",
            204 => "No Content",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            500 => "Internal Server Error",
            _ => "Test Status",
        };
        let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str(&format!(
            "content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        ));
        stream
            .write_all(head.as_bytes())
            .await
            .expect("write mock response headers");
        stream
            .write_all(body)
            .await
            .expect("write mock response body");
        stream.flush().await.expect("flush mock response");
    }

    async fn write_mock_json(
        stream: &mut TcpStream,
        status: u16,
        value: &Value,
        extra: Option<(&str, &str)>,
    ) {
        let mut headers = vec![("content-type", "application/json".to_owned())];
        if let Some((name, value)) = extra {
            headers.push((name, value.to_owned()));
        }
        let body = serde_json::to_vec(value).expect("serialize mock JSON");
        write_mock_response(stream, status, headers, &body).await;
    }

    async fn write_mock_unauthorized(stream: &mut TcpStream, status: u16) {
        write_mock_response(
            stream,
            status,
            vec![
                ("content-type", "application/json".to_owned()),
                (
                    "www-authenticate",
                    "Bearer realm=\"mcp\", error=\"invalid_token\"".to_owned(),
                ),
            ],
            br#"{"error":"invalid_token"}"#,
        )
        .await;
    }

    async fn write_mock_sse(
        stream: &mut TcpStream,
        event: &MockStreamEvent,
    ) -> std::io::Result<()> {
        let data = serde_json::to_string(&event.value).expect("serialize mock SSE");
        let mut frame = String::new();
        if let Some(id) = &event.id {
            frame.push_str(&format!("id: {id}\n"));
        }
        frame.push_str(&format!("data: {data}\n\n"));
        stream.write_all(frame.as_bytes()).await?;
        stream.flush().await
    }

    fn http_server_config(url: &str) -> McpServerConfig {
        serde_json::from_value(json!({
            "type": "http",
            "url": url,
            "timeout": 5.0
        }))
        .expect("HTTP server config")
    }

    fn mock_tool(name: &str) -> Value {
        json!({
            "name": name,
            "description": format!("{name} tool"),
            "inputSchema": {"type": "object", "properties": {}}
        })
    }

    async fn wait_for_cached_tools(client: &McpClient, expected: &[Value]) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if client.cached_http_tools().as_deref() == Some(expected) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for cached tools");
    }

    async fn wait_for_log(client: &McpClient, needle: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if client.take_logs().iter().any(|line| line.contains(needle)) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for mock server log");
    }

    async fn wait_for_list_changes(client: &McpClient) -> McpListChanges {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut seen = McpListChanges::default();
            loop {
                let changes = client.take_list_changes();
                seen.tools |= changes.tools;
                seen.resources |= changes.resources;
                seen.prompts |= changes.prompts;
                if seen.resources && seen.prompts {
                    return seen;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for list-change notifications")
    }

    #[tokio::test]
    async fn http_auth_error_preserves_challenge_and_names_supported_sources() {
        let server = MockHttpServer::start().await;
        server.set_unauthorized_initialize();
        let error =
            match McpClient::connect("remote", &http_server_config(&server.url), Path::new("."))
                .await
            {
                Ok(_) => panic!("initialize must fail with 401"),
                Err(error) => error,
            };
        let auth = error
            .downcast_ref::<McpAuthRequiredError>()
            .expect("401 must be an auth-required error");
        assert_eq!(auth.status, reqwest::StatusCode::UNAUTHORIZED);
        assert_eq!(
            auth.www_authenticate.as_deref(),
            Some("Bearer realm=\"mcp\", error=\"invalid_token\"")
        );
        let message = format!("{error:#}");
        assert!(message.contains("WWW-Authenticate"), "{message}");
        assert!(message.contains("headers.Authorization"), "{message}");
        assert!(message.contains("auth.provider"), "{message}");
        assert!(message.contains("environment variable"), "{message}");
        assert!(message.contains("${MCP_TOKEN}"), "{message}");
    }

    #[tokio::test]
    async fn http_403_preserves_challenge_and_sets_needs_auth() {
        let server = MockHttpServer::start().await;
        server.set_unauthorized_initialize();
        server.set_forbidden_initialize();
        let client = McpHttpClient::connect("remote", &http_server_config(&server.url))
            .await
            .unwrap();
        let error = client
            .request("initialize", initialize_params())
            .await
            .expect_err("initialize must fail with 403");
        let auth = error
            .downcast_ref::<McpAuthRequiredError>()
            .expect("403 must be an auth-required error");
        assert_eq!(auth.status, reqwest::StatusCode::FORBIDDEN);
        assert_eq!(
            auth.www_authenticate.as_deref(),
            Some("Bearer realm=\"mcp\", error=\"invalid_token\"")
        );
        assert!(client.needs_auth());
        assert!(format!("{error:#}").contains("WWW-Authenticate"));
    }

    #[tokio::test]
    async fn manager_reports_needs_auth_with_actionable_diagnostic() {
        let server = MockHttpServer::start().await;
        server.set_unauthorized_initialize();
        let config = McpConfig::from_value(json!({
            "mcpServers": {
                "remote": {
                    "type": "http",
                    "url": server.url,
                    "exposure": "direct",
                    "timeout": 5.0
                }
            }
        }))
        .expect("MCP config");
        let mut manager = McpClientManager::new(config, PathBuf::from("."));
        manager.connect(PermissionMode::Allow, None).await.unwrap();
        assert_eq!(
            manager.server_states.get("remote"),
            Some(&McpServerState::NeedsAuth)
        );
        let diagnostics = manager.take_diagnostics().join("\n");
        assert!(
            diagnostics.contains("needs authentication"),
            "{diagnostics}"
        );
        assert!(diagnostics.contains("WWW-Authenticate"), "{diagnostics}");
        assert!(diagnostics.contains("auth.provider"), "{diagnostics}");
        assert!(
            diagnostics.contains("headers.Authorization"),
            "{diagnostics}"
        );
    }

    #[tokio::test]
    async fn http_401_refreshes_provider_token_and_retries_once() {
        let server = MockHttpServer::start().await;
        server.set_tools(vec![mock_tool("alpha")]);
        server.challenge_tools_once();
        server.require_bearer("fresh-token");
        let mut client = McpHttpClient::connect("remote", &http_server_config(&server.url))
            .await
            .unwrap();
        let refreshes = Arc::new(AtomicU64::new(0));
        let resolver_refreshes = refreshes.clone();
        client.auth_provider = Some(McpProviderAuth {
            provider: "test".to_owned(),
            resolver: Arc::new(move |_server, _provider| {
                let refreshes = resolver_refreshes.clone();
                Box::pin(async move {
                    refreshes.fetch_add(1, Ordering::AcqRel);
                    Ok((header::HeaderMap::new(), Some("fresh-token".to_owned())))
                })
            }),
        });
        client
            .last_token
            .lock()
            .expect("token lock")
            .replace("stale-token".to_owned());

        let tools = client.list_tools().await.expect("retry after refresh");
        assert_eq!(tools, vec![mock_tool("alpha")]);
        assert_eq!(refreshes.load(Ordering::Acquire), 1);
        assert!(!client.needs_auth());
        let tool_requests = server
            .requests()
            .into_iter()
            .filter(|request| {
                request
                    .json()
                    .get("method")
                    .and_then(Value::as_str)
                    .is_some_and(|method| method == "tools/list")
            })
            .collect::<Vec<_>>();
        assert_eq!(tool_requests.len(), 2, "one challenge and one retry");
        assert_eq!(
            tool_requests[0].header("authorization"),
            Some("Bearer stale-token")
        );
        assert_eq!(
            tool_requests[1].header("authorization"),
            Some("Bearer fresh-token")
        );
    }

    #[tokio::test]
    async fn http_stream_answers_server_requests_and_dispatches_notifications() {
        let server = MockHttpServer::start().await;
        server.set_tools(vec![mock_tool("alpha")]);
        server.set_initial_stream_events(vec![
            MockStreamEvent::new(
                Some("event-1"),
                json!({"jsonrpc":"2.0","id":"server-ping","method":"ping"}),
            ),
            MockStreamEvent::new(
                Some("event-2"),
                json!({"jsonrpc":"2.0","id":"server-roots","method":"roots/list"}),
            ),
            MockStreamEvent::new(
                Some("event-3"),
                json!({"jsonrpc":"2.0","id":"server-unknown","method":"sampling/createMessage","params":{}}),
            ),
            MockStreamEvent::new(
                Some("event-4"),
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/message",
                    "params": {"level": "warning", "logger": "mock", "data": "hello"}
                }),
            ),
            MockStreamEvent::new(
                Some("event-5"),
                json!({"jsonrpc":"2.0","method":"notifications/resources/list_changed"}),
            ),
            MockStreamEvent::new(
                Some("event-6"),
                json!({"jsonrpc":"2.0","method":"notifications/prompts/list_changed"}),
            ),
            MockStreamEvent::new(
                Some("event-7"),
                json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
            ),
        ]);
        let (client, _, _) =
            McpClient::connect("remote", &http_server_config(&server.url), Path::new("."))
                .await
                .unwrap();

        let ping = server
            .wait_for_request(|request| {
                request.method == "POST" && request.json().get("id") == Some(&json!("server-ping"))
            })
            .await;
        assert_eq!(ping.json()["result"], json!({}));
        let roots = server
            .wait_for_request(|request| {
                request.method == "POST" && request.json().get("id") == Some(&json!("server-roots"))
            })
            .await;
        assert_eq!(roots.json()["result"], json!({"roots": []}));
        let unknown = server
            .wait_for_request(|request| {
                request.method == "POST"
                    && request.json().get("id") == Some(&json!("server-unknown"))
            })
            .await;
        assert_eq!(unknown.json()["error"]["code"], json!(-32601));

        wait_for_log(&client, "hello").await;
        let changes = wait_for_list_changes(&client).await;
        assert!(changes.resources);
        assert!(changes.prompts);
        wait_for_cached_tools(&client, &[mock_tool("alpha")]).await;

        server.set_tools(vec![mock_tool("beta")]);
        server.send_stream_event(MockStreamEvent::new(
            Some("event-8"),
            json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
        ));
        wait_for_cached_tools(&client, &[mock_tool("beta")]).await;
    }

    #[tokio::test]
    async fn http_event_stream_resumes_with_last_event_id_without_poisoning_session() {
        let server = MockHttpServer::start().await;
        server.set_tools(vec![mock_tool("alpha")]);
        server.set_drop_first_stream();
        server.set_initial_stream_events(vec![MockStreamEvent::new(
            Some("event-1"),
            json!({"jsonrpc":"2.0","method":"notifications/resources/list_changed"}),
        )]);
        let (mut client, _, _) =
            McpClient::connect("remote", &http_server_config(&server.url), Path::new("."))
                .await
                .unwrap();
        server
            .wait_for_request(|request| request.method == "GET")
            .await;
        let resumed = server
            .wait_for_request(|request| {
                request.method == "GET" && request.header("last-event-id") == Some("event-1")
            })
            .await;
        assert_eq!(resumed.path, "/mcp");

        server.send_stream_event(MockStreamEvent::new(
            Some("event-2"),
            json!({"jsonrpc":"2.0","id":"resume-ping","method":"ping"}),
        ));
        let reply = server
            .wait_for_request(|request| {
                request.method == "POST" && request.json().get("id") == Some(&json!("resume-ping"))
            })
            .await;
        assert_eq!(reply.json()["result"], json!({}));
        assert_eq!(
            client.list_tools().await.expect("session still usable"),
            vec![mock_tool("alpha")]
        );
        assert!(!client.is_poisoned());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_answers_server_requests_and_dispatches_notifications() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("mock-mcp.sh");
        let log = directory.path().join("replies.log");
        fs::write(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"1.0"}}}'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":"srv-ping","method":"ping"}'
      IFS= read -r reply && printf '%s\n' "$reply" >> "$MOCK_LOG"
      printf '%s\n' '{"jsonrpc":"2.0","id":"srv-roots","method":"roots/list"}'
      IFS= read -r reply && printf '%s\n' "$reply" >> "$MOCK_LOG"
      printf '%s\n' '{"jsonrpc":"2.0","id":"srv-unknown","method":"sampling/createMessage","params":{}}'
      IFS= read -r reply && printf '%s\n' "$reply" >> "$MOCK_LOG"
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/message","params":{"level":"info","logger":"mock","data":"hello from stdio"}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/resources/list_changed"}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/prompts/list_changed"}'
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"echo","description":"echo tool","inputSchema":{"type":"object"}}]}}'
      ;;
  esac
done
"#,
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions).unwrap();
        let config: McpServerConfig = serde_json::from_value(json!({
            "command": "/bin/sh",
            "args": [script.to_str().unwrap()],
            "env": {"MOCK_LOG": log.to_str().unwrap()},
            "timeout": 5.0
        }))
        .unwrap();
        let mut client = McpStdioClient::connect("mock", &config, directory.path())
            .await
            .unwrap();
        let result = client
            .request("tools/list", json!({}))
            .await
            .expect("stdio tools/list");
        assert_eq!(result["tools"][0]["name"], json!("echo"));

        let replies = fs::read_to_string(&log).expect("mock server wrote replies");
        let replies = replies
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("reply is JSON"))
            .collect::<Vec<_>>();
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0]["id"], json!("srv-ping"));
        assert_eq!(replies[0]["result"], json!({}));
        assert_eq!(replies[1]["id"], json!("srv-roots"));
        assert_eq!(replies[1]["result"], json!({"roots": []}));
        assert_eq!(replies[2]["id"], json!("srv-unknown"));
        assert_eq!(replies[2]["error"]["code"], json!(-32601));

        let changes = client.take_list_changes();
        assert!(changes.tools);
        assert!(changes.resources);
        assert!(changes.prompts);
        assert!(
            client
                .take_logs()
                .iter()
                .any(|line| line.contains("hello from stdio"))
        );
    }
}
