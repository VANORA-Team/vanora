//! MCP client used by the built-in tool dispatcher.
//!
//! User-level servers are configured in `~/.vanora/mcp.json` using the
//! standard `mcpServers` shape. Stdio and Streamable HTTP servers are supported.

mod auth;
mod config_file;
mod protocol;
pub(super) mod stateless;
mod tools;
mod transport;

#[cfg(test)]
mod tests;

pub(crate) use self::tools::{mcp_is_text_mime_type, mcp_result_content};
use self::{
    protocol::McpAuthRequiredError,
    tools::{
        annotate_resource_server, is_mcp_app_resource, is_retryable_resource_http_error,
        mcp_resource_tool_definitions, mcp_result_content_for_tool, mcp_result_for_codemode,
        normalize_mcp_input_schema, omit_resource_icons, sanitize_name, server_may_expose_direct,
        tool_exposure_for, unique_tool_name, wider_resource_exposure,
    },
    transport::{McpCallCancelled, McpClient, configured_timeout, is_retryable_connect_error},
};
pub use config_file::McpConfigFile;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    sync::Mutex,
    time::{Instant, timeout_at},
};

use crate::runtime::{
    CancellationToken, ConstrainedSampling, InteractionClient, InteractionKind,
    InteractionResponse, PermissionDecision,
    model::ToolSpec,
    permissions::{
        Boundary, DecisionAction, McpOrigins, PermissionCall, SandboxMode, SessionPermissions,
        is_same_file,
    },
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
    /// Pi's top-level `autoEnableCodemode` switch. Built-in tool exposure is
    /// controlled by Vanora settings, so the manager reports when this is false.
    pub auto_enable_codemode: bool,
    invalid_servers: Vec<(String, String)>,
    project_config: Option<ProjectMcpConfig>,
    client_config: Option<ProjectMcpConfig>,
    diagnostics: Vec<String>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            servers: BTreeMap::new(),
            auto_enable_codemode: true,
            invalid_servers: Vec::new(),
            project_config: None,
            client_config: None,
            diagnostics: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct ProjectMcpConfig {
    path: PathBuf,
    from_client: bool,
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

impl ProjectMcpServerEntry {
    fn parse(value: &Value) -> Result<Self> {
        let server = value
            .as_object()
            .context("configuration entry must be an object")?;
        if !server.contains_key("command")
            && !server.contains_key("url")
            && !server.contains_key("type")
        {
            let overrides = serde_json::from_value(value.clone())
                .context("project overrides may only set enabled, exposure, or toolExposure")?;
            return Ok(Self::Override(overrides));
        }
        if server.contains_key("auth") {
            bail!(
                "project MCP entries cannot configure credentials with `auth`; configure credentials in the user MCP file"
            );
        }
        let mut parsed: McpServerConfig = serde_json::from_value(value.clone())?;
        parsed.from_project = true;
        Ok(Self::Defined(Box::new(parsed)))
    }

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
    let referenced_env = referenced_server_env_vars(server);
    json!({
        "name": name,
        "transport": if server.url.is_some() { "http" } else { "stdio" },
        "command": &server.command,
        "args": &server.args,
        "cwd": &server.cwd,
        "endpoint": server.url.as_deref().map(redacted_endpoint),
        "environmentVariableNames": server.env.keys().collect::<Vec<_>>(),
        "headerNames": server.headers.keys().collect::<Vec<_>>(),
        "referencedEnvironmentVariables": referenced_env,
    })
}

pub(super) fn referenced_env_vars(value: &str) -> Vec<String> {
    let mut vars = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        rest = &rest[start + 2..];
        let Some(end) = rest.find('}') else {
            break;
        };
        let name = &rest[..end];
        if !name.is_empty() {
            vars.push(name.to_owned());
        }
        rest = &rest[end + 1..];
    }
    vars
}

fn referenced_server_env_vars(server: &McpServerConfig) -> Vec<String> {
    let mut vars = std::collections::BTreeSet::new();
    for value in server.headers.values().chain(server.env.values()) {
        vars.extend(referenced_env_vars(value));
    }
    vars.into_iter().collect()
}

pub(super) fn is_sensitive_env_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "API_KEY"
            | "APIKEY"
            | "SECRET"
            | "TOKEN"
            | "PASSWORD"
            | "PASSWD"
            | "PRIVATE_KEY"
            | "CREDENTIALS"
            | "AUTHORIZATION"
            | "COOKIE"
            | "SSH_AUTH_SOCK"
            | "AWS_ACCESS_KEY_ID"
            | "AWS_SECRET_ACCESS_KEY"
            | "AWS_SESSION_TOKEN"
            | "GOOGLE_APPLICATION_CREDENTIALS"
    ) || [
        "_API_KEY",
        "_APIKEY",
        "_SECRET",
        "_SECRET_KEY",
        "_ACCESS_KEY",
        "_PRIVATE_KEY",
        "_TOKEN",
        "_PASSWORD",
        "_PASSWD",
        "_CREDENTIAL",
        "_CREDENTIALS",
        "_AUTH_TOKEN",
        "_SIGNING_KEY",
        "_ENCRYPTION_KEY",
        "_SESSION_KEY",
        "_BEARER",
    ]
    .iter()
    .any(|suffix| upper.ends_with(suffix))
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
    /// Use "auto" to negotiate, or "2026-07-28" to skip initialize.
    #[serde(default)]
    pub protocol: Option<String>,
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
    /// True when this server definition came from a project-local `.vanora/mcp.json`
    /// or editor overlay rather than user-level `~/.vanora/mcp.json`.
    #[serde(skip)]
    pub(crate) from_project: bool,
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
    pub(crate) fn clear_project_overlay(&mut self) {
        self.project_config = None;
        if self.client_config.take().is_some() {
            self.diagnostics.push(
                "Editor MCP servers were skipped because this Vanora workspace is not trusted."
                    .to_owned(),
            );
        }
    }

    /// Stage MCP servers supplied by an editor for this session. They use the
    /// project MCP approval path, and become available after authorization.
    pub fn stage_client_servers(
        &mut self,
        workspace: &Path,
        servers: BTreeMap<String, McpServerConfig>,
    ) -> Result<()> {
        if servers.is_empty() {
            return Ok(());
        }
        let mut namespaces = self
            .servers
            .keys()
            .chain(
                self.project_config
                    .iter()
                    .flat_map(|config| config.servers.keys()),
            )
            .map(|name| mcp_server_namespace(name))
            .collect::<HashSet<_>>();
        let mut staged = ProjectMcpConfig {
            path: workspace.to_path_buf(),
            from_client: true,
            servers: BTreeMap::new(),
            invalid_servers: Vec::new(),
        };
        for (name, mut server) in servers {
            server.from_project = true;
            validate_server(&name, &server)
                .with_context(|| format!("invalid editor MCP server {name:?}"))?;
            ensure!(
                namespaces.insert(mcp_server_namespace(&name)),
                "editor MCP server {name:?} conflicts with another configured server"
            );
            staged
                .servers
                .insert(name, ProjectMcpServerEntry::Defined(Box::new(server)));
        }
        self.client_config = Some(staged);
        Ok(())
    }

    /// Load the user MCP file. A missing file means that MCP is disabled.
    pub fn load_default() -> Result<Self> {
        let Some(path) = user_config_path() else {
            return Ok(Self::default());
        };
        Self::load_from_path(&path)
    }

    /// Load the user MCP file and record a project-local overlay for the
    /// configured working directory. The overlay is held until the runtime
    /// obtains permission to apply it, since a project file may start commands.
    pub fn load_for_project(project_dir: &Path) -> Result<Self> {
        Self::load_layers(
            user_config_path().as_deref(),
            project_config_path(project_dir),
        )
    }

    /// Load the user file and record the overlay of the project file at `path`.
    pub(crate) fn load_layers(user_path: Option<&Path>, path: PathBuf) -> Result<Self> {
        let mut config = match user_path {
            Some(user_path) => Self::load_from_path(user_path)?,
            None => Self::default(),
        };
        // A session in the home folder finds the user's own file here. It is no
        // project layer.
        if user_path.is_some_and(|user_path| is_same_file(user_path, &path)) {
            return Ok(config);
        }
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
            from_client: false,
            servers: BTreeMap::new(),
            invalid_servers: Vec::new(),
        };
        for (name, value) in servers {
            match ProjectMcpServerEntry::parse(value) {
                Ok(entry) => {
                    project.servers.insert(name.clone(), entry);
                }
                Err(error) => project
                    .invalid_servers
                    .push((name.clone(), format!("{error:#}"))),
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

fn user_config_path() -> Option<PathBuf> {
    let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"))?;
    Some(project_config_path(Path::new(&home)))
}

fn project_config_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".vanora").join("mcp.json")
}

