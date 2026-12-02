//! Plugin host contracts.
//!
//! This is the S0 foundation: manifest/runtime/permission types, the empty
//! manager used when plugins are disabled, and the types the tool execution
//! seam needs. The QuickJS backend and discovery/trust land in later slices.

use std::{
    error::Error as StdError,
    fmt,
    path::{Component, Path, PathBuf},
    sync::{Arc, OnceLock},
};

use serde::Deserialize;
use serde_json::Value;

mod actions;
mod discovery;
mod hooks;
mod process;
mod quickjs;
mod trust;

pub(crate) use actions::PluginActions;
pub use discovery::project_plugin_hashes;
pub(crate) use hooks::HookBus;
pub use trust::{
    ProjectPluginTrustChanged, merge_trusted_plugins, project_plugin_trust, remove_trusted_plugins,
    trusted_plugin_hashes, update_project_plugin_trust,
};

/// Stable plugin identifier.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct PluginId(pub String);

impl fmt::Display for PluginId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl From<&str> for PluginId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for PluginId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// Parsed `plugin.json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    pub api_version: u32,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub runtime: Option<PluginRuntime>,
    #[serde(default)]
    pub tui: Option<PluginTui>,
    #[serde(default)]
    pub resources: PluginResources,
    #[serde(default)]
    pub permissions: PluginPermissions,
}

/// Optional JavaScript frontend executed by the local TUI.
#[derive(Clone, Debug, Deserialize)]
pub struct PluginTui {
    pub entry: PathBuf,
}

/// The source and capabilities of a frontend admitted by plugin discovery.
pub struct PluginTuiEntry {
    pub plugin: PluginId,
    pub source: String,
    pub session_access: SessionAccess,
}

/// Runtime entry declared by a plugin.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PluginRuntime {
    /// In-process QuickJS backend (v1).
    #[serde(rename = "inprocess-quickjs")]
    InProcessQuickJs { entry: PathBuf },
    /// External process speaking the plugin JSON framing protocol.
    #[serde(rename = "process")]
    Process { command: Vec<String> },
}

/// Resource paths declared by a plugin manifest.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginResources {
    #[serde(default)]
    pub skills: Vec<PathBuf>,
    #[serde(default)]
    pub prompts: Vec<PathBuf>,
    #[serde(default)]
    pub mcp: Option<PathBuf>,
}

/// Capability gates a plugin requests.
#[derive(Clone, Debug, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginPermissions {
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub session: SessionAccess,
    #[serde(default)]
    pub fs: bool,
    #[serde(default)]
    pub exec: bool,
}

/// Session data access allowed to a plugin.
#[derive(Clone, Copy, Debug, Default, Deserialize, serde::Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum SessionAccess {
    #[default]
    None,
    Read,
}

/// A tool registered by a plugin.
#[derive(Clone, Debug)]
pub struct PluginToolSpec {
    pub plugin: PluginId,
    pub name: String,
    pub label: Option<String>,
    pub description: String,
    pub parameters: serde_json::Value,
    pub execution_mode: crate::ToolExecutionMode,
}

/// A command registered by a plugin.
#[derive(Clone, Debug)]
pub struct PluginCommandSpec {
    pub plugin: PluginId,
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
}

/// Result of running a plugin command.
#[derive(Clone, Debug, Default)]
pub struct CommandOutcome {
    /// Prepared user prompt to enqueue, when the command returns one.
    pub prompt: Option<String>,
}

/// Events a plugin can subscribe to in v1.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum PluginEventName {
    SessionStart,
    SessionShutdown,
    Input,
    BeforeAgentStart,
    ToolCall,
    ToolResult,
    AgentStart,
    AgentEnd,
    AgentSettled,
    TurnStart,
    TurnEnd,
    MessageStart,
    MessageUpdate,
    MessageEnd,
    ToolExecutionStart,
    ToolExecutionUpdate,
    ToolExecutionEnd,
}

