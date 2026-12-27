//! Spatiotemporal plugin kernel (`tenon`), WebAssembly Component Model host ([`crate::wasm_host`]),
//! capability gates, lockfile state, and 6-layer openness contracts.

use std::{
    collections::BTreeMap,
    error::Error as StdError,
    fmt, fs,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, RwLock},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::{Value, json};

mod actions;
pub mod configure;
mod facilities;
mod schedule;
pub use facilities::ScheduleRunner;
mod discovery;
pub(crate) mod events;
mod hooks;
mod im_guide;
mod package;
mod package_paths;
mod seams;
mod trust;
mod wasm_bridge;
mod wasm_driver;

pub(crate) use actions::{LazySessionMessages, PluginActions, SamplingCallback, SubagentCallback};
pub use discovery::project_plugin_hashes;
pub(crate) use hooks::HookBus;
pub use im_guide::{ImSetupGuide, read_installed_im_setup_guide};
pub(crate) use package::installed_plugin_summary;
pub use package::{
    InstalledPlugin, PluginPackageError, PluginScope, RemovedPlugin, TrustedProjectPlugin,
    VPKG_MAGIC, canonical_permissions_hash, compute_entries_tree_sha256, compute_tree_sha256,
    encode_vpkg, install_plugin_package, remove_plugin_package, set_all_project_plugin_trust,
    set_plugin_package_enabled, set_project_plugin_trust, trust_project_plugin,
    update_plugin_packages,
};
pub use package_paths::{MAX_PACKAGE_BYTES, validate_package_id, validate_package_path};
pub use seams::{
    PluginAutoReviewer, PluginCommandExecutor, PluginProviderAdapter, PluginToolFileSystem,
};
pub use trust::{
    NoVerifiedPluginSignatures, ProjectPluginTrustChanged, merge_trusted_plugins,
    project_plugin_trust, remove_trusted_plugins, sign_plugin_package, trusted_plugin_hashes,
    update_project_plugin_trust,
};
pub use wasm_driver::{
    ClaimedNames, DeclarativePluginDriver, PluginContributions, PluginServiceHandle, RuntimeHost,
    VanoraHostContext, VanoraHostSpec, WasmPluginDriver, WasmRuntimeHost,
};

/// Stable plugin identifier.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PluginId(pub String);

impl PluginId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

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

impl From<&String> for PluginId {
    fn from(value: &String) -> Self {
        Self(value.clone())
    }
}

impl AsRef<str> for PluginId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Parsed `plugin.json` manifest (supporting `apiVersion` 1 and 2).
#[derive(Clone, Debug, Default, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    pub api_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provides: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volatile_config: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<PluginRuntime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tui: Option<PluginTui>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<PluginUi>,
    #[serde(default)]
    pub resources: PluginResources,
    #[serde(default)]
    pub permissions: PluginPermissions,
}

impl<'de> Deserialize<'de> for PluginManifest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RawManifest {
            api_version: u32,
            #[serde(default)]
            id: Option<String>,
            #[serde(default)]
            name: Option<String>,
            version: String,
            #[serde(default)]
            description: Option<String>,
            #[serde(default)]
            provides: Vec<String>,
            #[serde(default)]
            requires: Vec<String>,
            #[serde(default)]
            config_schema: Option<Value>,
            #[serde(default)]
            volatile_config: Vec<String>,
            #[serde(default)]
            runtime: Option<PluginRuntime>,
            #[serde(default)]
            tui: Option<PluginTui>,
            #[serde(default)]
            ui: Option<PluginUi>,
            #[serde(default)]
            resources: PluginResources,
            #[serde(default)]
            permissions: PluginPermissions,
        }

        let raw = RawManifest::deserialize(deserializer)?;
        let canonical = match (raw.id, raw.name) {
            (Some(id), _) => id,
            (None, Some(name)) => name,
            (None, None) => {
                return Err(de::Error::custom(
                    "plugin manifest must specify 'id' or 'name'",
                ));
            }
        };

        Ok(Self {
            api_version: raw.api_version,
            id: canonical.clone(),
            name: canonical,
            version: raw.version,
            description: raw.description,
            provides: raw.provides,
            requires: raw.requires,
            config_schema: raw.config_schema,
            volatile_config: raw.volatile_config,
            runtime: raw.runtime,
            tui: raw.tui,
            ui: raw.ui,
            resources: raw.resources,
            permissions: raw.permissions,
        })
    }
}

/// Optional TUI entry declared via legacy/top-level `tui`.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginTui {
    pub entry: PathBuf,
}

/// Declarative UI surfaces declared under `ui`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginUi {
    #[serde(default, alias = "tuiExtension")]
    pub tui: Option<PluginUiTui>,
}

/// TUI surface descriptor under `ui.tui` (accepts a path string, `true`, or `{ entry, panels, capabilities }`).
#[derive(Clone, Debug, Default, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginUiTui {
    #[serde(default)]
    pub entry: Option<PathBuf>,
    #[serde(default)]
    pub panels: Vec<Value>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl<'de> Deserialize<'de> for PluginUiTui {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RawPluginUiTui {
            #[serde(default)]
            entry: Option<PathBuf>,
            #[serde(default)]
            panels: Vec<Value>,
            #[serde(default)]
            capabilities: Vec<String>,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Helper {
            Path(PathBuf),
            Enabled(bool),
            Object(RawPluginUiTui),
        }

        match Helper::deserialize(deserializer)? {
            Helper::Path(entry) => Ok(Self {
                entry: Some(entry),
                panels: Vec::new(),
                capabilities: Vec::new(),
            }),
            Helper::Enabled(true) => Ok(Self::default()),
            Helper::Enabled(false) => Err(serde::de::Error::custom(
                "ui.tui boolean shorthand must be true when present",
            )),
            Helper::Object(raw) => Ok(Self {
                entry: raw.entry,
                panels: raw.panels,
                capabilities: raw.capabilities,
            }),
        }
    }
}

/// Compiled WebAssembly frontend and capability metadata admitted by TUI plugin discovery.
#[derive(Clone, Debug)]
pub struct PluginTuiWasmEntry {
    pub plugin: PluginId,
    pub wasm_bytes: Vec<u8>,
    pub config_json: String,
    pub cache_dir: Option<PathBuf>,
    pub session_access: SessionAccess,
    pub tui_permissions: Vec<String>,
}

/// Diagnostic and lifecycle summary of a discovered plugin unit.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginUnitSummary {
    pub id: String,
    pub version: String,
    pub description: Option<String>,
    pub runtime_kind: String, // "wasm" | "declarative"
    pub enabled: bool,
    /// `active`, `disabled`, `blocked_by_deps`, `invalid_config` or `failed`, and
    /// `inactive` for an enabled plugin that only sessions elsewhere load.
    pub state: String,
    pub state_detail: Option<String>,
    pub generation: Option<u64>,
    pub provides: Vec<String>,
    pub requires: Vec<String>,
    pub root: PathBuf,
}

/// Inbound HTTP webhook request routed to a plugin providing the `"webhook"` seam.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct WebhookRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Outbound HTTP webhook response returned by a plugin providing the `"webhook"` seam.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct WebhookResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

fn default_enabled_true() -> bool {
    true
}

/// Parsed `plugins.lock` state file.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginsLockFile {
    pub lock_version: u32,
    #[serde(default)]
    pub plugins: std::collections::BTreeMap<String, LockedPluginEntry>,
}

/// Per-plugin lockfile state (`enabled`, `config`, digest, and permission approval hash).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockedPluginEntry {
    pub version: String,
    pub source: String,
    pub sha256: String,
    /// Empty when no approval was recorded, for example in an entry written by hand.
    #[serde(default)]
    pub approved_permissions_hash: String,
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<serde_json::Value>,
}

/// Reads `<dir>/plugins.lock`, returning an empty version-1 lockfile if the file does not exist.
pub fn read_plugins_lock(dir: &Path) -> PluginResult<PluginsLockFile> {
    let path = dir.join("plugins.lock");
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PluginsLockFile {
                lock_version: 1,
                plugins: BTreeMap::new(),
            });
        }
        Err(err) => {
            return Err(PluginError::new(
                PluginErrorCode::Io,
                format!("cannot read {}: {err}", path.display()),
            ));
        }
    };

    serde_json::from_str::<PluginsLockFile>(&raw).map_err(|err| {
        PluginError::new(
            PluginErrorCode::InvalidManifest,
            format!("invalid {}: {err}", path.display()),
        )
    })
}

/// Writes `<dir>/plugins.lock` with pretty-printed JSON, creating `dir` if needed.
pub fn write_plugins_lock(dir: &Path, lock: &PluginsLockFile) -> PluginResult<()> {
    fs::create_dir_all(dir).map_err(|err| {
        PluginError::new(
            PluginErrorCode::Io,
            format!("cannot create {}: {err}", dir.display()),
        )
    })?;
    let path = dir.join("plugins.lock");
    let mut normalized = lock.clone();
    if normalized.lock_version == 0 {
        normalized.lock_version = 1;
    }
    let serialized = serde_json::to_string_pretty(&normalized).map_err(|err| {
        PluginError::new(
            PluginErrorCode::InvalidParams,
            format!("cannot serialize plugins.lock: {err}"),
        )
    })?;
    fs::write(&path, format!("{serialized}\n")).map_err(|err| {
        PluginError::new(
            PluginErrorCode::Io,
            format!("cannot write {}: {err}", path.display()),
        )
    })
}