/// Observable lifecycle state for one configured MCP server. Vanora surfaces
/// these through startup warnings.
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
    finished: tokio::sync::watch::Sender<()>,
    handle: Option<tokio::task::JoinHandle<Result<PreparedMcpServer>>>,
}

impl Drop for PendingConnect {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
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
    script_only: HashSet<String>,
    routes: HashMap<String, (usize, String)>,
    /// Where the session's permission rules look up what a route leads to.
    origins: McpOrigins,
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
            script_only: HashSet::new(),
            routes: HashMap::new(),
            origins: McpOrigins::default(),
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

    pub(crate) fn has_live_connections(&self) -> bool {
        !self.clients.is_empty()
            || !self
                .background_connects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
    }

    /// Close all connected MCP clients and cancel pending background connects.
    pub(crate) async fn close_all(&mut self) {
        let pending = std::mem::take(
            &mut *self
                .background_connects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for mut item in pending {
            if let Some(handle) = item.handle.take() {
                handle.abort();
            }
        }
        let clients = std::mem::take(&mut self.clients);
        for client in clients {
            let mut client = client.lock().await;
            client.close().await;
        }
        self.client_configs.clear();
        self.server_tools.clear();
        self.server_capabilities.clear();
        self.definitions.clear();
        self.exposures.clear();
        self.script_only.clear();
        self.routes.clear();
        self.resource_servers.clear();
    }

    pub(crate) async fn connect(
        &mut self,
        permissions: &SessionPermissions,
        interaction: Option<&InteractionClient>,
    ) {
        self.origins = permissions.mcp_origins.clone();
        self.publish_origins();
        if self.connected {
            self.finish_background_servers().await;
            self.sync_http_notifications().await;
            return;
        }
        self.diagnostics.append(&mut self.config.diagnostics);
        if !self.config.auto_enable_codemode {
            self.diagnostics.push(
                "MCP config sets autoEnableCodemode=false. Vanora controls built-in CodeMode through its tool exposure settings. Set individual MCP tools to hidden to remove them from script discovery and routing."
                    .to_owned(),
            );
        }
        let overlays = [
            self.config.project_config.take(),
            self.config.client_config.take(),
        ];
        for project in overlays.into_iter().flatten() {
            if let Err(error) = self
                .apply_project_config(project, permissions, interaction)
                .await
            {
                self.diagnostics.push(format!("{error:#}"));
            }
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
            let (finished, active) = tokio::sync::watch::channel(());
            let handle = tokio::spawn(async move {
                // A script can await the receiver closing without consuming
                // the session's join handle, even when the script is aborted.
                let _active = active;
                prepare_mcp_server(&task_name, &task_config, &working_directory)
                    .await
                    .with_context(|| format!("connect MCP server {task_name:?}"))
            });
            pending.push(PendingConnect {
                name,
                direct: server_may_expose_direct(config),
                finished,
                handle: Some(handle),
            });
        }

        // The first prompt waits only for servers whose tools must be declared
        // in its request, and not indefinitely. Everything else keeps connecting
        // in the background. Scripts can await individual namespaces.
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
        let mut script_only = HashSet::new();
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
                    let exposure = if tools::declarable_schema(&input_schema) {
                        exposure
                    } else {
                        if exposure != McpToolExposure::Codemode
                            && !self.script_only.contains(&exposed_name)
                        {
                            self.diagnostics.push(format!(
                                "MCP tool {exposed_name:?} is available only in CodeMode because its parameter names are not supported by all providers"
                            ));
                        }
                        script_only.insert(exposed_name.clone());
                        McpToolExposure::Codemode
                    };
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
        self.script_only = script_only;
        self.routes = routes;
        self.publish_origins();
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

    fn publish_origins(&self) {
        self.origins.extend(self.routes.keys().filter_map(|name| {
            let (server, tool) = self.tool_origin(name)?;
            Some((name.clone(), (server.to_owned(), tool.to_owned())))
        }));
    }

    /// Only announce servers that have passed project approval and can
    /// contribute an indirect tool to this session.
    pub(crate) fn pending_namespaces(&self, allowed: Option<&HashSet<String>>) -> Vec<String> {
        self.background_connects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|item| {
                let config = self.config.servers.get(&item.name)?;
                let namespace = sanitize_name(&item.name);
                let indirect = |exposure| {
                    matches!(
                        exposure,
                        McpToolExposure::Codemode | McpToolExposure::Deferred
                    )
                };
                let visible = if let Some(allowed) = allowed {
                    let prefix = format!("mcp__{namespace}__");
                    allowed
                        .iter()
                        .filter_map(|name| name.strip_prefix(&prefix))
                        .any(|tool| indirect(tool_exposure_for(config, tool)))
                } else {
                    indirect(
                        config
                            .tool_exposure
                            .get("*")
                            .copied()
                            .or(config.exposure)
                            .unwrap_or_default(),
                    ) || config.tool_exposure.values().copied().any(indirect)
                };
                visible.then_some(namespace)
            })
            .collect()
    }

    /// Only servers that passed project approval can enable discovery while connecting.
    pub(crate) fn pending_deferred(&self) -> bool {
        self.background_connects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|item| self.config.servers.get(&item.name))
            .any(|config| {
                config.exposure == Some(McpToolExposure::Deferred)
                    || config
                        .tool_exposure
                        .values()
                        .any(|e| *e == McpToolExposure::Deferred)
            })
    }