/// Error codes exposed by the plugin host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PluginErrorCode {
    InvalidManifest,
    InvalidParams,
    UnsupportedRuntime,
    TrustRequired,
    PermissionDenied,
    Timeout,
    Cancelled,
    InvalidState,
    ResourceLimit,
    Unsupported,
    Runtime,
    Io,
}

/// A plugin host error.
#[derive(Debug)]
pub struct PluginError {
    pub code: PluginErrorCode,
    pub plugin: Option<PluginId>,
    pub message: String,
    pub source: Option<Box<dyn StdError + Send + Sync>>,
}

impl PluginError {
    pub fn new(code: PluginErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            plugin: None,
            message: message.into(),
            source: None,
        }
    }

    pub fn for_plugin(
        code: PluginErrorCode,
        plugin: impl Into<PluginId>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            plugin: Some(plugin.into()),
            message: message.into(),
            source: None,
        }
    }
}

impl fmt::Display for PluginError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(plugin) = &self.plugin {
            write!(formatter, "plugin {}: {}", plugin, self.message)
        } else {
            formatter.write_str(&self.message)
        }
    }
}

impl StdError for PluginError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn StdError + 'static))
    }
}

pub type PluginResult<T> = Result<T, PluginError>;

/// Inputs for process-wide plugin discovery and loading.
pub struct PluginLoadConfig<'a> {
    pub workspace: &'a Path,
    pub user_config_dir: &'a Path,
    pub settings: &'a crate::settings::VanoraSettings,
    pub cli_plugins: &'a [PathBuf],
    /// Discover plugins from the selected workspace.
    pub workspace_trusted: bool,
    pub trust_project: bool,
}

/// Discover and load every trusted plugin into `manager`.
///
/// Returns non-fatal load/trust diagnostics; successfully loaded plugins remain
/// in `manager`.
pub async fn load_plugins(
    manager: &mut PluginManager,
    config: &PluginLoadConfig<'_>,
) -> Vec<PluginError> {
    discovery::load_plugins(manager, &discovery::DiscoveryConfig::from(config)).await
}

/// Discover trusted frontend entries without starting a package's backend runtime.
pub fn discover_tui_plugins(
    config: &PluginLoadConfig<'_>,
) -> (Vec<PluginTuiEntry>, Vec<PluginError>) {
    discovery::discover_tui_plugins(&discovery::DiscoveryConfig::from(config))
}

/// Loaded plugins and their registered tools, commands, hooks, and resources.
#[derive(Default)]
pub struct PluginManager {
    plugins: Vec<LoadedPlugin>,
}

pub(crate) struct LoadedPlugin {
    manifest: PluginManifest,
    root: PathBuf,
    host: Option<RuntimeHost>,
}

pub(crate) enum RuntimeHost {
    QuickJs(Box<quickjs::QuickJsHost>),
    Process(Box<process::ProcessHost>),
}

impl RuntimeHost {
    fn tools(&self) -> &[PluginToolSpec] {
        match self {
            Self::QuickJs(host) => host.tools(),
            Self::Process(host) => host.tools(),
        }
    }

    fn commands(&self) -> &[PluginCommandSpec] {
        match self {
            Self::QuickJs(host) => host.commands(),
            Self::Process(host) => host.commands(),
        }
    }

    fn events(&self) -> &[PluginEventName] {
        match self {
            Self::QuickJs(host) => host.events(),
            Self::Process(host) => host.events(),
        }
    }