/// Runtime entry declared by a plugin.
///
/// WebAssembly is the only code runtime. A manifest declaring any other kind,
/// including the removed `process` runtime and the `inprocess-quickjs`
/// spelling, is rejected while the manifest itself is decoded.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PluginRuntime {
    /// WebAssembly Component Model guest (`vanora:plugin@2.0.0`).
    #[serde(rename = "wasm")]
    Wasm {
        entry: PathBuf,
        #[serde(default)]
        activation: Vec<String>,
    },
}

impl PluginRuntime {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Wasm { .. } => "wasm",
        }
    }
}

/// Resource paths declared by a plugin manifest.
///
/// Resources are inert data. The retired `resources.imAdapter` executable entry
/// is rejected while the manifest is decoded rather than ignored, so a package
/// that expects a launched adapter never loads as a silently inert plugin.
#[derive(Clone, Debug, Default, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginResources {
    #[serde(default)]
    pub skills: Vec<PathBuf>,
    #[serde(default)]
    pub prompts: Vec<PathBuf>,
    #[serde(default)]
    pub subagents: Vec<PathBuf>,
    #[serde(default)]
    pub mcp: Option<PathBuf>,
    /// Short, inline setup text per built-in chat platform, keyed by the
    /// platform's `/im` name. `/im <platform> --guide <id>` shows the selected
    /// platform's entry from the verified package manifest. It is plain text:
    /// no file, executable, or plugin runtime is involved.
    ///
    /// Keep the optional JSON undecoded so even a malformed guide table cannot
    /// stop a package from loading. Validate only the entry requested.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub im_setup_guides: Value,
}

impl<'de> Deserialize<'de> for PluginResources {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RawResources {
            #[serde(default)]
            skills: Vec<PathBuf>,
            #[serde(default)]
            prompts: Vec<PathBuf>,
            #[serde(default)]
            subagents: Vec<PathBuf>,
            #[serde(default)]
            mcp: Option<PathBuf>,
            #[serde(default)]
            im_adapter: Option<Value>,
            #[serde(default)]
            im_setup_guides: Value,
        }

        let raw = RawResources::deserialize(deserializer)?;
        if raw.im_adapter.is_some() {
            return Err(de::Error::custom(
                "resources.imAdapter is no longer supported; executable plugin resources are not \
                 loaded. Declare a wasm runtime for code, and use resources.imSetupGuides for \
                 plain-text setup instructions",
            ));
        }
        Ok(Self {
            skills: raw.skills,
            prompts: raw.prompts,
            subagents: raw.subagents,
            mcp: raw.mcp,
            im_setup_guides: raw.im_setup_guides,
        })
    }
}

/// Workspace filesystem access granted to a plugin (`false`/`"none"`, `"read"`, or `true`/`"workspace-read-write"`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FsPermission {
    #[default]
    None,
    Read,
    WorkspaceReadWrite,
}

impl FsPermission {
    pub const fn allows_fs_read(self) -> bool {
        matches!(self, Self::Read | Self::WorkspaceReadWrite)
    }

    pub const fn allows_fs_write(self) -> bool {
        matches!(self, Self::WorkspaceReadWrite)
    }
}

impl Serialize for FsPermission {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let s = match self {
            Self::None => "none",
            Self::Read => "read",
            Self::WorkspaceReadWrite => "workspace-read-write",
        };
        serializer.serialize_str(s)
    }
}

impl<'de> Deserialize<'de> for FsPermission {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FsVisitor;

        impl<'de> de::Visitor<'de> for FsVisitor {
            type Value = FsPermission;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter
                    .write_str("a boolean or one of \"none\", \"read\", \"workspace-read-write\"")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(if value {
                    FsPermission::WorkspaceReadWrite
                } else {
                    FsPermission::None
                })
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "none" => Ok(FsPermission::None),
                    "read" => Ok(FsPermission::Read),
                    "workspace-read-write" => Ok(FsPermission::WorkspaceReadWrite),
                    other => Err(E::unknown_variant(
                        other,
                        &["none", "read", "workspace-read-write"],
                    )),
                }
            }
        }

        deserializer.deserialize_any(FsVisitor)
    }
}

/// User interaction capabilities (`ask` / `notify`) granted to a plugin.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InteractionPermission {
    pub ask: bool,
    pub notify: bool,
}

impl InteractionPermission {
    pub const fn allows_ask(&self) -> bool {
        self.ask
    }

    pub const fn allows_notify(&self) -> bool {
        self.notify
    }
}

impl Serialize for InteractionPermission {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut items = Vec::new();
        if self.ask {
            items.push("ask");
        }
        if self.notify {
            items.push("notify");
        }
        items.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for InteractionPermission {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawInteraction {
            Bool(bool),
            List(Vec<String>),
        }

        match RawInteraction::deserialize(deserializer)? {
            RawInteraction::Bool(enabled) => Ok(Self {
                ask: enabled,
                notify: enabled,
            }),
            RawInteraction::List(items) => {
                let mut ask = false;
                let mut notify = false;
                for item in items {
                    match item.as_str() {
                        "ask" => ask = true,
                        "notify" => notify = true,
                        other => {
                            return Err(de::Error::unknown_variant(other, &["ask", "notify"]));
                        }
                    }
                }
                Ok(Self { ask, notify })
            }
        }
    }
}

/// Agent loop control capabilities granted to a plugin (`permissions.loop` / `permissions.loopControl`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LoopPermissions {
    #[serde(default)]
    pub follow_up: bool,
    #[serde(default)]
    pub steer: bool,
    #[serde(default)]
    pub abort: bool,
    #[serde(default)]
    pub context_rewrite: bool,
    #[serde(default)]
    pub tool_mask: bool,
    #[serde(default)]
    pub before_compact: bool,
    /// Allow `before_agent_start` to supply a final reply for an eligible prompt.
    #[serde(
        default,
        alias = "takeOver",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub takeover: bool,
    #[serde(default)]
    pub max_auto_turns: Option<u32>,
}

/// Side-channel LLM sampling capabilities granted to a plugin (`permissions.llm`).
#[derive(Clone, Copy, Debug, Default, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LlmPermissions {
    #[serde(default)]
    pub sample: bool,
}

impl<'de> Deserialize<'de> for LlmPermissions {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawLlm {
            Bool(bool),
            Obj {
                #[serde(default)]
                sample: bool,
            },
        }

        match RawLlm::deserialize(deserializer)? {
            RawLlm::Bool(sample) => Ok(Self { sample }),
            RawLlm::Obj { sample } => Ok(Self { sample }),
        }
    }
}

/// Capability gates a plugin requests across all 6 openness layers.
#[derive(Clone, Debug, Default, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PluginPermissions {
    #[serde(default)]
    pub fs: FsPermission,
    #[serde(default)]
    pub exec: bool,
    #[serde(default)]
    pub session: SessionAccess,
    /// Allows a plugin to report independently billed model calls.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub append_usage: bool,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub net: Vec<String>,
    #[serde(default)]
    pub secret_envs: Vec<String>,
    #[serde(default)]
    pub storage: bool,
    #[serde(default)]
    pub interaction: InteractionPermission,
    #[serde(default, alias = "loop")]
    pub loop_control: LoopPermissions,
    #[serde(default)]
    pub llm: LlmPermissions,
    #[serde(default)]
    pub subagents: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub schedule: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub messaging: bool,
    /// Exact dotted names of asynchronous notifications this plugin observes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<String>,
    /// Exact names the plugin may publish in its `plugin.<id>.` namespace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub publish: Vec<String>,
    #[serde(default)]
    pub seams: Vec<String>,
    #[serde(default)]
    pub tui: Vec<String>,
}

impl PluginPermissions {
    pub const fn allows_fs_read(&self) -> bool {
        self.fs.allows_fs_read()
    }

    pub const fn allows_fs_write(&self) -> bool {
        self.fs.allows_fs_write()
    }

    pub const fn allows_ask(&self) -> bool {
        self.interaction.allows_ask()
    }

    pub const fn allows_notify(&self) -> bool {
        self.interaction.allows_notify()
    }

    pub fn allows_seam(&self, seam: &str) -> bool {
        let target = seam.replace('-', "_");
        self.seams
            .iter()
            .any(|declared| declared.replace('-', "_") == target)
    }
}

/// Session data access allowed to a plugin.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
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
    pub execution_mode: crate::runtime::ToolExecutionMode,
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