    /// A broad search only collects ready servers. Exact lookups share the
    /// namespace wait used by Code Mode, including on a restarted durable task.
    pub(crate) async fn prepare_discovery(&mut self, names: &[&str]) {
        let pending = self.pending_namespaces(None);
        if pending.is_empty() {
            return;
        }
        let waits = pending.iter().filter_map(|namespace| {
            let prefix = format!("mcp__{namespace}__");
            names
                .iter()
                .any(|name| name.starts_with(&prefix))
                .then(|| self.wait_for_namespace(namespace))
        });
        futures_util::future::join_all(waits).await;
        self.finish_background_servers().await;
    }

    /// A broad search passes an empty name and only collects ready servers.
    pub(crate) fn wait_for_namespace(&self, namespace: &str) -> impl Future<Output = ()> + use<> {
        let signal = self
            .background_connects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|item| sanitize_name(&item.name) == namespace)
            .map(|item| item.finished.clone());
        async move {
            if let Some(signal) = signal {
                let _ = tokio::time::timeout(Duration::from_secs(60), signal.closed()).await;
            }
        }
    }

    /// Collect finished background connections without blocking a prompt.
    pub(crate) async fn finish_background_servers(&mut self) -> bool {
        let mut remaining = Vec::new();
        let mut changed = false;
        let pending = std::mem::take(
            &mut *self
                .background_connects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for mut item in pending {
            if item.finished.is_closed()
                && let Some(handle) = item.handle.take()
            {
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
        changed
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
                    client.take_list_changes(),
                    client.cached_http_tools(),
                    client.take_logs(),
                    client.http_needs_auth(),
                )
            };
            let (http, list_changes, cached, logs, needs_auth) = snapshot;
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
                .is_some_and(|tools| *tools != self.server_tools[index]);
            if let Some(cached) = cached
                && cached_changed
            {
                self.server_tools[index] = cached;
                changed = true;
            }
            if list_changes.tools {
                let refreshed = if let Some(mut http) = http {
                    http.refresh_tools().await
                } else {
                    self.clients[index].lock().await.refresh_tools().await
                };
                match refreshed {
                    Ok(tools) => {
                        if tools != self.server_tools[index] {
                            self.server_tools[index] = tools;
                            changed = true;
                        }
                    }
                    Err(error) => {
                        // The server may have withdrawn a tool. Remove its route until a fresh list arrives.
                        changed |= !self.server_tools[index].is_empty();
                        self.server_tools[index].clear();
                        self.diagnostics.push(format!(
                            "MCP tools from server {:?} could not be refreshed: {error:#}",
                            self.client_configs[index].0
                        ));
                    }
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
        permissions: &SessionPermissions,
        interaction: Option<&InteractionClient>,
    ) -> Result<()> {
        if project.servers.is_empty() {
            self.push_project_config_errors(&project);
            return Ok(());
        }

        if permissions.effective_sandbox_mode() == SandboxMode::ReadOnly {
            let rejected = project
                .servers
                .iter()
                .filter_map(|(name, entry)| entry.starts_server().then_some(name.as_str()))
                .collect::<Vec<_>>();
            if !rejected.is_empty() {
                bail!(
                    "project MCP overlay {} was rejected in read-only mode because it would start or enable project servers: {}",
                    project.path.display(),
                    rejected.join(", ")
                );
            }
        } else {
            self.authorize_project_config(&project, permissions, interaction)
                .await?;
        }

        self.push_project_config_errors(&project);
        for (name, entry) in project.servers {
            match entry {
                ProjectMcpServerEntry::Defined(mut server) => {
                    server.from_project = true;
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

    async fn authorize_project_config(
        &self,
        project: &ProjectMcpConfig,
        permissions: &SessionPermissions,
        interaction: Option<&InteractionClient>,
    ) -> Result<()> {
        let servers = project
            .servers
            .iter()
            .map(|(name, entry)| entry.permission_summary(name, self.config.servers.get(name)))
            .collect::<Vec<_>>();
        let input = json!({
            "path": &project.path,
            "servers": servers,
            "message": if project.from_client {
                "Allow the editor to connect these MCP servers for this session?"
            } else {
                "Allow this project MCP configuration to change MCP tools and start its configured servers for this session?"
            },
        });
        let call = PermissionCall::new("project_mcp_configuration", &input);
        let once_only = permissions.rules.ask_match(&call).is_some();
        let decision = crate::runtime::permissions::decide_with_approval_kind(
            &call,
            &permissions.context(Boundary::OutsideSandbox),
            crate::runtime::permissions::ApprovalKind::ProjectMcp,
        );
        match decision.action {
            DecisionAction::Allow => return Ok(()),
            DecisionAction::Deny => bail!(
                "project MCP overlay {} was rejected: {}",
                project.path.display(),
                decision.reason
            ),
            DecisionAction::Ask | DecisionAction::Review => {}
        }

        // Trust in a project's MCP configuration remains an explicit human
        // decision even when automatic review is enabled for model tool calls.
        let interaction = interaction.with_context(|| {
            format!(
                "project MCP overlay {} requires approval ({}), but no interaction frontend is connected",
                project.path.display(),
                decision.reason
            )
        })?;
        match interaction
            .request(InteractionKind::Permission {
                tool_name: if project.from_client {
                    "editor MCP configuration"
                } else {
                    "project MCP configuration"
                }
                .to_owned(),
                reason: Some(format!(
                    "{} Permission policy: {}",
                    input["message"].as_str().unwrap_or_default(),
                    decision.reason
                )),
                prefix_rule: None,
                input,
                requested_by: None,
                owner_only: false,
                once_only,
            })
            .await
            .with_context(|| {
                format!(
                    "could not obtain permission for project MCP overlay {}",
                    project.path.display()
                )
            })? {
            InteractionResponse::Permission(
                PermissionDecision::AllowOnce | PermissionDecision::AllowSession,
            ) => Ok(()),
            InteractionResponse::Permission(PermissionDecision::Deny) => bail!(
                "project MCP overlay {} was denied; project-defined servers and overrides were not applied",
                project.path.display()
            ),
            InteractionResponse::Permission(
                PermissionDecision::AllowPrefix
                | PermissionDecision::AllowScopedOnce
                | PermissionDecision::AllowTurn
                | PermissionDecision::AllowResourcesSession,
            ) => {
                bail!("a shell-specific grant cannot approve project MCP configuration")
            }
            InteractionResponse::Answer(_) | InteractionResponse::Answers(_) => {
                bail!("project MCP permission request received a non-permission response")
            }
            InteractionResponse::Plan(_) => {
                bail!("project MCP permission request received a plan decision")
            }
            InteractionResponse::HostCoordination(_) => {
                bail!("project MCP permission request received a Host coordination response")
            }
        }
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

    /// Exposed names can collide after sanitizing server and tool names. Bind a
    /// discovery to the original route as well as the visible declaration.
    pub(crate) fn tool_origin(&self, name: &str) -> Option<(&str, &str)> {
        let (index, original) = self.routes.get(name)?;
        Some((&self.client_configs.get(*index)?.0, original))
    }

    /// Resolve the advertised result schema using the same exposed name as
    /// execution, including any suffix added to disambiguate a collision.
    pub(crate) fn output_schema(&self, name: &str) -> Option<&Value> {
        let (index, original_name) = self.routes.get(name)?;
        self.server_tools[*index]
            .iter()
            .find(|tool| tool["name"] == original_name.as_str())?
            .get("outputSchema")
            .filter(|schema| schema.is_object())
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

    pub(crate) fn is_indirect(&self, name: &str) -> bool {
        matches!(
            self.exposures.get(name),
            Some(McpToolExposure::Codemode | McpToolExposure::Deferred)
        )
    }

    /// MCP tools declared immediately to the model.
    pub(crate) fn direct_definitions(&self) -> Vec<ToolSpec> {
        self.definitions
            .iter()
            .filter(|tool| self.exposures.get(&tool.name) == Some(&McpToolExposure::Direct))
            .cloned()
            .collect()
    }

    /// Loading a search result declares it to the model. Keep tools whose
    /// schemas cannot be declared out of both new and restored search results.
    pub(crate) fn searchable_definitions(&self) -> Vec<ToolSpec> {
        self.definitions
            .iter()
            .filter(|tool| !self.script_only.contains(&tool.name))
            .filter(|tool| self.is_indirect(&tool.name))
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
        let prepared = self
            .definitions
            .iter()
            .find(|tool| tool.name == exposed_name)
            .map(|tool| {
                crate::runtime::tools::prepare_tool_arguments(&tool.input_schema, arguments)
            })
            .transpose();
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return crate::runtime::tools::argument_validation_result(exposed_name, error);
            }
        };
        let arguments = prepared.as_ref().unwrap_or(arguments);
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

fn validate_server_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_-".contains(character))
    {
        bail!("server name must use only ASCII letters, digits, '_' or '-'");
    }
    Ok(())
}

fn validate_server(name: &str, server: &McpServerConfig) -> Result<()> {
    validate_server_name(name)?;
    configured_timeout(server)?;
    if let Some(version) = server.protocol.as_deref()
        && !matches!(version, "auto" | stateless::VERSION)
    {
        bail!("unsupported MCP protocol {version:?}");
    }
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

/// The servers that a new session with these permissions starts without asking,
/// and the names of the project's servers that need approval first. Without
/// permissions, nothing of the project counts as approved.
pub(crate) async fn servers_started_unasked(
    config: McpConfig,
    working_directory: &Path,
    permissions: Option<&SessionPermissions>,
) -> (Vec<(String, McpServerConfig)>, Vec<String>) {
    let mut manager = McpClientManager::new(config, working_directory.to_path_buf());
    let mut needing_approval = Vec::new();
    if let Some(project) = manager.config.project_config.take() {
        let starting = project
            .servers
            .iter()
            .filter(|(_, entry)| entry.starts_server())
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        let approved = match permissions {
            Some(permissions) => manager
                .apply_project_config(project, permissions, None)
                .await
                .is_ok(),
            None => false,
        };
        if !approved {
            needing_approval = starting;
        }
    }
    let servers = std::mem::take(&mut manager.config.servers)
        .into_iter()
        .filter(|(name, server)| {
            server.enabled != Some(false) && validate_server(name, server).is_ok()
        })
        .collect();
    (servers, needing_approval)
}

/// Controlled, owner-initiated MCP connection test used by the local Core
/// administration API. It runs the same transport and protocol validation as
/// session startup and returns a structured result instead of leaking process
/// output.
pub(crate) async fn list_server_tools(
    config: &McpServerConfig,
    working_directory: &Path,
) -> anyhow::Result<Vec<serde_json::Value>> {
    validate_server("test", config)?;
    let connect = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        McpClient::connect("test", config, working_directory),
    )
    .await
    .map_err(|_| anyhow::anyhow!("MCP server connection timed out"))??;
    let (mut client, capabilities, _) = connect;
    let tools = if capabilities.tools {
        tokio::time::timeout(std::time::Duration::from_secs(15), client.list_tools())
            .await
            .map_err(|_| anyhow::anyhow!("MCP tools/list timed out"))??
    } else {
        Vec::new()
    };
    client.close().await;
    Ok(tools)
}

pub(crate) fn mcp_tool_name(server: &str, tool: &str, used: &mut HashSet<String>) -> String {
    tools::unique_tool_name(server, tool, used)
}

pub(crate) async fn test_server_connection(
    config: &McpServerConfig,
    working_directory: &Path,
) -> anyhow::Result<serde_json::Value> {
    let started = std::time::Instant::now();
    let result: anyhow::Result<Vec<String>> = async {
        let tools = list_server_tools(config, working_directory).await?;
        Ok(tools
            .into_iter()
            .filter_map(|tool| {
                tool.get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .collect())
    }
    .await;
    let latency_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    Ok(match result {
        Ok(tools) => serde_json::json!({
            "ok": true,
            "latencyMs": latency_ms,
            "toolCount": tools.len(),
            "tools": tools,
            "error": serde_json::Value::Null,
        }),
        Err(error) => serde_json::json!({
            "ok": false,
            "latencyMs": latency_ms,
            "toolCount": 0,
            "tools": [],
            "error": format!("{error:#}"),
        }),
    })
}