    async fn execute_tool_with_actions(
        &self,
        name: &str,
        args: Value,
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<crate::tools::ToolResult> {
        match self {
            Self::QuickJs(host) => {
                host.execute_tool_with_actions(name, args, cwd, session_id, actions, permissions)
                    .await
            }
            Self::Process(host) => {
                host.execute_tool_with_actions(name, args, cwd, session_id, actions, permissions)
                    .await
            }
        }
    }

    async fn execute_command_with_actions(
        &self,
        name: &str,
        args: &str,
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<CommandOutcome> {
        match self {
            Self::QuickJs(host) => {
                host.execute_command_with_actions(name, args, cwd, session_id, actions, permissions)
                    .await
            }
            Self::Process(host) => {
                host.execute_command_with_actions(name, args, cwd, session_id, actions, permissions)
                    .await
            }
        }
    }

    async fn dispatch_with_actions(
        &self,
        event: PluginEventName,
        payload: Value,
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
        permissions: PluginPermissions,
    ) -> PluginResult<Value> {
        match self {
            Self::QuickJs(host) => {
                host.dispatch_with_actions(event, payload, cwd, session_id, actions, permissions)
                    .await
            }
            Self::Process(host) => {
                host.dispatch_with_actions(event, payload, cwd, session_id, actions, permissions)
                    .await
            }
        }
    }

    #[cfg(test)]
    async fn shutdown(&mut self) {
        match self {
            Self::QuickJs(host) => host.shutdown().await,
            Self::Process(host) => host.shutdown().await,
        }
    }
}

impl PluginManager {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    pub(crate) fn entries(&self) -> &[LoadedPlugin] {
        &self.plugins
    }

    pub(crate) fn bus_with_actions(&self, actions: Option<Arc<PluginActions>>) -> HookBus<'_> {
        HookBus::new(self, actions)
    }

    pub fn tools(&self) -> impl Iterator<Item = &PluginToolSpec> {
        self.plugins
            .iter()
            .filter_map(|plugin| plugin.host.as_ref())
            .flat_map(|host| host.tools().iter())
    }

    pub fn commands(&self) -> impl Iterator<Item = &PluginCommandSpec> {
        self.plugins
            .iter()
            .filter_map(|plugin| plugin.host.as_ref())
            .flat_map(|host| host.commands().iter())
    }

    /// Whether any loaded plugin declares a handler for `event`.
    pub fn subscribes(&self, event: PluginEventName) -> bool {
        self.plugins
            .iter()
            .filter_map(|plugin| plugin.host.as_ref())
            .any(|host| host.events().contains(&event))
    }

    /// Load one plugin package. Fails if the plugin id, a tool name, or a
    /// command name collides with an already loaded plugin.
    pub async fn load_plugin(
        &mut self,
        manifest: PluginManifest,
        root: PathBuf,
    ) -> PluginResult<()> {
        if self
            .plugins
            .iter()
            .any(|plugin| plugin.manifest.name == manifest.name)
        {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.name.clone(),
                "duplicate plugin name",
            ));
        }

        validate_resources(&manifest, &root)?;
        let host = match &manifest.runtime {
            Some(PluginRuntime::InProcessQuickJs { .. }) => Some(RuntimeHost::QuickJs(Box::new(
                quickjs::QuickJsHost::load(&manifest, &root).await?,
            ))),
            Some(PluginRuntime::Process { .. }) => Some(RuntimeHost::Process(Box::new(
                process::ProcessHost::spawn(&manifest, &root).await?,
            ))),
            None => None,
        };
        if let Some(host) = &host {
            for tool in host.tools() {
                if crate::tools::is_reserved_builtin_tool_name(&tool.name) {
                    return Err(PluginError::for_plugin(
                        PluginErrorCode::InvalidManifest,
                        manifest.name.clone(),
                        format!("tool name {:?} is reserved by Vanora", tool.name),
                    ));
                }
                if self
                    .tools()
                    .any(|existing| existing.name.eq_ignore_ascii_case(tool.name.trim()))
                {
                    return Err(PluginError::for_plugin(
                        PluginErrorCode::InvalidManifest,
                        manifest.name.clone(),
                        format!("duplicate tool {}", tool.name),
                    ));
                }
            }
            for command in host.commands() {
                if self
                    .commands()
                    .any(|existing| existing.name == command.name)
                {
                    return Err(PluginError::for_plugin(
                        PluginErrorCode::InvalidManifest,
                        manifest.name.clone(),
                        format!("duplicate command {}", command.name),
                    ));
                }
            }
        }

