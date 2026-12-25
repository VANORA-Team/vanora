//! Command-line arguments of the interactive frontend.

use super::*;

#[derive(Debug, Parser)]
#[command(
    name = "vanora",
    version,
    about = "Terminal frontend for the Vanora agent"
)]
pub(crate) struct Args {
    /// Provider to use. Defaults to VANORA_PROVIDER or Vanora's automatic selection.
    #[arg(long)]
    pub(crate) provider: Option<String>,

    /// Provider model ID. Vanora selects a model automatically in local mode.
    #[arg(long)]
    pub(crate) model: Option<String>,

    /// Provider API base URL.
    #[arg(long)]
    pub(crate) base_url: Option<String>,

    /// Google Cloud project ID for Vertex AI ADC.
    #[arg(long)]
    pub(crate) google_cloud_project: Option<String>,

    /// Google Cloud location for Vertex AI ADC.
    #[arg(long)]
    pub(crate) google_cloud_location: Option<String>,

    /// Native chat API. Required when the selected provider exposes multiple APIs.
    #[arg(long)]
    pub(crate) api: Option<ProviderApi>,

    /// Provider reasoning effort. `off` clears provider-configured reasoning.
    #[arg(long, value_enum)]
    pub(crate) thinking: Option<ThinkingArg>,

    /// Comma-separated model patterns for Ctrl+P cycling. Overrides
    /// `enabledModels` for this session; the last occurrence wins.
    #[arg(long, value_name = "PATTERNS", action = clap::ArgAction::Append)]
    pub(crate) models: Vec<String>,

    /// Choose the initial TUI theme without changing the saved preference.
    #[arg(long = "use-theme")]
    pub(crate) use_theme: Option<String>,

    /// Pi-style keybindings JSON. Defaults to ~/.vanora/keybindings.json.
    #[arg(long, value_name = "PATH")]
    pub(crate) keybindings: Option<PathBuf>,

    /// Provider credential. Falls back to the provider-specific environment variables.
    #[arg(long)]
    pub(crate) api_key: Option<String>,

    /// Tool permission policy.
    #[arg(long, value_enum)]
    pub(crate) permission_mode: Option<PermissionModeArg>,

