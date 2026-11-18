//! MCP client used by the built-in tool dispatcher.
//!
//! User-level servers are configured in `~/.vanora/mcp.json` using the
//! standard `mcpServers` shape. Stdio and Streamable HTTP servers are supported.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fmt,
    future::Future,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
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
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const MAX_ERROR_MESSAGE_CHARS: usize = 500;
const MAX_TOOL_LIST_PAGES: usize = 100;
const MAX_RESOURCE_LIST_PAGES: usize = 1_000;
const MAX_AGGREGATED_RESOURCE_LIST_BYTES: usize = 1024 * 1024;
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

/// Owns the connected server processes for one agent session.
#[derive(Clone)]
pub(crate) struct McpClientManager {
    config: McpConfig,
    working_directory: PathBuf,
    clients: Vec<Arc<Mutex<McpClient>>>,
    client_configs: Vec<(String, McpServerConfig)>,
    definitions: Vec<ToolSpec>,
    exposures: HashMap<String, McpToolExposure>,
    routes: HashMap<String, (usize, String)>,
    resource_servers: Vec<usize>,
    namespace_descriptions: HashMap<String, String>,
    namespace_instructions: HashMap<String, String>,
    diagnostics: Vec<String>,
    connected: bool,
}

impl McpClientManager {
    pub(crate) fn new(config: McpConfig, working_directory: PathBuf) -> Self {
        Self {
            config,
            working_directory,
            clients: Vec::new(),
            client_configs: Vec::new(),
            definitions: Vec::new(),
            exposures: HashMap::new(),
            routes: HashMap::new(),
            resource_servers: Vec::new(),
            namespace_descriptions: HashMap::new(),
            namespace_instructions: HashMap::new(),
            diagnostics: Vec::new(),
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
        let mut clients = Vec::new();
        let mut client_configs = Vec::new();
        let mut definitions = Vec::new();
        let mut exposures = HashMap::new();
        let mut routes = HashMap::new();
        let mut resource_servers = Vec::new();
        let mut namespace_descriptions = HashMap::new();
        let mut namespace_instructions = HashMap::new();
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
            let (mut client, capabilities, instructions) =
                match McpClient::connect(server_name, config, &self.working_directory)
                    .await
                    .with_context(|| format!("connect MCP server {server_name:?}"))
                {
                    Ok(client) => client,
                    Err(error) => {
                        self.diagnostics
                            .push(format!("MCP server {server_name:?} skipped: {error:#}"));
                        continue;
                    }
                };
            let namespace = sanitize_name(server_name);
            if let Some(description) = config
                .description
                .as_deref()
                .map(str::trim)
                .filter(|description| !description.is_empty())
            {
                namespace_descriptions.insert(namespace.clone(), description.to_owned());
            }
            if let Some(instructions) = instructions
                .as_deref()
                .map(str::trim)
                .filter(|instructions| !instructions.is_empty())
            {
                namespace_instructions.insert(namespace, instructions.to_owned());
            }
            let tools = if capabilities.tools {
                match client
                    .list_tools()
                    .await
                    .with_context(|| format!("list tools from MCP server {server_name:?}"))
                {
                    Ok(tools) => tools,
                    Err(error) => {
                        self.diagnostics.push(format!(
                            "MCP tools from server {server_name:?} unavailable: {error:#}"
                        ));
                        if capabilities.resources {
                            Vec::new()
                        } else {
                            continue;
                        }
                    }
                }
            } else {
                Vec::new()
            };
            if !capabilities.tools && !capabilities.resources {
                continue;
            }
            let client_index = clients.len();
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
                if !tool.get("inputSchema").is_some_and(Value::is_object) {
                    return Some("tool inputSchema is missing or is not an object");
                }
                None
            });
            if let Some(reason) = malformed_tool {
                self.diagnostics.push(format!(
                    "MCP tools from server {server_name:?} unavailable: tools/list {reason}"
                ));
                if !capabilities.resources {
                    continue;
                }
            } else {
                for tool in tools {
                    let server_tool_name =
                        tool.get("name").and_then(Value::as_str).unwrap_or_default();
                    let exposure = tool_exposure_for(config, server_tool_name);
                    if exposure == McpToolExposure::Hidden {
                        continue;
                    }
                    let exposed_name =
                        unique_tool_name(server_name, server_tool_name, &mut used_names);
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
                        execution_mode: None,
                    });
                    exposures.insert(exposed_name.clone(), exposure);
                    routes.insert(exposed_name, (client_index, server_tool_name.to_owned()));
                }
            }
            if capabilities.resources && server_exposure != McpToolExposure::Hidden {
                resource_servers.push(client_index);
            }
            clients.push(Arc::new(Mutex::new(client)));
            client_configs.push((server_name.clone(), config.clone()));
        }

        self.clients = clients;
        self.client_configs = client_configs;
        self.definitions = definitions;
        self.exposures = exposures;
        self.routes = routes;
        self.resource_servers = resource_servers;
        self.namespace_descriptions = namespace_descriptions;
        self.namespace_instructions = namespace_instructions;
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
        self.connected = true;
        Ok(())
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

        let result = client
            .call_tool(
                &server_tool_name,
                Value::Object(arguments.clone()),
                cancellation,
            )
            .await;
        drop(client);
        if let Err(error) = &result
            && let Some(cancelled) = error.downcast_ref::<McpCallCancelled>()
        {
            return ToolResult::text(cancelled.to_string(), true);
        }
        match result {
            Ok(result) => {
                let mut tool_result = mcp_result_content(&result).await;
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
            client.protocol_version = Some(version.to_owned());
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
            Self::Http(_) => false,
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
        "capabilities": {},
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
        };
        Ok(client)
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
            self.read_response(id).await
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
            "params":{"name":name,"arguments":arguments}
        });
        let deadline = Instant::now() + self.timeout;
        let mut cancellation_guard = PoisonOnDrop::new(self.poisoned.clone());
        match timeout_at(deadline, self.write_message(&request)).await {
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
            result = timeout_at(deadline, self.read_response(id)) => match result {
                Ok(result) => CancellableWait::Completed(result),
                Err(_) => CancellableWait::TimedOut,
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
}

struct McpHttpClient {
    client: HttpClient,
    url: reqwest::Url,
    headers: header::HeaderMap,
    timeout: Duration,
    next_request_id: u64,
    session_id: Option<String>,
    protocol_version: Option<String>,
    needs_initialize: bool,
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
        let mut headers = header::HeaderMap::new();
        for (name, value) in &config.headers {
            let header_name =
                header::HeaderName::from_bytes(name.as_bytes()).with_context(|| {
                    format!("invalid HTTP header name {name:?} for MCP server {server_name:?}")
                })?;
            if matches!(
                header_name.as_str(),
                "mcp-session-id"
                    | "mcp-protocol-version"
                    | "host"
                    | "content-length"
                    | "transfer-encoding"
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
            if headers.insert(header_name.clone(), header_value).is_some() {
                bail!("duplicate HTTP header name {name:?} for MCP server {server_name:?}");
            }
        }
        // Do not forward configured credentials to a different origin through a redirect.
        let client = HttpClient::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("create MCP HTTP client")?;
        Ok(Self {
            client,
            url,
            headers,
            timeout,
            next_request_id: 1,
            session_id: None,
            protocol_version: None,
            needs_initialize: false,
        })
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id();
        let message = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        match timeout(self.timeout, async {
            if self.needs_initialize {
                self.reinitialize_session().await?;
            }
            self.request_with_recovery(&message, id).await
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
        if self.needs_initialize {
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
            "params":{"name":name,"arguments":arguments}
        });
        let deadline = Instant::now() + self.timeout;
        let outcome = {
            let mut request = Box::pin(self.request_with_recovery(&message, id));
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
                    result = timeout_at(deadline, &mut request) => match result {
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
            CancellableWait::Completed(Ok(Some(result))) => Ok(result),
            CancellableWait::Completed(Ok(None)) => {
                bail!("MCP HTTP response did not contain the requested JSON-RPC response")
            }
            CancellableWait::Completed(Err(error)) => Err(error),
        }
    }

    async fn notify(&mut self, method: &str) -> Result<()> {
        let message = json!({"jsonrpc":"2.0","method":method});
        match timeout(self.timeout, async {
            if self.needs_initialize {
                self.reinitialize_session().await?;
            }
            self.notify_with_recovery(&message).await
        })
        .await
        {
            Ok(result) => result.map(|_| ()),
            Err(_) => bail!(
                "MCP HTTP notification {method:?} timed out after {:.3} seconds",
                self.timeout.as_secs_f64()
            ),
        }
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        id
    }

    async fn request_with_recovery(&mut self, message: &Value, id: u64) -> Result<Option<Value>> {
        match self.post(message, Some(id)).await {
            Err(error) if error.downcast_ref::<McpSessionExpiredError>().is_some() => {
                self.reinitialize_session().await?;
                self.post(message, Some(id)).await
            }
            result => result,
        }
    }

    async fn notify_with_recovery(&mut self, message: &Value) -> Result<Option<Value>> {
        match self.post(message, None).await {
            Err(error) if error.downcast_ref::<McpSessionExpiredError>().is_some() => {
                self.reinitialize_session().await?;
                self.post(message, None).await
            }
            result => result,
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
            self.post(&notification, None),
        )
        .await
        {
            Ok(result) => result.map(|_| ()),
            Err(_) => bail!("MCP cancellation notification timed out after 1 second"),
        }
    }

    async fn reinitialize_session(&mut self) -> Result<()> {
        // A 404 is recoverable only for a request that carried this session. Start
        // a completely new protocol handshake without either stale negotiation header.
        self.session_id = None;
        self.protocol_version = None;
        self.needs_initialize = true;
        let initialize_id = self.next_id();
        let initialize = json!({
            "jsonrpc":"2.0",
            "id":initialize_id,
            "method":"initialize",
            "params":initialize_params()
        });
        let result = self
            .post(&initialize, Some(initialize_id))
            .await
            .context("reinitialize expired MCP HTTP session")?
            .context("MCP reinitialize response had no JSON-RPC result")?;
        let protocol_version = validate_initialize_result(&result)?.to_owned();
        self.protocol_version = Some(protocol_version);
        let initialized = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        self.post(&initialized, None)
            .await
            .context("send notifications/initialized after MCP HTTP session recovery")?;
        self.needs_initialize = false;
        Ok(())
    }

    async fn post(&mut self, message: &Value, expected_id: Option<u64>) -> Result<Option<Value>> {
        let body = serde_json::to_vec(message).context("encode MCP HTTP JSON-RPC message")?;
        if body.len() > MAX_MESSAGE_BYTES {
            bail!("MCP HTTP request exceeds {MAX_MESSAGE_BYTES} bytes");
        }
        let request_had_session = self.session_id.is_some();
        let mut headers = self.headers.clone();
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        if let Some(session_id) = &self.session_id {
            headers.insert(
                header::HeaderName::from_static("mcp-session-id"),
                header::HeaderValue::from_str(session_id)
                    .context("MCP server returned an invalid session id header")?,
            );
        }
        if let Some(protocol_version) = &self.protocol_version {
            headers.insert(
                header::HeaderName::from_static("mcp-protocol-version"),
                header::HeaderValue::from_str(protocol_version)
                    .context("invalid negotiated MCP protocol version")?,
            );
        }
        let mut response = self
            .client
            .post(self.url.clone())
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "send MCP Streamable HTTP request failed: {}",
                    error.without_url()
                )
            })?;
        if response.status().is_success()
            && let Some(session_id) = response.headers().get("mcp-session-id")
        {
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
            self.session_id = Some(session_id.to_owned());
        }
        if response.status() == reqwest::StatusCode::NOT_FOUND && request_had_session {
            let detail = format!("MCP HTTP request failed with status {}", response.status());
            return Err(anyhow::Error::new(McpSessionExpiredError { detail }));
        }
        if !response.status().is_success() {
            let status = response.status();
            let body = response_excerpt(&mut response, MAX_ERROR_BODY_BYTES).await;
            let detail = describe_http_error(status, &body);
            if status == reqwest::StatusCode::UNAUTHORIZED {
                return Err(McpHttpStatusError {
                    status,
                    detail: format!(
                        "{detail}; OAuth authentication is not implemented, configure static HTTP headers if supported by the server"
                    ),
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
            "text/event-stream" => read_sse_response(&mut response, expected_id).await,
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

async fn read_sse_response(response: &mut Response, expected_id: u64) -> Result<Option<Value>> {
    let mut total_bytes = 0usize;
    let mut line = Vec::new();
    let mut data = Vec::new();
    let mut data_line_count = 0usize;
    let mut event_name = None;
    let mut skip_leading_lf = false;
    while let Some(chunk) = response
        .chunk()
        .await
        .context("read MCP HTTP SSE response")?
    {
        total_bytes = total_bytes.saturating_add(chunk.len());
        if total_bytes > 16 * 1024 * 1024 {
            bail!("MCP HTTP SSE response exceeds 16 MiB");
        }
        for byte in chunk.iter().copied() {
            if skip_leading_lf {
                skip_leading_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if byte == b'\r' || byte == b'\n' {
                if let Some(result) = process_sse_line(
                    &line,
                    &mut data,
                    &mut data_line_count,
                    &mut event_name,
                    expected_id,
                )? {
                    return Ok(Some(result));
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
        && let Some(result) = process_sse_line(
            &line,
            &mut data,
            &mut data_line_count,
            &mut event_name,
            expected_id,
        )?
    {
        return Ok(Some(result));
    }
    if let Some(result) = dispatch_sse_event(
        &mut data,
        &mut data_line_count,
        &mut event_name,
        expected_id,
    )? {
        return Ok(Some(result));
    }
    Ok(None)
}

fn process_sse_line(
    line: &[u8],
    data: &mut Vec<u8>,
    data_line_count: &mut usize,
    event_name: &mut Option<String>,
    expected_id: u64,
) -> Result<Option<Value>> {
    if line.is_empty() {
        return dispatch_sse_event(data, data_line_count, event_name, expected_id);
    }
    let line = std::str::from_utf8(line).context("MCP SSE event contains invalid UTF-8")?;
    if line.starts_with(':') {
        return Ok(None);
    }
    let (field, mut value) = line
        .split_once(':')
        .map_or((line, ""), |(field, value)| (field, value));
    if let Some(stripped) = value.strip_prefix(' ') {
        value = stripped;
    }
    match field {
        "data" => {
            if *data_line_count > 0 {
                data.push(b'\n');
            }
            data.extend_from_slice(value.as_bytes());
            *data_line_count += 1;
            if data.len() > MAX_MESSAGE_BYTES {
                bail!("MCP HTTP SSE event exceeds {MAX_MESSAGE_BYTES} bytes");
            }
        }
        "event" => *event_name = Some(value.to_owned()),
        _ => {}
    }
    Ok(None)
}

fn dispatch_sse_event(
    data: &mut Vec<u8>,
    data_line_count: &mut usize,
    event_name: &mut Option<String>,
    expected_id: u64,
) -> Result<Option<Value>> {
    let event_name = event_name.take();
    if *data_line_count == 0
        || data.is_empty()
        || event_name.as_deref().is_some_and(|name| name != "message")
    {
        data.clear();
        *data_line_count = 0;
        return Ok(None);
    }
    let body = std::mem::take(data);
    *data_line_count = 0;
    let value: Value =
        serde_json::from_slice(&body).context("parse MCP HTTP SSE JSON-RPC event")?;
    parse_jsonrpc_response(&value, expected_id)
}

fn parse_jsonrpc_response(message: &Value, expected_id: u64) -> Result<Option<Value>> {
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        bail!("MCP server returned a message without jsonrpc=\"2.0\"");
    }
    if message.get("id").and_then(Value::as_u64) != Some(expected_id) {
        return Ok(None);
    }
    match (message.get("result"), message.get("error")) {
        (Some(result), None) => Ok(Some(result.clone())),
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
        if let Some(auth) = &server.auth {
            if auth.provider.trim().is_empty() {
                bail!("auth.provider must name a provider");
            }
            bail!(
                "MCP auth.provider is not implemented; provider-token authentication is unsupported, so configure static HTTP headers if the server accepts them"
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
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let mut text_parts = Vec::new();
    let mut image_values = Vec::new();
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
                let description = block
                    .get("description")
                    .and_then(Value::as_str)
                    .map(|description| format!(": {description}"))
                    .unwrap_or_default();
                push_mcp_text(
                    &mut text_parts,
                    &format!("[Resource {uri} \"{name}\"{description}]"),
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
        text_parts.push("MCP tool returned no content".to_owned());
    }
    let details = result
        .get("structuredContent")
        .map(|structured| serde_json::json!({"structuredContent": structured}));
    ToolResult {
        content: text_parts.join("\n"),
        is_error,
        content_blocks,
        details,
        usage: None,
        ordered_content: None,
        codemode_value: None,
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
    use std::fs;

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
        let error = validate_server("remote", remote).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("auth.provider is not implemented"),
            "unsupported provider auth was not reported: {error:#}"
        );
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
}