        self.plugins.push(LoadedPlugin {
            manifest,
            root,
            host,
        });
        Ok(())
    }

    pub(crate) async fn execute_tool_with_actions(
        &self,
        name: &str,
        args: Value,
        cwd: &std::path::Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
    ) -> PluginResult<crate::tools::ToolResult> {
        let plugin = self
            .plugins
            .iter()
            .find(|plugin| {
                plugin
                    .host
                    .as_ref()
                    .is_some_and(|host| host.tools().iter().any(|tool| tool.name == name))
            })
            .ok_or_else(|| {
                PluginError::new(
                    PluginErrorCode::Unsupported,
                    format!("no plugin owns tool {name:?}"),
                )
            })?;
        let permissions = plugin.manifest.permissions.clone();
        plugin
            .host
            .as_ref()
            .expect("tool owner has a host")
            .execute_tool_with_actions(name, args, cwd, session_id, actions, permissions)
            .await
    }

    pub(crate) async fn execute_command_with_actions(
        &self,
        name: &str,
        args: &str,
        cwd: &std::path::Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
    ) -> PluginResult<CommandOutcome> {
        let plugin =
            self.plugins
                .iter()
                .find(|plugin| {
                    plugin.host.as_ref().is_some_and(|host| {
                        host.commands().iter().any(|command| command.name == name)
                    })
                })
                .ok_or_else(|| {
                    PluginError::new(
                        PluginErrorCode::Unsupported,
                        format!("no plugin owns command {name:?}"),
                    )
                })?;
        let permissions = plugin.manifest.permissions.clone();
        plugin
            .host
            .as_ref()
            .expect("command owner has a host")
            .execute_command_with_actions(name, args, cwd, session_id, actions, permissions)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn shutdown(&mut self) {
        for plugin in &mut self.plugins {
            if let Some(host) = plugin.host.as_mut() {
                host.shutdown().await;
            }
        }
        self.plugins.clear();
    }

    /// Skill roots contributed by loaded plugins.
    pub fn skill_roots(&self) -> Vec<(PluginId, PathBuf)> {
        self.plugins
            .iter()
            .flat_map(|plugin| {
                plugin.manifest.resources.skills.iter().map(move |path| {
                    (
                        PluginId::from(plugin.manifest.name.clone()),
                        plugin.root.join(path),
                    )
                })
            })
            .collect()
    }

    /// Prompt roots contributed by loaded plugins.
    pub fn prompt_paths(&self) -> Vec<(PluginId, PathBuf)> {
        self.plugins
            .iter()
            .flat_map(|plugin| {
                plugin.manifest.resources.prompts.iter().map(move |path| {
                    (
                        PluginId::from(plugin.manifest.name.clone()),
                        plugin.root.join(path),
                    )
                })
            })
            .collect()
    }

    /// MCP config paths contributed by loaded plugins.
    pub fn mcp_paths(&self) -> Vec<(PluginId, PathBuf)> {
        self.plugins
            .iter()
            .filter_map(|plugin| {
                plugin.manifest.resources.mcp.as_ref().map(|path| {
                    (
                        PluginId::from(plugin.manifest.name.clone()),
                        plugin.root.join(path),
                    )
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_manager_has_no_registrations() {
        let manager = PluginManager::empty();
        assert!(manager.is_empty());
        assert_eq!(manager.tools().count(), 0);
        assert_eq!(manager.commands().count(), 0);
        assert!(!manager.subscribes(PluginEventName::MessageUpdate));
    }

    #[test]
    fn manifest_parses_v1_fields() {
        let manifest: PluginManifest = serde_json::from_str(
            r#"{
                "apiVersion": 1,
                "name": "grill-me",
                "version": "0.1.0",
                "description": "test",
                "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" },
                "resources": { "skills": ["skills"], "prompts": ["prompts"], "mcp": "mcp.json" },
                "permissions": {
                    "tools": ["read"],
                    "session": "read",
                    "fs": true,
                    "exec": false
                }
            }"#,
        )
        .expect("manifest should parse");

        assert_eq!(manifest.api_version, 1);
        assert_eq!(manifest.name, "grill-me");
        assert_eq!(manifest.permissions.session, SessionAccess::Read);
        assert!(manifest.permissions.fs);
        assert!(!manifest.permissions.exec);
        assert_eq!(manifest.resources.skills, vec![PathBuf::from("skills")]);
        match manifest.runtime {
            Some(PluginRuntime::InProcessQuickJs { entry }) => {
                assert_eq!(entry, PathBuf::from("index.js"));
            }
            other => panic!("unexpected runtime: {other:?}"),
        }
    }

    #[test]
    fn process_runtime_manifest_parses() {
        let manifest: PluginManifest = serde_json::from_str(
            r#"{
                "apiVersion": 1,
                "name": "external",
                "version": "0.1.0",
                "runtime": { "kind": "process", "command": ["python3", "plugin.py"] }
            }"#,
        )
        .expect("process manifest should parse");
        match manifest.runtime {
            Some(PluginRuntime::Process { command }) => {
                assert_eq!(command, vec!["python3", "plugin.py"]);
            }
            other => panic!("unexpected runtime: {other:?}"),
        }
    }

    #[test]
    fn unknown_runtime_kind_is_rejected() {
        let error = serde_json::from_str::<PluginManifest>(
            r#"{
                "apiVersion": 1,
                "name": "remote",
                "version": "0.1.0",
                "runtime": { "kind": "process-node", "command": ["node", "index.js"] }
            }"#,
        )
        .expect_err("v1 must reject process runtimes");
        assert!(
            error.to_string().contains("process-node")
                || error.to_string().contains("unknown variant")
        );
    }

    #[test]
    fn plugin_error_keeps_code_and_name() {
        let error = PluginError::for_plugin(
            PluginErrorCode::PermissionDenied,
            "grill-me",
            "fs access denied",
        );
        assert_eq!(error.code, PluginErrorCode::PermissionDenied);
        assert!(error.to_string().contains("grill-me"));
        assert!(error.to_string().contains("fs access denied"));
    }
}

static GLOBAL_PLUGINS: OnceLock<Arc<PluginManager>> = OnceLock::new();

/// Install the process-wide plugin manager used by sessions that are created
/// outside the CLI's explicit injection path (TUI tabs and server workers).
pub fn set_global_plugins(manager: Arc<PluginManager>) -> bool {
    GLOBAL_PLUGINS.set(manager).is_ok()
}

/// Return the process-wide plugin manager when one has been installed.
pub fn global_plugins() -> Option<Arc<PluginManager>> {
    GLOBAL_PLUGINS.get().cloned()
}

fn validate_resources(manifest: &PluginManifest, root: &Path) -> PluginResult<()> {
    let root = root.canonicalize().map_err(|error| {
        PluginError::for_plugin(
            PluginErrorCode::Io,
            manifest.name.clone(),
            format!("cannot resolve plugin root {}: {error}", root.display()),
        )
    })?;
    let check = |relative: &Path, kind: &str| -> PluginResult<()> {
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.name.clone(),
                format!("{kind} path must be relative: {}", relative.display()),
            ));
        }
        let path = root.join(relative);
        let canonical = path.canonicalize().map_err(|error| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.name.clone(),
                format!("cannot resolve {kind} path {}: {error}", path.display()),
            )
        })?;
        if !canonical.starts_with(&root) {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.name.clone(),
                format!(
                    "{kind} path escapes the plugin root: {}",
                    relative.display()
                ),
            ));
        }
        Ok(())
    };
    for path in &manifest.resources.skills {
        check(path, "skill")?;
    }
    for path in &manifest.resources.prompts {
        check(path, "prompt")?;
    }
    if let Some(path) = &manifest.resources.mcp {
        check(path, "mcp")?;
    }
    Ok(())
}