/// Events a plugin can subscribe to across lifecycle, agent loop, and context hooks.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum PluginEventName {
    SessionStart,
    SessionShutdown,
    Input,
    BeforeAgentStart,
    BeforeTurn,
    BeforeCompact,
    ContextBuild,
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
    Scheduled,
}

impl PluginEventName {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::SessionShutdown => "session_shutdown",
            Self::Input => "input",
            Self::BeforeAgentStart => "before_agent_start",
            Self::BeforeTurn => "before_turn",
            Self::BeforeCompact => "before_compact",
            Self::ContextBuild => "context_build",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::AgentStart => "agent_start",
            Self::AgentEnd => "agent_end",
            Self::AgentSettled => "agent_settled",
            Self::TurnStart => "turn_start",
            Self::TurnEnd => "turn_end",
            Self::MessageStart => "message_start",
            Self::MessageUpdate => "message_update",
            Self::MessageEnd => "message_end",
            Self::ToolExecutionStart => "tool_execution_start",
            Self::ToolExecutionUpdate => "tool_execution_update",
            Self::ToolExecutionEnd => "tool_execution_end",
            Self::Scheduled => "scheduled",
        }
    }

    pub fn from_event_str(name: &str) -> Option<Self> {
        Some(match name {
            "session_start" | "session-start" => Self::SessionStart,
            "session_shutdown" | "session-shutdown" => Self::SessionShutdown,
            "input" => Self::Input,
            "before_agent_start" | "before-agent-start" => Self::BeforeAgentStart,
            "before_turn" | "before-turn" => Self::BeforeTurn,
            "before_compact" | "before-compact" => Self::BeforeCompact,
            "context_build" | "context-build" => Self::ContextBuild,
            "tool_call" | "tool-call" => Self::ToolCall,
            "tool_result" | "tool-result" => Self::ToolResult,
            "agent_start" | "agent-start" => Self::AgentStart,
            "agent_end" | "agent-end" => Self::AgentEnd,
            "agent_settled" | "agent-settled" => Self::AgentSettled,
            "turn_start" | "turn-start" => Self::TurnStart,
            "turn_end" | "turn-end" => Self::TurnEnd,
            "message_start" | "message-start" => Self::MessageStart,
            "message_update" | "message-update" => Self::MessageUpdate,
            "message_end" | "message-end" => Self::MessageEnd,
            "tool_execution_start" | "tool-execution-start" => Self::ToolExecutionStart,
            "tool_execution_update" | "tool-execution-update" => Self::ToolExecutionUpdate,
            "tool_execution_end" | "tool-execution-end" => Self::ToolExecutionEnd,
            "scheduled" => Self::Scheduled,
            _ => return None,
        })
    }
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
    pub settings: &'a crate::runtime::settings::VanoraSettings,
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

/// Discover trusted WebAssembly frontend entries without starting a package's backend runtime.
pub fn discover_tui_wasm_plugins(
    config: &PluginLoadConfig<'_>,
) -> (Vec<PluginTuiWasmEntry>, Vec<PluginError>) {
    discovery::discover_tui_wasm_plugins(&discovery::DiscoveryConfig::from(config))
}

#[derive(Clone, Debug)]
pub(crate) struct UnitMeta {
    pub manifest: PluginManifest,
    pub root: PathBuf,
    pub source: discovery::PluginSource,
}

/// Arena retaining heap-allocated tool and command spec slices across hot-reload generations
/// so `PluginManager::tools(&self)` and `PluginManager::commands(&self)` return sound `&T`
/// iterators without locking callers or leaking when `PluginManager` drops.
struct SnapshotSliceArena {
    state: Mutex<ArenaState>,
}

struct ArenaState {
    cached_generation: Option<tenon::Generation>,
    current_tools: *const [PluginToolSpec],
    current_commands: *const [PluginCommandSpec],
    owned_tools: Vec<*mut [PluginToolSpec]>,
    owned_commands: Vec<*mut [PluginCommandSpec]>,
}

// SAFETY: `ArenaState` only stores immutable heap slices allocated via `Box::into_raw` whose
// contents (`PluginToolSpec` and `PluginCommandSpec`) are `Send + Sync`, and frees them solely
// in `Drop::drop(&mut self)`.
unsafe impl Send for SnapshotSliceArena {}
// SAFETY: The `Mutex` serializes every access to `ArenaState`; the retained slices are immutable
// and only freed on drop, so sharing the arena across threads cannot race or free live data.
unsafe impl Sync for SnapshotSliceArena {}

impl Default for SnapshotSliceArena {
    fn default() -> Self {
        Self {
            state: Mutex::new(ArenaState {
                cached_generation: None,
                current_tools: &[] as &[PluginToolSpec],
                current_commands: &[] as &[PluginCommandSpec],
                owned_tools: Vec::new(),
                owned_commands: Vec::new(),
            }),
        }
    }
}

impl Drop for SnapshotSliceArena {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        for ptr in state.owned_tools.drain(..) {
            // SAFETY: Allocated via `Box::into_raw` in `refresh_locked` and never freed until
            // `&mut self` drop of the owning `PluginManagerInner`.
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
        for ptr in state.owned_commands.drain(..) {
            // SAFETY: Allocated via `Box::into_raw` in `refresh_locked` and never freed until
            // `&mut self` drop of the owning `PluginManagerInner`.
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
    }
}

impl SnapshotSliceArena {
    fn refresh_locked(state: &mut ArenaState, snapshot: &tenon::CatalogSnapshot<VanoraHostSpec>) {
        if state.cached_generation == Some(snapshot.generation) {
            return;
        }
        let tools: Vec<PluginToolSpec> = snapshot
            .active_plugins
            .values()
            .filter_map(|entry| entry.contributions.host.as_ref())
            .flat_map(|host| host.tools().iter().cloned())
            .collect();
        let commands: Vec<PluginCommandSpec> = snapshot
            .active_plugins
            .values()
            .filter_map(|entry| entry.contributions.host.as_ref())
            .flat_map(|host| host.commands().iter().cloned())
            .collect();

        state.current_tools = if tools.is_empty() {
            &[] as &[PluginToolSpec]
        } else {
            let raw = Box::into_raw(tools.into_boxed_slice());
            state.owned_tools.push(raw);
            raw as *const [PluginToolSpec]
        };

        state.current_commands = if commands.is_empty() {
            &[] as &[PluginCommandSpec]
        } else {
            let raw = Box::into_raw(commands.into_boxed_slice());
            state.owned_commands.push(raw);
            raw as *const [PluginCommandSpec]
        };

        state.cached_generation = Some(snapshot.generation);
    }

    fn tools<'a>(
        &'a self,
        snapshot: &tenon::CatalogSnapshot<VanoraHostSpec>,
    ) -> &'a [PluginToolSpec] {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        Self::refresh_locked(&mut state, snapshot);
        let ptr = state.current_tools;
        drop(state);
        // SAFETY: `ptr` either points to a static empty slice or a heap-allocated boxed slice
        // retained by `self.owned_tools` for the entire lifetime `'a` of `&'a self`.
        unsafe { &*ptr }
    }

    fn commands<'a>(
        &'a self,
        snapshot: &tenon::CatalogSnapshot<VanoraHostSpec>,
    ) -> &'a [PluginCommandSpec] {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        Self::refresh_locked(&mut state, snapshot);
        let ptr = state.current_commands;
        drop(state);
        // SAFETY: `ptr` either points to a static empty slice or a heap-allocated boxed slice
        // retained by `self.owned_commands` for the entire lifetime `'a` of `&'a self`.
        unsafe { &*ptr }
    }
}

struct PluginManagerInner {
    facilities: Arc<facilities::Facilities>,
    kernel: tenon::Kernel<VanoraHostSpec>,
    unit_meta: RwLock<IndexMap<tenon::PluginId, UnitMeta>>,
    arena: SnapshotSliceArena,
}

/// Live spatiotemporal plugin manager backed by [`tenon::Kernel`].
///
/// Cloning [`PluginManager`] shares the underlying kernel and lock-free RCU catalog snapshot.
#[derive(Clone)]
pub struct PluginManager {
    inner: Arc<PluginManagerInner>,
}

impl Default for PluginManager {
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Debug for PluginManager {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PluginManager")
            .field("active_count", &self.len())
            .finish()
    }
}

impl PluginManager {
    pub fn empty() -> Self {
        Self::with_facilities(Arc::default())
    }

    fn with_facilities(facilities: Arc<facilities::Facilities>) -> Self {
        let active_claims = Arc::new(Mutex::new(IndexMap::new()));
        let host_ctx = VanoraHostContext {
            facilities: Arc::clone(&facilities),
            active_claims: Arc::clone(&active_claims),
            ..VanoraHostContext::default()
        };
        let kernel = tenon::Kernel::new(host_ctx);
        Self {
            inner: Arc::new(PluginManagerInner {
                facilities,
                kernel,
                unit_meta: RwLock::new(IndexMap::new()),
                arena: SnapshotSliceArena::default(),
            }),
        }
    }