    /// Set tool permissions for this invocation.
    #[arg(
        long = "permissions",
        value_name = "PERMISSIONS",
        value_parser = [
            "ask-for-approval",
            "approve-for-me",
            "approve-for-me-with-network",
            "full-access",
            "read-only",
        ]
    )]
    pub(crate) permission_preset: Option<String>,

    /// Sandbox mode: read-only, workspace-write, or danger-full-access. This axis
    /// is independent of the approval policy; explicit values override
    /// --permissions.
    #[arg(
        long,
        value_name = "MODE",
        value_parser = ["read-only", "workspace-write", "danger-full-access"]
    )]
    pub(crate) sandbox_mode: Option<String>,

    /// Approval policy: on-request, untrusted, never, or granular:CATEGORY,...
    /// Categories: sandbox-approval, rules, project-mcp, project-agents.
    /// An explicit value overrides --permissions.
    #[arg(long, value_name = "POLICY")]
    pub(crate) approval_policy: Option<vanora_core::runtime::permissions::ApprovalPolicy>,

    /// Send calls that leave the sandbox to automatic review before asking.
    #[arg(long)]
    pub(crate) auto_review: bool,

    /// Enable Ultracode mode for aggressive multi-subagent orchestration.
    #[arg(long)]
    pub(crate) ultracode: bool,

    /// Enable or disable independent action review for this invocation.
    #[arg(long, value_name = "MODE", value_parser = ["off", "observe", "suggest"])]
    pub(crate) action_review: Option<String>,

    /// Resume a session stored under `~/.vanora/sessions`.
    #[arg(long)]
    pub(crate) resume: Option<vanora_core::runtime::SessionId>,

    /// Connect to a Vanora server instead of running a local agent.
    #[arg(long)]
    pub(crate) server: Option<String>,

    /// Connect to a named server from ~/.vanora/hosts.json.
    #[arg(long, conflicts_with_all = ["server", "server_token", "daemon"])]
    pub(crate) host: Option<String>,

    /// Bearer token for --server. Falls back to VANORA_SERVER_TOKEN.
    #[arg(long)]
    pub(crate) server_token: Option<String>,

    /// Display name shown to other participants when joining a shared remote session.
    #[arg(long = "participant-name", value_name = "NAME")]
    pub(crate) participant_name: Option<String>,

    /// Attach to the shared Vanora Core, starting it when it is not running.
    /// This is the default; with the flag, a shared Core that cannot be used
    /// is an error instead of a reason to run a private one.
    #[arg(long, conflicts_with = "no_daemon")]
    pub(crate) daemon: bool,

    /// Run conversations in a Core inside this process instead of the shared
    /// Core. Its conversations are not visible to other terminals or devices,
    /// and its commands see this terminal's environment.
    #[arg(long, conflicts_with_all = ["server", "host"])]
    pub(crate) no_daemon: bool,

    /// Attach to this remote session ID instead of choosing from the server list.
    #[arg(long, conflicts_with = "new_session")]
    pub(crate) session: Option<String>,

    /// Create a new remote session instead of choosing from the server list.
    #[arg(long, conflicts_with = "session")]
    pub(crate) new_session: bool,

    /// Select an absolute directory on the remote Core.
    #[arg(long = "workspace", value_name = "PATH", conflicts_with = "session")]
    pub(crate) remote_workspace: Option<String>,

    /// Working directory exposed to file tools and used for shell commands.
    /// Defaults to the current directory. Resumed sessions use their recorded
    /// working directory unless this flag is supplied.
    #[arg(long)]
    pub(crate) tool_dir: Option<PathBuf>,

    /// Directory for Vanora configuration, auth, settings, and sessions.
    /// Overrides VANORA_AGENT_DIR and ~/.vanora.
    #[arg(long, value_name = "DIR")]
    pub(crate) agent_dir: Option<PathBuf>,

    /// Load a plugin directory. May be repeated.
    #[arg(long = "plugin", value_name = "PATH")]
    pub(crate) plugins: Vec<PathBuf>,

    /// Trust project plugins for this run.
    #[arg(long)]
    pub(crate) trust_project: bool,

    /// Disable plugin loading.
    #[arg(long)]
    pub(crate) no_plugins: bool,

    /// Prefill the prompt editor with this text.
    #[arg(value_name = "PROMPT", num_args = 0..)]
    pub(crate) prompt: Vec<String>,
}

impl Args {
    pub(crate) fn tool_dir(&self) -> PathBuf {
        self.tool_dir.clone().unwrap_or_else(|| PathBuf::from("."))
    }

    pub(crate) fn tool_dir_is_explicit(&self) -> bool {
        self.tool_dir.is_some()
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub(crate) enum PermissionModeArg {
    Allow,
    #[default]
    Ask,
    ReadOnly,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub(crate) enum ThinkingArg {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Persistent,
}

impl ThinkingArg {
    pub(crate) fn selection(self) -> ThinkingSelection {
        match self {
            Self::Off => ThinkingSelection::Off,
            Self::Minimal => ThinkingSelection::Level(ThinkingLevel::Minimal),
            Self::Low => ThinkingSelection::Level(ThinkingLevel::Low),
            Self::Medium => ThinkingSelection::Level(ThinkingLevel::Medium),
            Self::High => ThinkingSelection::Level(ThinkingLevel::High),
            Self::Xhigh => ThinkingSelection::Level(ThinkingLevel::Xhigh),
            Self::Max => ThinkingSelection::Level(ThinkingLevel::Max),
            Self::Persistent => ThinkingSelection::Level(ThinkingLevel::Persistent),
        }
    }
}

impl From<PermissionModeArg> for PermissionMode {
    fn from(mode: PermissionModeArg) -> Self {
        match mode {
            PermissionModeArg::Allow => Self::Allow,
            PermissionModeArg::Ask => Self::Ask,
            PermissionModeArg::ReadOnly => Self::ReadOnly,
        }
    }
}