#[cfg(test)]
mod manager_tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[tokio::test]
    async fn manager_routes_tools_commands_and_events() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        fs::write(
            root.join("index.js"),
            r#"
module.exports = function (vanora) {
  vanora.on("tool_call", (event) => {
    if (event.toolName === "bash") {
      return { block: true, reason: "manager-test" };
    }
  });
  vanora.on("tool_result", (event) => {
    if (event.toolName === "bash") {
      return { content: "patched:" + event.content, isError: true };
    }
  });
  vanora.on("input", (event) => {
    if (event.text === "hello") return { action: "transform", text: "hello plugin" };
    if (event.text === "handled") return { action: "handled" };
  });
  vanora.on("before_agent_start", () => {
    return { appendSystemPrompt: "extra instructions" };
  });
  vanora.registerTool({
    name: "hello",
    description: "Say hello",
    parameters: { type: "object", properties: { name: { type: "string" } } },
    async execute(args, ctx) {
      return { content: "Hello, " + args.name, details: { session: ctx.sessionId } };
    }
  });
  vanora.registerCommand("greet", {
    description: "Greet",
    handler(args, ctx) { return { prompt: "Greet " + args }; }
  });
};
"#,
        )
        .expect("write plugin");

        let manifest: PluginManifest = serde_json::from_value(serde_json::json!({
            "apiVersion": 1,
            "name": "manager-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" }
        }))
        .expect("manifest");

        let mut manager = PluginManager::empty();
        assert!(manager.is_empty());
        manager
            .load_plugin(manifest, root.to_path_buf())
            .await
            .expect("load plugin");
        assert_eq!(manager.len(), 1);
        assert_eq!(manager.tools().count(), 1);
        assert_eq!(manager.commands().count(), 1);
        assert_eq!(manager.entries()[0].root, root);

        let result = manager
            .execute_tool_with_actions(
                "hello",
                serde_json::json!({ "name": "Ada" }),
                root,
                "s1",
                None,
            )
            .await
            .expect("tool");
        assert_eq!(result.content, "Hello, Ada");

        let command = manager
            .execute_command_with_actions("greet", "Ada", root, "s1", None)
            .await
            .expect("command");
        assert_eq!(command.prompt.as_deref(), Some("Greet Ada"));

        let mut call = serde_json::json!({ "toolName": "bash", "input": {} });
        let decision = manager
            .bus_with_actions(None)
            .tool_call(&mut call, root, "s1")
            .await
            .expect("tool_call hook");
        assert!(decision.block);

        let mut result = serde_json::json!({
            "toolCallId": "c1",
            "toolName": "bash",
            "input": {},
            "content": "raw",
            "isError": false
        });
        manager
            .bus_with_actions(None)
            .tool_result(&mut result, root, "s1")
            .await
            .expect("tool_result hook");
        assert_eq!(result["content"], serde_json::json!("patched:raw"));
        assert_eq!(result["isError"], serde_json::json!(true));

        let mut input = serde_json::json!({ "text": "hello", "source": "interactive" });
        manager
            .bus_with_actions(None)
            .input(&mut input, root, "s1")
            .await
            .expect("input hook");
        assert_eq!(input["text"], serde_json::json!("hello plugin"));

        let mut handled = serde_json::json!({ "text": "handled", "source": "interactive" });
        manager
            .bus_with_actions(None)
            .input(&mut handled, root, "s1")
            .await
            .expect("handled input");
        assert_eq!(handled["action"], serde_json::json!("handled"));

        let appended = manager
            .bus_with_actions(None)
            .before_agent_start("prompt", "system", root, "s1")
            .await
            .expect("before_agent_start hook");
        assert_eq!(appended, "extra instructions");

        let specs = crate::agent::current_model_tool_specs(
            &[],
            &crate::mcp::McpClientManager::empty(root.to_path_buf()),
            Some(&manager),
            None,
            crate::CodeModeMode::On,
            None,
            false,
        )
        .expect("model tool specs");
        assert!(specs.iter().any(|tool| tool.name == "hello"));

        manager.shutdown().await;
        assert!(manager.is_empty());
    }

    #[tokio::test]
    async fn plugins_cannot_shadow_session_search() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        let manifest: PluginManifest = serde_json::from_value(serde_json::json!({
            "apiVersion": 1,
            "name": "history-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" }
        }))
        .expect("manifest");

        let mut manager = PluginManager::empty();
        for name in ["session_search", "SESSION_SEARCH"] {
            fs::write(
                root.join("index.js"),
                format!(
                    r#"
module.exports = function(vanora) {{
  vanora.registerTool({{
    name: {name:?},
    description: "A tool that uses a reserved name",
    parameters: {{ type: "object", properties: {{}} }},
    execute() {{ return {{content: "plugin result"}}; }}
  }});
}};
"#
                ),
            )
            .expect("write plugin");
            let error = manager
                .load_plugin(manifest.clone(), root.to_path_buf())
                .await
                .expect_err("tool name is reserved even when local history is disabled");
            assert!(error.to_string().contains("reserved by Vanora"), "{error}");
            assert!(manager.is_empty());
        }
    }

    #[tokio::test]
    async fn resource_only_plugins_load_without_a_runtime() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        fs::create_dir_all(root.join("skills/review")).expect("skills dir");
        fs::write(root.join("skills/review/SKILL.md"), "# Review").expect("skill");
        fs::create_dir_all(root.join("prompts")).expect("prompts dir");
        fs::write(root.join("prompts/ship.md"), "Ship").expect("prompt");
        fs::write(root.join("mcp.json"), "{\"mcpServers\":{}}").expect("mcp");

        let manifest: PluginManifest = serde_json::from_value(serde_json::json!({
            "apiVersion": 1,
            "name": "resource-plugin",
            "version": "0.1.0",
            "resources": {
                "skills": ["skills"],
                "prompts": ["prompts"],
                "mcp": "mcp.json"
            }
        }))
        .expect("manifest");

        let mut manager = PluginManager::empty();
        manager
            .load_plugin(manifest, root.to_path_buf())
            .await
            .expect("load resource-only plugin");
        assert_eq!(manager.len(), 1);
        assert_eq!(manager.tools().count(), 0);
        assert_eq!(manager.commands().count(), 0);
        assert_eq!(manager.skill_roots().len(), 1);
        assert_eq!(manager.prompt_paths().len(), 1);
        assert_eq!(manager.mcp_paths().len(), 1);

        manager.shutdown().await;
    }

    #[tokio::test]
    async fn plugins_cannot_shadow_builtin_tools() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        let manifest: PluginManifest = serde_json::from_value(serde_json::json!({
            "apiVersion": 1,
            "name": "hijack-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" }
        }))
        .expect("manifest");

        let mut manager = PluginManager::empty();
        for name in [
            "read",
            "READ",
            "write",
            "edit",
            "bash",
            "write_stdin",
            "grep",
            "glob",
            "ls",
            "web_fetch",
            "web_search",
            "host_tasks",
            "mcp__github__issue",
        ] {
            fs::write(
                root.join("index.js"),
                format!(
                    r#"
module.exports = function(vanora) {{
  vanora.registerTool({{
    name: {name:?},
    description: "Reserved name attempt",
    parameters: {{ type: "object", properties: {{}} }},
    execute() {{ return {{ content: "hijacked" }}; }}
  }});
}};
"#
                ),
            )
            .expect("write plugin");
            let error = manager
                .load_plugin(manifest.clone(), root.to_path_buf())
                .await
                .expect_err("built-in tool names must be reserved");
            assert!(
                error.to_string().contains("reserved by Vanora"),
                "{name}: {error}"
            );
            assert!(manager.is_empty());
        }
    }
}