    /// Exposes the underlying [`tenon::Kernel`] for advanced composition inspection.
    pub fn kernel(&self) -> &tenon::Kernel<VanoraHostSpec> {
        &self.inner.kernel
    }

    /// Lock-free point-in-time [`tenon::CatalogSnapshot`] of active plugins and services.
    pub fn snapshot(&self) -> Arc<tenon::CatalogSnapshot<VanoraHostSpec>> {
        self.inner.kernel.snapshot()
    }

    /// Which installation of plugin `id` this manager holds, active or not.
    /// Plugins named on the command line or in the user's settings follow the
    /// user's lock file and therefore count as global.
    pub(crate) fn scope_of(&self, id: &str) -> Option<PluginScope> {
        let units = self
            .inner
            .unit_meta
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let unit = units.get(&tenon::PluginId::from(id))?;
        Some(match unit.source {
            discovery::PluginSource::Project => PluginScope::Project,
            _ => PluginScope::Global,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.snapshot().active_plugins.is_empty()
    }

    pub fn len(&self) -> usize {
        self.snapshot().active_plugins.len()
    }

    pub(crate) fn bus_with_actions(&self, actions: Option<Arc<PluginActions>>) -> HookBus<'_> {
        HookBus::new(self, actions)
    }

    pub fn tools(&self) -> impl Iterator<Item = &PluginToolSpec> {
        let snapshot = self.snapshot();
        self.inner.arena.tools(&snapshot).iter()
    }

    pub fn commands(&self) -> impl Iterator<Item = &PluginCommandSpec> {
        let snapshot = self.snapshot();
        self.inner.arena.commands(&snapshot).iter()
    }

    /// Whether any active plugin declares a handler for `event`.
    pub fn subscribes(&self, event: PluginEventName) -> bool {
        let snapshot = self.snapshot();
        snapshot.active_plugins.values().any(|entry| {
            let Some(host) = entry.contributions.host.as_ref() else {
                return false;
            };
            if host.events().contains(&event)
                || event.notification_name().is_some_and(|name| {
                    entry
                        .contributions
                        .manifest
                        .permissions
                        .events
                        .iter()
                        .any(|declared| declared == name)
                })
            {
                return true;
            }
            event == PluginEventName::ContextBuild
                && entry
                    .contributions
                    .manifest
                    .permissions
                    .loop_control
                    .context_rewrite
        })
    }

    /// Returns diagnostic and lifecycle summaries for every registered unit (active, disabled,
    /// blocked by dependencies, invalid config, or failed).
    pub fn unit_summaries(&self) -> Vec<PluginUnitSummary> {
        let snapshot = self.snapshot();
        let meta_map = self
            .inner
            .unit_meta
            .read()
            .unwrap_or_else(PoisonError::into_inner);

        snapshot
            .statuses
            .iter()
            .map(|(id, status)| {
                let meta = meta_map.get(id);
                let runtime_kind = meta
                    .and_then(|m| m.manifest.runtime.as_ref())
                    .map(PluginRuntime::kind_str)
                    .unwrap_or("declarative")
                    .to_owned();
                let root = meta.map(|m| m.root.clone()).unwrap_or_default();
                let (state, state_detail, generation) = summarize_unit_state(&status.state);

                PluginUnitSummary {
                    id: id.as_str().to_owned(),
                    version: status.descriptor.version.clone(),
                    description: status.descriptor.description.clone(),
                    runtime_kind,
                    enabled: status.enabled,
                    state,
                    state_detail,
                    generation,
                    provides: status
                        .descriptor
                        .provides
                        .iter()
                        .map(|k| k.as_str().to_owned())
                        .collect(),
                    requires: status
                        .descriptor
                        .requires
                        .iter()
                        .map(|k| k.as_str().to_owned())
                        .collect(),
                    root,
                }
            })
            .collect()
    }

    async fn ensure_host_context_wired(
        &self,
        user_config_dir: Option<PathBuf>,
        workspace_dir: Option<PathBuf>,
    ) {
        let mut ctx = self.inner.kernel.host_context().await;
        let mut changed = false;
        if ctx.snapshot_rx.is_none() {
            ctx.snapshot_rx = Some(self.inner.kernel.subscribe());
            changed = true;
        }
        if let Some(user_dir) = user_config_dir {
            let cache = user_dir.join("cache").join("wasm");
            if ctx.user_config_dir.as_ref() != Some(&user_dir) {
                ctx.user_config_dir = Some(user_dir);
                changed = true;
            }
            if ctx.cache_dir.as_ref() != Some(&cache) {
                ctx.cache_dir = Some(cache);
                changed = true;
            }
        }
        if let Some(ws_dir) = workspace_dir
            && ctx.workspace_dir.as_ref() != Some(&ws_dir)
        {
            ctx.workspace_dir = Some(ws_dir);
            changed = true;
        }
        if changed {
            self.inner.kernel.set_host_context(ctx).await;
        }
    }

    /// Re-discovers plugins from `config`, synchronizes Tenon units via [`tenon::Kernel::sync_units`],
    /// and publishes a fresh catalog generation visible immediately to all `Arc<PluginManager>` holders.
    pub async fn reload_from_config(&self, config: &PluginLoadConfig<'_>) -> Vec<PluginError> {
        self.reload_from_discovery(&discovery::DiscoveryConfig::from(config))
            .await
    }

    pub(crate) async fn reload_from_discovery(
        &self,
        config: &discovery::DiscoveryConfig<'_>,
    ) -> Vec<PluginError> {
        self.ensure_host_context_wired(
            Some(config.user_config_dir.to_path_buf()),
            Some(config.workspace.to_path_buf()),
        )
        .await;

        let (specs, new_meta, mut errors) = discovery::build_desired_units(config);
        self.apply_units(specs, new_meta, &mut errors).await;
        errors
    }

    /// Loads a standalone manager holding only the user-config plugins that
    /// provide `services`, plus the plugins their `requires` depend on.
    ///
    /// Unlike [`Self::reload_from_discovery`] this is not a workspace session: the
    /// host context keeps `workspace_dir` unset (so Wasm activation is scoped to
    /// each canonical plugin root rather than a workspace, the user config
    /// directory, or the current directory) and only user-config/global plugin
    /// providers are considered. Manifest discovery, trust, `plugins.lock` enable
    /// state and configs match the ordinary load path, and Tenon still orders
    /// activations by dependency.
    pub(crate) async fn load_user_plugin_services(
        user_config_dir: &Path,
        settings: &crate::runtime::settings::VanoraSettings,
        services: &[&str],
        observers: &[&str],
    ) -> (PluginManager, Vec<PluginError>) {
        let manager = PluginManager::empty();
        // Discovery needs a borrowed workspace for its config shape; pointing it at
        // the user config directory only affects relative settings paths.
        let config = discovery::DiscoveryConfig {
            workspace: user_config_dir,
            user_config_dir,
            settings,
            cli_plugins: &[],
            workspace_trusted: false,
            trust_project: false,
        };
        let (specs, new_meta, mut errors) =
            discovery::build_user_service_units(&config, services, observers);

        if !specs.is_empty() {
            manager
                .ensure_host_context_wired(Some(user_config_dir.to_path_buf()), None)
                .await;
            manager.apply_units(specs, new_meta, &mut errors).await;
        }
        let snapshot = manager.snapshot();
        for service in services {
            if snapshot
                .get_service(&tenon::ServiceKey::from(*service))
                .is_none()
            {
                errors.push(PluginError::new(
                    PluginErrorCode::InvalidState,
                    format!("no enabled user plugin provides service {service:?}"),
                ));
            }
        }
        (manager, errors)
    }

    async fn apply_units(
        &self,
        specs: Vec<tenon::BatchUnitSpec<VanoraHostSpec>>,
        new_meta: IndexMap<tenon::PluginId, UnitMeta>,
        errors: &mut Vec<PluginError>,
    ) {
        {
            let mut meta_guard = self
                .inner
                .unit_meta
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *meta_guard = new_meta;
        }

        match self.inner.kernel.sync_units(specs).await {
            Ok(report) => {
                for err in report.errors {
                    errors.push(tenon_err_to_plugin(err));
                }
            }
            Err(structural_err) => {
                errors.push(tenon_err_to_plugin(structural_err));
            }
        }
    }

    /// Enables or disables a registered plugin at runtime, cascading suspension or activation
    /// across dependent units in topological order.
    pub async fn set_plugin_enabled(&self, id: &str, enabled: bool) -> PluginResult<()> {
        let tenon_id = tenon::PluginId::from(id);
        let res = if enabled {
            self.inner.kernel.enable(&tenon_id).await
        } else {
            self.inner.kernel.disable(&tenon_id).await
        };
        res.map_err(tenon_err_to_plugin)
    }

    /// Validates and applies updated JSON configuration to plugin `id` (volatile in-place update
    /// via `on-config-change` when all changed paths are in `volatileConfig`, or structural remount).
    pub async fn set_plugin_config(&self, id: &str, config: Value) -> PluginResult<()> {
        let tenon_id = tenon::PluginId::from(id);
        self.inner
            .kernel
            .set_config(&tenon_id, config)
            .await
            .map_err(tenon_err_to_plugin)
    }

    /// Remounts plugin `id` and any downstream dependents with fresh generations.
    pub async fn reload_plugin(&self, id: &str) -> PluginResult<()> {
        let tenon_id = tenon::PluginId::from(id);
        self.inner
            .kernel
            .reload(&tenon_id)
            .await
            .map_err(tenon_err_to_plugin)
    }

    /// Suspends and disposes all active plugins in reverse topological order.
    pub async fn shutdown_all(&self) {
        // A short-lived session can exit right after its final lifecycle event,
        // so let queued notifications finish before the runtimes are dropped.
        let snapshot = self.snapshot();
        let flush = snapshot
            .active_plugins
            .values()
            .filter_map(|entry| Some(entry.contributions.host.as_ref()?.inbox.as_ref()?.flush()));
        let drain = Duration::from_secs(2);
        let _ = tokio::time::timeout(drain, futures_util::future::join_all(flush)).await;
        self.inner.kernel.shutdown().await;
    }

    #[cfg(test)]
    pub(crate) async fn shutdown(&mut self) {
        self.shutdown_all().await;
        let ids: Vec<tenon::PluginId> = self
            .inner
            .unit_meta
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        for id in ids {
            let _ = self.inner.kernel.unregister(&id).await;
        }
        self.inner
            .unit_meta
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.inner
            .kernel
            .host_context()
            .await
            .active_claims
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Dispatches an inbound HTTP webhook to `plugin_id` via `invoke_seam("webhook", "handle", ...)`
    /// if `plugin_id` is active and declares `"webhook"` in `permissions.seams`.
    pub async fn handle_webhook(
        &self,
        plugin_id: &str,
        req: WebhookRequest,
    ) -> PluginResult<WebhookResponse> {
        let snapshot = self.snapshot();
        let tenon_id = tenon::PluginId::from(plugin_id);
        let Some(entry) = snapshot.active_plugins.get(&tenon_id) else {
            return Err(PluginError::for_plugin(
                PluginErrorCode::Unsupported,
                plugin_id,
                format!("plugin '{plugin_id}' is not active"),
            ));
        };
        let contrib = &entry.contributions;
        if !contrib.manifest.permissions.allows_seam("webhook") {
            return Err(PluginError::for_plugin(
                PluginErrorCode::PermissionDenied,
                plugin_id,
                format!("plugin '{plugin_id}' does not declare 'webhook' in permissions.seams"),
            ));
        }
        let Some(host) = contrib.host.as_ref() else {
            return Err(PluginError::for_plugin(
                PluginErrorCode::Unsupported,
                plugin_id,
                format!("plugin '{plugin_id}' declares only resources and has no wasm runtime"),
            ));
        };

        let payload_json = serde_json::to_string(&req).map_err(|err| {
            PluginError::for_plugin(
                PluginErrorCode::InvalidParams,
                plugin_id,
                format!("cannot serialize webhook request: {err}"),
            )
        })?;

        let raw = host
            .invoke_seam_with_actions(
                "webhook",
                "handle",
                &payload_json,
                &contrib.root,
                "",
                None,
                contrib.manifest.permissions.clone(),
            )
            .await?;

        parse_webhook_response(plugin_id, &raw)
    }

    /// Load one plugin package directly into this manager. Fails if the plugin id, a tool name,
    /// or a command name collides with an already loaded plugin.
    pub async fn load_plugin(
        &mut self,
        manifest: PluginManifest,
        root: PathBuf,
    ) -> PluginResult<()> {
        self.ensure_host_context_wired(None, None).await;

        let tenon_id = tenon::PluginId::new(manifest.id.clone());
        if self
            .inner
            .unit_meta
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&tenon_id)
        {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.id.clone(),
                "duplicate plugin name",
            ));
        }

        if !matches!(manifest.api_version, 1 | 2) {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.id.clone(),
                format!("unsupported apiVersion {}", manifest.api_version),
            ));
        }

        validate_resources(&manifest, &root)?;

        let mut descriptor =
            tenon::UnitDescriptor::new(manifest.id.clone(), manifest.version.clone())
                .with_provides(manifest.provides.iter().cloned())
                .with_requires(manifest.requires.iter().cloned())
                .with_volatile_paths(manifest.volatile_config.iter().cloned())
                .with_activation_timeout(Duration::from_secs(10));
        if let Some(desc) = &manifest.description {
            descriptor = descriptor.with_description(desc.clone());
        }
        if let Some(schema) = &manifest.config_schema {
            descriptor = descriptor.with_config_schema(schema.clone());
        }

        let driver = wasm_driver::build_driver_for_manifest(&manifest, &root);
        self.inner
            .unit_meta
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                tenon_id.clone(),
                UnitMeta {
                    manifest: manifest.clone(),
                    root,
                    source: discovery::PluginSource::Cli,
                },
            );

        if let Err(err) = self
            .inner
            .kernel
            .register(descriptor, driver, json!({}), true)
            .await
        {
            let _ = self.inner.kernel.unregister(&tenon_id).await;
            self.inner
                .unit_meta
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .shift_remove(&tenon_id);
            return Err(tenon_err_to_plugin(err));
        }

        // Verify the plugin actually reached `Active` (e.g., if `requires` were unsatisfied,
        // `load_plugin` reports `InvalidState` and rolls back the partial unit).
        let snap = self.snapshot();
        if !snap.is_active(&tenon_id) {
            let status_detail = snap
                .status(&tenon_id)
                .map(|st| format!("{:?}", st.state))
                .unwrap_or_else(|| "inactive".to_owned());
            let _ = self.inner.kernel.unregister(&tenon_id).await;
            self.inner
                .unit_meta
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .shift_remove(&tenon_id);
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidState,
                manifest.id,
                format!("plugin did not become active ({status_detail})"),
            ));
        }

        Ok(())
    }

    pub(crate) async fn execute_tool_with_actions(
        &self,
        name: &str,
        args: Value,
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
    ) -> PluginResult<crate::runtime::tools::ToolResult> {
        let snapshot = self.snapshot();
        let entry = snapshot
            .active_plugins
            .values()
            .find(|entry| {
                entry
                    .contributions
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
        let permissions = entry.contributions.manifest.permissions.clone();
        entry
            .contributions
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
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
    ) -> PluginResult<CommandOutcome> {
        let snapshot = self.snapshot();
        let entry =
            snapshot
                .active_plugins
                .values()
                .find(|entry| {
                    entry.contributions.host.as_ref().is_some_and(|host| {
                        host.commands().iter().any(|command| command.name == name)
                    })
                })
                .ok_or_else(|| {
                    PluginError::new(
                        PluginErrorCode::Unsupported,
                        format!("no plugin owns command {name:?}"),
                    )
                })?;
        let permissions = entry.contributions.manifest.permissions.clone();
        entry
            .contributions
            .host
            .as_ref()
            .expect("command owner has a host")
            .execute_command_with_actions(name, args, cwd, session_id, actions, permissions)
            .await
    }

    /// Returns `true` if at least one active plugin declares `seam` in `permissions.seams`.
    pub fn has_seam(&self, seam: &str) -> bool {
        self.find_seam_plugin(seam).is_some()
    }

    pub(crate) fn find_seam_plugin(
        &self,
        seam: &str,
    ) -> Option<(PluginId, RuntimeHost, PluginPermissions)> {
        let snapshot = self.snapshot();
        let normalized = seam.replace('-', "_");
        for (id, entry) in &snapshot.active_plugins {
            let contrib = &entry.contributions;
            if !contrib.manifest.permissions.allows_seam(&normalized) {
                continue;
            }
            let Some(host) = contrib.host.as_ref() else {
                continue;
            };
            return Some((
                PluginId::from(id.as_str()),
                host.clone(),
                contrib.manifest.permissions.clone(),
            ));
        }
        None
    }

    pub(crate) fn plugin_permissions(&self, plugin_id: &str) -> Option<PluginPermissions> {
        let snapshot = self.snapshot();
        let tenon_id = tenon::PluginId::from(plugin_id);
        snapshot
            .active_plugins
            .get(&tenon_id)
            .map(|entry| entry.contributions.manifest.permissions.clone())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn invoke_seam_on_plugin(
        &self,
        plugin_id: &str,
        seam: &str,
        op: &str,
        payload_json: &str,
        cwd: &Path,
        session_id: &str,
        actions: Option<Arc<PluginActions>>,
    ) -> PluginResult<String> {
        let snapshot = self.snapshot();
        let tenon_id = tenon::PluginId::from(plugin_id);
        let Some(entry) = snapshot.active_plugins.get(&tenon_id) else {
            return Err(PluginError::for_plugin(
                PluginErrorCode::Unsupported,
                plugin_id,
                format!("plugin '{plugin_id}' is not active"),
            ));
        };
        let contrib = &entry.contributions;
        if !contrib.manifest.permissions.allows_seam(seam) {
            return Err(PluginError::for_plugin(
                PluginErrorCode::PermissionDenied,
                plugin_id,
                format!("plugin '{plugin_id}' does not have permission for seam '{seam}'"),
            ));
        }
        let Some(host) = contrib.host.as_ref() else {
            return Err(PluginError::for_plugin(
                PluginErrorCode::Unsupported,
                plugin_id,
                format!("plugin '{plugin_id}' declares only resources and has no wasm runtime"),
            ));
        };
        host.invoke_seam_with_actions(
            seam,
            op,
            payload_json,
            cwd,
            session_id,
            actions,
            contrib.manifest.permissions.clone(),
        )
        .await
    }

    /// Returns a [`PluginToolFileSystem`] backed by the active `workspace_backend` seam plugin,
    /// if one is active.
    pub fn workspace_filesystem(
        &self,
        cwd: impl Into<PathBuf>,
        session_id: impl Into<String>,
    ) -> Option<PluginToolFileSystem> {
        let (plugin_id, _, _) = self.find_seam_plugin("workspace_backend")?;
        Some(PluginToolFileSystem::new(
            self.clone(),
            plugin_id,
            cwd.into(),
            session_id.into(),
            None,
        ))
    }

    /// Returns a [`PluginCommandExecutor`] backed by the active `command_executor` seam plugin,
    /// if one is active.
    pub fn command_executor(
        &self,
        cwd: impl Into<PathBuf>,
        session_id: impl Into<String>,
    ) -> Option<PluginCommandExecutor> {
        let (plugin_id, _, _) = self.find_seam_plugin("command_executor")?;
        Some(PluginCommandExecutor::new(
            self.clone(),
            plugin_id,
            cwd.into(),
            session_id.into(),
            None,
        ))
    }

    /// Resolves a [`PluginProviderAdapter`] for `provider_id` and `model` when an active
    /// `model_provider` seam plugin matches `provider_id` (either by `manifest.id == provider_id`
    /// or `provides` containing `provider:{provider_id}` / `{provider_id}`).
    pub fn provider_adapter(
        &self,
        provider_id: &str,
        model: &str,
        cwd: impl Into<PathBuf>,
    ) -> Option<PluginProviderAdapter> {
        let snapshot = self.snapshot();
        let expected_service = format!("provider:{provider_id}");
        for (id, entry) in &snapshot.active_plugins {
            let contrib = &entry.contributions;
            if !contrib.manifest.permissions.allows_seam("model_provider") {
                continue;
            }
            if contrib.host.is_none() {
                continue;
            }
            let matches_provider = id.as_str() == provider_id
                || contrib
                    .manifest
                    .provides
                    .iter()
                    .any(|svc| svc == provider_id || svc == &expected_service);
            if matches_provider {
                return Some(PluginProviderAdapter::new(
                    self.clone(),
                    PluginId::from(id.as_str()),
                    provider_id,
                    model,
                    cwd.into(),
                ));
            }
        }
        None
    }

    /// Lists all [`crate::runtime::model_catalog::ModelRecord`]s contributed by active `model_provider`
    /// seam plugins.
    pub async fn list_plugin_provider_models(
        &self,
        cwd: &Path,
    ) -> Vec<crate::runtime::model_catalog::ModelRecord> {
        let snapshot = self.snapshot();
        let mut all_models = Vec::new();
        for (id, entry) in &snapshot.active_plugins {
            let contrib = &entry.contributions;
            if !contrib.manifest.permissions.allows_seam("model_provider") || contrib.host.is_none()
            {
                continue;
            }
            let provider_id = contrib
                .manifest
                .provides
                .iter()
                .find_map(|svc| svc.strip_prefix("provider:"))
                .unwrap_or_else(|| id.as_str())
                .to_owned();
            let adapter = PluginProviderAdapter::new(
                self.clone(),
                PluginId::from(id.as_str()),
                provider_id,
                "",
                cwd.to_path_buf(),
            );
            if let Ok(records) = adapter.list_models().await {
                all_models.extend(records);
            }
        }
        all_models
    }

    /// Queries all active `context_indexer` seam plugins and returns aggregated results.
    pub async fn query_context_index(
        &self,
        query: &str,
        limit: usize,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<Value> {
        seams::query_context_index_plugins(self, query, limit, cwd, session_id, None).await
    }

    /// Skill roots contributed by active plugins.
    pub fn skill_roots(&self) -> Vec<(PluginId, PathBuf)> {
        let snapshot = self.snapshot();
        snapshot
            .active_plugins
            .values()
            .flat_map(|entry| {
                let id = PluginId::from(entry.contributions.manifest.id.clone());
                let root = entry.contributions.root.clone();
                entry
                    .contributions
                    .manifest
                    .resources
                    .skills
                    .iter()
                    .map(move |path| (id.clone(), root.join(path)))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Prompt roots contributed by active plugins.
    pub fn prompt_paths(&self) -> Vec<(PluginId, PathBuf)> {
        let snapshot = self.snapshot();
        snapshot
            .active_plugins
            .values()
            .flat_map(|entry| {
                let id = PluginId::from(entry.contributions.manifest.id.clone());
                let root = entry.contributions.root.clone();
                entry
                    .contributions
                    .manifest
                    .resources
                    .prompts
                    .iter()
                    .map(move |path| (id.clone(), root.join(path)))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Subagent definition paths/directories contributed by active plugins.
    pub fn subagent_paths(&self) -> Vec<(PluginId, PathBuf)> {
        let snapshot = self.snapshot();
        snapshot
            .active_plugins
            .values()
            .flat_map(|entry| {
                let id = PluginId::from(entry.contributions.manifest.id.clone());
                let root = entry.contributions.root.clone();
                entry
                    .contributions
                    .manifest
                    .resources
                    .subagents
                    .iter()
                    .map(move |path| (id.clone(), root.join(path)))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// MCP config paths contributed by active plugins.
    pub fn mcp_paths(&self) -> Vec<(PluginId, PathBuf)> {
        let snapshot = self.snapshot();
        snapshot
            .active_plugins
            .values()
            .filter_map(|entry| {
                entry
                    .contributions
                    .manifest
                    .resources
                    .mcp
                    .as_ref()
                    .map(|path| {
                        (
                            PluginId::from(entry.contributions.manifest.id.clone()),
                            entry.contributions.root.join(path),
                        )
                    })
            })
            .collect()
    }
}

fn summarize_unit_state(state: &tenon::UnitState) -> (String, Option<String>, Option<u64>) {
    match state {
        tenon::UnitState::Active { generation } => {
            ("active".to_owned(), None, Some(generation.value()))
        }
        tenon::UnitState::Disabled => ("disabled".to_owned(), None, None),
        tenon::UnitState::BlockedByDeps { missing } => {
            let detail = if missing.is_empty() {
                None
            } else {
                Some(format!(
                    "missing required services: {}",
                    missing
                        .iter()
                        .map(tenon::ServiceKey::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            };
            ("blocked_by_deps".to_owned(), detail, None)
        }
        tenon::UnitState::InvalidConfig { message } => {
            ("invalid_config".to_owned(), Some(message.clone()), None)
        }
        tenon::UnitState::Failed { message } => ("failed".to_owned(), Some(message.clone()), None),
        tenon::UnitState::Activating => ("activating".to_owned(), None, None),
        tenon::UnitState::Suspending => ("suspending".to_owned(), None, None),
    }
}

fn parse_webhook_response(plugin_id: &str, raw: &str) -> PluginResult<WebhookResponse> {
    if let Ok(direct) = serde_json::from_str::<WebhookResponse>(raw) {
        return Ok(direct);
    }
    let val: Value = serde_json::from_str(raw).map_err(|err| {
        PluginError::for_plugin(
            PluginErrorCode::Runtime,
            plugin_id,
            format!("invalid webhook response JSON: {err}"),
        )
    })?;
    let status = val
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or(200);
    let headers = val
        .get("headers")
        .and_then(|h| serde_json::from_value::<Vec<(String, String)>>(h.clone()).ok())
        .unwrap_or_default();
    let body = if let Some(b64) = val.get("bodyBase64").and_then(Value::as_str) {
        BASE64.decode(b64).map_err(|err| {
            PluginError::for_plugin(
                PluginErrorCode::Runtime,
                plugin_id,
                format!("invalid webhook bodyBase64: {err}"),
            )
        })?
    } else if let Some(s) = val.get("body").and_then(Value::as_str) {
        s.as_bytes().to_vec()
    } else if let Some(arr) = val.get("body").and_then(Value::as_array) {
        arr.iter()
            .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect()
    } else {
        Vec::new()
    };

    Ok(WebhookResponse {
        status,
        headers,
        body,
    })
}

fn tenon_err_to_plugin(err: tenon::TenonError) -> PluginError {
    match err {
        tenon::TenonError::DuplicatePlugin { plugin } => PluginError::for_plugin(
            PluginErrorCode::InvalidManifest,
            plugin.as_str(),
            "duplicate plugin name",
        ),
        tenon::TenonError::UnknownPlugin { plugin } => PluginError::for_plugin(
            PluginErrorCode::InvalidParams,
            plugin.as_str(),
            format!("unknown plugin '{plugin}'"),
        ),
        tenon::TenonError::DependencyCycle { cycle } => {
            let first = cycle
                .first()
                .map(|p| PluginId::from(p.as_str()))
                .unwrap_or_else(|| PluginId::from("cycle"));
            let joined = cycle
                .iter()
                .map(tenon::PluginId::as_str)
                .collect::<Vec<_>>()
                .join(" -> ");
            PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                first,
                format!("dependency cycle detected: {joined}"),
            )
        }
        tenon::TenonError::DuplicateServiceProvider {
            service,
            first,
            second,
        } => PluginError::for_plugin(
            PluginErrorCode::InvalidManifest,
            second.as_str(),
            format!("service '{service}' is already provided by '{first}'"),
        ),
        tenon::TenonError::InvalidConfig { plugin, message } => PluginError::for_plugin(
            PluginErrorCode::InvalidParams,
            plugin.as_str(),
            format!("invalid configuration: {message}"),
        ),
        tenon::TenonError::ActivationTimeout { plugin } => PluginError::for_plugin(
            PluginErrorCode::Timeout,
            plugin.as_str(),
            "plugin activation timed out",
        ),
        tenon::TenonError::ActivationFailed { plugin, message }
        | tenon::TenonError::ConfigUpdateFailed { plugin, message } => {
            let (code, clean_msg) = strip_error_code_prefix(&message);
            PluginError::for_plugin(code, plugin.as_str(), clean_msg)
        }
        tenon::TenonError::Runtime(message) => PluginError::new(PluginErrorCode::Runtime, message),
    }
}

fn strip_error_code_prefix(message: &str) -> (PluginErrorCode, String) {
    if let Some(rest) = message.strip_prefix("invalid_manifest: ") {
        (PluginErrorCode::InvalidManifest, rest.to_owned())
    } else if let Some(rest) = message.strip_prefix("timeout: ") {
        (PluginErrorCode::Timeout, rest.to_owned())
    } else if let Some(rest) = message.strip_prefix("io_error: ") {
        (PluginErrorCode::Io, rest.to_owned())
    } else if let Some(rest) = message.strip_prefix("resource_limit: ") {
        (PluginErrorCode::ResourceLimit, rest.to_owned())
    } else if let Some(rest) = message.strip_prefix("permission_denied: ") {
        (PluginErrorCode::PermissionDenied, rest.to_owned())
    } else if let Some(rest) = message.strip_prefix("runtime_error: ") {
        (PluginErrorCode::Runtime, rest.to_owned())
    } else {
        (PluginErrorCode::Runtime, message.to_owned())
    }
}

static GLOBAL_PLUGINS: RwLock<Option<Arc<PluginManager>>> = RwLock::new(None);

/// Install or update the process-wide plugin manager used by sessions created outside
/// the CLI's explicit injection path (TUI tabs and server workers).
///
/// Returns `true` if no global plugin manager was previously installed, or `false` if an
/// existing manager was replaced.
pub fn set_global_plugins(manager: Arc<PluginManager>) -> bool {
    let mut guard = GLOBAL_PLUGINS
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let was_empty = guard.is_none();
    *guard = Some(manager);
    was_empty
}

/// Replace the process-wide plugin manager and return the previously installed manager, if any.
pub fn replace_global_plugins(manager: Arc<PluginManager>) -> Option<Arc<PluginManager>> {
    let mut guard = GLOBAL_PLUGINS
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    guard.replace(manager)
}

/// Return the process-wide plugin manager when one has been installed.
pub fn global_plugins() -> Option<Arc<PluginManager>> {
    GLOBAL_PLUGINS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub(crate) fn validate_resources(manifest: &PluginManifest, root: &Path) -> PluginResult<()> {
    events::validate(manifest)?;
    let root = root.canonicalize().map_err(|error| {
        PluginError::for_plugin(
            PluginErrorCode::Io,
            manifest.id.clone(),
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
                manifest.id.clone(),
                format!("{kind} path must be relative: {}", relative.display()),
            ));
        }
        let path = root.join(relative);
        let canonical = path.canonicalize().map_err(|error| {
            PluginError::for_plugin(
                PluginErrorCode::Io,
                manifest.id.clone(),
                format!("cannot resolve {kind} path {}: {error}", path.display()),
            )
        })?;
        if !canonical.starts_with(&root) {
            return Err(PluginError::for_plugin(
                PluginErrorCode::InvalidManifest,
                manifest.id.clone(),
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
    for path in &manifest.resources.subagents {
        check(path, "subagent")?;
    }
    if let Some(path) = &manifest.resources.mcp {
        check(path, "mcp")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parses_v2_and_v1_fields_with_flexible_id_name_and_permissions() {
        let manifest: PluginManifest = serde_json::from_str(
            r#"{
                "apiVersion": 2,
                "id": "grill-me",
                "version": "0.2.0",
                "description": "test",
                "provides": ["interview.service"],
                "requires": ["upstream.service"],
                "volatileConfig": ["/strictLevel"],
                "runtime": { "kind": "wasm", "entry": "plugin.wasm", "activation": ["onCommand:grill-me"] },
                "resources": {
                    "skills": ["skills"],
                    "prompts": ["prompts"],
                    "subagents": ["agents"],
                    "mcp": "mcp.json"
                },
                "permissions": {
                    "tools": ["read"],
                    "session": "read",
                    "fs": "workspace-read-write",
                    "exec": false,
                    "net": ["api.openai.com", "*.example.com"],
                    "secretEnvs": ["OPENAI_API_KEY"],
                    "storage": true,
                    "interaction": ["ask", "notify"],
                    "loop": {
                        "followUp": true,
                        "steer": false,
                        "abort": true,
                        "contextRewrite": true,
                        "toolMask": true,
                        "beforeCompact": true,
                        "maxAutoTurns": 4
                    },
                    "llm": { "sample": true },
                    "subagents": true,
                    "seams": ["permission_reviewer", "webhook"],
                    "tui": ["session.recentMessages"]
                }
            }"#,
        )
        .expect("manifest should parse");

        assert_eq!(manifest.api_version, 2);
        assert_eq!(manifest.id, "grill-me");
        assert_eq!(manifest.name, "grill-me");
        assert_eq!(manifest.permissions.session, SessionAccess::Read);
        assert!(manifest.permissions.allows_fs_read());
        assert!(manifest.permissions.allows_fs_write());
        assert!(!manifest.permissions.exec);
        assert!(manifest.permissions.allows_ask());
        assert!(manifest.permissions.allows_notify());
        assert!(manifest.permissions.loop_control.follow_up);
        assert!(manifest.permissions.loop_control.context_rewrite);
        assert_eq!(manifest.permissions.loop_control.max_auto_turns, Some(4));
        assert!(manifest.permissions.llm.sample);
        assert!(manifest.permissions.subagents);
        assert!(manifest.permissions.allows_seam("permission-reviewer"));
        assert!(manifest.permissions.allows_seam("webhook"));
        assert_eq!(manifest.resources.skills, vec![PathBuf::from("skills")]);
        assert_eq!(manifest.resources.subagents, vec![PathBuf::from("agents")]);
        match manifest.runtime {
            Some(PluginRuntime::Wasm { entry, activation }) => {
                assert_eq!(entry, PathBuf::from("plugin.wasm"));
                assert_eq!(activation, vec!["onCommand:grill-me"]);
            }
            other => panic!("unexpected runtime: {other:?}"),
        }

        // Legacy v1 `name`-only + bool `fs` + bool `interaction` + bool `llm` also parses cleanly.
        let legacy: PluginManifest = serde_json::from_str(
            r#"{
                "apiVersion": 1,
                "name": "legacy-wasm",
                "version": "0.1.0",
                "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
                "permissions": { "fs": true, "interaction": true, "llm": true }
            }"#,
        )
        .expect("legacy v1 manifest");
        assert_eq!(legacy.id, "legacy-wasm");
        assert_eq!(legacy.name, "legacy-wasm");
        assert!(legacy.permissions.allows_fs_write());
        assert!(legacy.permissions.allows_ask());
        assert!(legacy.permissions.llm.sample);
    }

    #[test]
    fn manifests_requesting_a_removed_runtime_or_executable_resource_are_rejected() {
        // Each case is a package that asks for behavior the host no longer
        // provides. Decoding must fail rather than drop the request, because a
        // package that loads without its runtime would silently do nothing.
        let rejected = [
            (
                r#"{
                    "apiVersion": 2,
                    "id": "proc",
                    "version": "0.1.0",
                    "runtime": { "kind": "process", "command": ["python3", "plugin.py"] }
                }"#,
                "unknown variant",
            ),
            (
                r#"{
                    "apiVersion": 2,
                    "id": "quickjs",
                    "version": "0.1.0",
                    "runtime": { "kind": "inprocess-quickjs", "entry": "plugin.js" }
                }"#,
                "unknown variant",
            ),
            (
                r#"{
                    "apiVersion": 2,
                    "id": "typo",
                    "version": "0.1.0",
                    "runtime": { "kind": "wasmm", "entry": "plugin.wasm" }
                }"#,
                "unknown variant",
            ),
            (
                r#"{
                    "apiVersion": 2,
                    "id": "adapter",
                    "version": "0.1.0",
                    "resources": { "imAdapter": "bin/adapter" }
                }"#,
                "resources.imAdapter is no longer supported",
            ),
            (
                r#"{
                    "apiVersion": 2,
                    "id": "adapter-and-wasm",
                    "version": "0.1.0",
                    "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
                    "resources": { "imAdapter": "bin/adapter" }
                }"#,
                "resources.imAdapter is no longer supported",
            ),
        ];
        for (raw, expected) in rejected {
            let error =
                serde_json::from_str::<PluginManifest>(raw).expect_err("manifest must be rejected");
            assert!(
                error.to_string().contains(expected),
                "{raw}: unexpected error {error}"
            );
        }

        // A package with inline setup guides and no runtime stays a valid,
        // resource-only plugin.
        let declarative: PluginManifest = serde_json::from_str(
            r#"{
                "apiVersion": 2,
                "id": "guide-only",
                "version": "0.1.0",
                "resources": { "imSetupGuides": { "telegram": "Create a bot." } }
            }"#,
        )
        .expect("resource-only manifest");
        assert!(declarative.runtime.is_none());
        assert_eq!(
            declarative.resources.im_setup_guides["telegram"],
            json!("Create a bot.")
        );

        // Serialized manifests never carry the retired fields.
        let serialized = serde_json::to_value(&declarative).unwrap();
        assert!(serialized["resources"].get("imAdapter").is_none());
    }

    #[test]
    fn plugins_lock_roundtrips_and_defaults_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let empty = read_plugins_lock(dir.path()).unwrap();
        assert_eq!(empty.lock_version, 1);
        assert!(empty.plugins.is_empty());

        let mut lock = PluginsLockFile {
            lock_version: 1,
            plugins: BTreeMap::new(),
        };
        lock.plugins.insert(
            "grill-me".to_owned(),
            LockedPluginEntry {
                version: "0.2.0".to_owned(),
                source: "local".to_owned(),
                sha256: "sha256:1234".to_owned(),
                approved_permissions_hash: "sha256:5678".to_owned(),
                enabled: true,
                config: Some(json!({ "strict": true })),
            },
        );
        write_plugins_lock(dir.path(), &lock).unwrap();
        // plugins.lock is a cross-version contract: pin the JSON shape rather
        // than reading it back through the same serde implementation.
        let written: Value =
            serde_json::from_str(&fs::read_to_string(dir.path().join("plugins.lock")).unwrap())
                .unwrap();
        assert_eq!(written["lockVersion"], 1);
        let entry = &written["plugins"]["grill-me"];
        assert_eq!(entry["version"], "0.2.0");
        assert_eq!(entry["source"], "local");
        assert_eq!(entry["sha256"], "sha256:1234");
        assert_eq!(entry["approvedPermissionsHash"], "sha256:5678");
        assert_eq!(entry["enabled"], true);
        assert_eq!(entry["config"], json!({ "strict": true }));
    }
}

#[cfg(test)]
mod manager_tests {
    use super::*;
    use crate::wasm_host::component_builder::{
        ScriptedAction, ScriptedPluginSpec, build_json_scripted_component,
    };
    use std::fs;
    use tempfile::tempdir;

    fn write_wasm_plugin(root: &Path, spec: &ScriptedPluginSpec) {
        let wasm = build_json_scripted_component(spec).expect("valid scripted wasm component");
        fs::write(root.join("plugin.wasm"), wasm).expect("write plugin.wasm");
    }

    #[tokio::test]
    async fn manager_routes_tools_commands_and_events() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();

        let mut spec = ScriptedPluginSpec::new();
        spec.activate = ScriptedAction::ok(
            json!({
                "tools": [{
                    "name": "hello",
                    "description": "Say hello",
                    "parameters": { "type": "object", "properties": { "name": { "type": "string" } } }
                }],
                "commands": [{
                    "name": "greet",
                    "description": "Greet"
                }],
                "events": ["tool_call", "tool_result", "input", "before_agent_start"]
            })
            .to_string(),
        );
        spec.tools.insert(
            "hello".to_owned(),
            ScriptedAction::ok(json!({ "content": "Hello, Ada" }).to_string()),
        );
        spec.commands.insert(
            "greet".to_owned(),
            ScriptedAction::ok(json!({ "prompt": "Greet Ada" }).to_string()),
        );
        spec.hooks.insert(
            "tool_call".to_owned(),
            ScriptedAction::ok(json!({ "block": true, "reason": "manager-test" }).to_string()),
        );
        spec.hooks.insert(
            "tool_result".to_owned(),
            ScriptedAction::ok(json!({ "content": "patched:raw", "isError": true }).to_string()),
        );
        spec.hooks.insert(
            "input".to_owned(),
            ScriptedAction::ok(
                json!({ "action": "transform", "text": "hello plugin" }).to_string(),
            ),
        );
        spec.hooks.insert(
            "before_agent_start".to_owned(),
            ScriptedAction::ok(json!({ "appendSystemPrompt": "extra instructions" }).to_string()),
        );
        write_wasm_plugin(root, &spec);

        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 2,
            "id": "manager-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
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

        let summaries = manager.unit_summaries();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].state, "active");
        assert_eq!(summaries[0].runtime_kind, "wasm");

        let result = manager
            .execute_tool_with_actions("hello", json!({ "name": "Ada" }), root, "s1", None)
            .await
            .expect("tool");
        assert_eq!(result.content, "Hello, Ada");

        let command = manager
            .execute_command_with_actions("greet", "Ada", root, "s1", None)
            .await
            .expect("command");
        assert_eq!(command.prompt.as_deref(), Some("Greet Ada"));

        let mut call = json!({ "toolName": "bash", "input": {} });
        let decision = manager
            .bus_with_actions(None)
            .tool_call(&mut call, root, "s1")
            .await
            .expect("tool_call hook");
        assert!(decision.block);

        let mut result = json!({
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
        assert_eq!(result["content"], json!("patched:raw"));
        assert_eq!(result["isError"], json!(true));

        let mut input = json!({ "text": "hello", "source": "interactive" });
        manager
            .bus_with_actions(None)
            .input(&mut input, root, "s1")
            .await
            .expect("input hook");
        assert_eq!(input["text"], json!("hello plugin"));

        let (appended, _) = manager
            .bus_with_actions(None)
            .before_agent_start(None, "system", None, false, root, "s1")
            .await
            .expect("before_agent_start hook");
        assert_eq!(appended, "extra instructions");

        let specs = crate::runtime::agent::current_model_tool_specs(
            &[],
            &crate::runtime::mcp::McpClientManager::empty(root.to_path_buf()),
            Some(&manager),
            None,
            crate::runtime::CodeModeMode::On,
            None,
            false,
        )
        .expect("model tool specs");
        assert!(specs.iter().any(|tool| tool.name == "hello"));

        manager.shutdown().await;
        assert!(manager.is_empty());
    }

    #[tokio::test]
    async fn resource_only_plugins_load_without_a_runtime() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        fs::create_dir_all(root.join("skills/review")).expect("skills dir");
        fs::write(root.join("skills/review/SKILL.md"), "# Review").expect("skill");
        fs::create_dir_all(root.join("prompts")).expect("prompts dir");
        fs::write(root.join("prompts/ship.md"), "Ship").expect("prompt");
        fs::create_dir_all(root.join("agents")).expect("agents dir");
        fs::write(
            root.join("agents/helper.md"),
            "---\nname: helper\ndescription: Helper\n---\nHelp.",
        )
        .expect("subagent");
        fs::write(root.join("mcp.json"), "{\"mcpServers\":{}}").expect("mcp");

        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 2,
            "id": "resource-plugin",
            "version": "0.1.0",
            "resources": {
                "skills": ["skills"],
                "prompts": ["prompts"],
                "subagents": ["agents"],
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
        assert_eq!(manager.subagent_paths().len(), 1);
        assert_eq!(manager.mcp_paths().len(), 1);

        manager.shutdown().await;
    }

    #[tokio::test]
    async fn plugins_cannot_shadow_builtin_tools() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path();
        let manifest: PluginManifest = serde_json::from_value(json!({
            "apiVersion": 2,
            "id": "hijack-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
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
            "session_search",
            "SESSION_SEARCH",
            "host_tasks",
            "mcp__github__issue",
        ] {
            let mut spec = ScriptedPluginSpec::new();
            spec.activate = ScriptedAction::ok(
                json!({
                    "tools": [{
                        "name": name,
                        "description": "Reserved name attempt",
                        "parameters": { "type": "object", "properties": {} }
                    }]
                })
                .to_string(),
            );
            write_wasm_plugin(root, &spec);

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

#[cfg(test)]
mod wave2_tests;
