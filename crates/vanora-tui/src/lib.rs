//! Terminal frontend for the headless Vanora runtime.
//!
//! A persistent `AgentSession` lives in a background task. This frontend edits
//! prompts, streams agent events into a scrollable transcript, and keeps the
//! conversation open until the user closes the screen.

mod commands;
mod draw;
mod frame;
mod hyperlinks;
mod im_setup;
pub(crate) mod image_protocol;
mod input;
mod keymap;
mod login;
mod main_screen;
mod paint;
mod preferences;
mod program_status;
mod run;
mod selection;
mod session_transcript;
mod terminal_colors;
mod theme;
mod trust_prompt;
mod widgets;
mod workers;

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    env,
    ffi::OsString,
    fs::File,
    io::{self, Cursor, IsTerminal, Read, Write},
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::{Parser, ValueEnum};
use commands::*;
#[cfg(unix)]
use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{
    cursor::{Hide, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    execute,
    style::{Print, ResetColor},
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use frame::FrameClock;
use hyperlinks::{HyperlinkHit, hit_at, line_hyperlink_hits, open_url};
use image::{GenericImageView, ImageFormat, ImageReader, Limits};
use image_protocol::{ImagePainter, ImagePlacement, ImageProtocol, PreviewCell};
use input::*;
use program_status::{BlockedKind, ProgramOutcome, ProgramStatus, ProgramStatusReporter};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::JoinHandle, time};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use vanora_client::{
    RemoteAccess, RemoteCreatedGrant, RemoteDurableEntriesPage, RemoteDurableEntry,
    RemoteDurableTask, RemoteGrantPermission, RemoteModel, RemoteServerClient,
    RemoteSessionConnection, RemoteSessionGrant, RemoteSessionReader, RemoteSessionWriter,
    serialized_record_size,
};
use vanora_core::{
    AgentEvent, AgentQueueHandle, AgentSession, AssistantStreamEvent, BRANCH_SUMMARY_ENTRY_KIND,
    BashControlHandle, BashExecutionResult, BranchSummaryData, COMPACTION_ENTRY_KIND,
    CancellationToken, CompactionEntryData, ConfiguredProviderModels, DEFAULT_HTTP_IDLE_TIMEOUT_MS,
    EntryId, GoalState, GoalStatus, LocalToolFileSystem, ModelConfig, ModelCycleDirection,
    ModelRecord, NavigateTreeOptions, PermissionMode, PreferredTransport, PromptTemplateCommand,
    PromptTemplates, ProviderApi, ProviderKind, ProviderRequestOptions, QueueMode, RawImageContent,
    RunConfig, ScopedModel, SessionDefaults, SessionId, SessionReadHandle, SessionStore, Skill,
    SkillCatalog, TaskCompletionNotificationMode, TaskCompletionOutcome, ThinkingLevel,
    ThinkingSelection, TodoItem, TodoState, TodoStatus, ToolExecutionMode, ToolFileSystem,
    ToolPath, VanoraSettings, format_http_idle_timeout,
    interaction::{
        InteractionClient, InteractionEvent, InteractionKind, InteractionReceiver,
        InteractionRequest, InteractionResponse, PermissionDecision, PlanDecision,
    },
    permissions::PermissionPreset,
    plugins::{PluginCommandSpec, PluginLoadConfig, PluginManager, load_plugins},
};
use vanora_protocol::{
    CompactResult, InteractionKind as RpcInteractionKind,
    InteractionResponse as RpcInteractionResponse, InteractionResponseMessage,
    InteractionResponseType, MAX_SESSION_HISTORY_PAGE_ENTRIES, MAX_WEBSOCKET_MESSAGE_BYTES,
    PermissionDecision as RpcPermissionDecision, PermissionPreset as RpcPermissionPreset,
    PlanDecision as RpcPlanDecision, QueuedInputResult, RpcCommand, RpcCycleDirection,
    RpcInputRecord, RpcOutputRecord, RpcQueueMode, RpcThinkingLevel,
};
use widgets::{markdown::MarkdownLayout, status::SearchButton, text};

/// Pi's warning when an Anthropic subscription credential may bill extra usage.
const ANTHROPIC_SUBSCRIPTION_AUTH_WARNING: &str = "Anthropic subscription auth is active. Third-party harness usage draws from extra usage and is billed per token, not your Claude plan limits. Manage extra usage at https://claude.ai/settings/usage. Disable this warning in /settings.";

/// Whether this argv opens the interactive frontend instead of the headless CLI.
///
/// Help and version requests stay with the CLI parser, and a positional prompt
/// keeps the headless path. `vanora` with no arguments is the TUI; TUI-only
/// options route here as well.
pub fn is_interactive_invocation(argv: impl IntoIterator<Item = OsString>) -> bool {
    Args::try_parse_from(argv)
        .map(|args| args.prompt.is_empty())
        .unwrap_or(false)
}

#[derive(Debug, Parser)]
#[command(
    name = "vanora",
    version,
    about = "Terminal frontend for the Vanora agent"
)]
struct Args {
    /// Provider to use. Defaults to VANORA_PROVIDER or Pi's initial-model selection.
    #[arg(long)]
    provider: Option<String>,

    /// Provider model ID. Defaults to Pi's initial-model selection in local mode.
    #[arg(long)]
    model: Option<String>,

    /// Provider API base URL.
    #[arg(long)]
    base_url: Option<String>,

    /// Google Cloud project ID for Vertex AI ADC.
    #[arg(long)]
    google_cloud_project: Option<String>,

    /// Google Cloud location for Vertex AI ADC.
    #[arg(long)]
    google_cloud_location: Option<String>,

    /// Native chat API. Required when the selected provider exposes multiple APIs.
    #[arg(long)]
    api: Option<ProviderApi>,

    /// Provider reasoning effort. `off` clears provider-configured reasoning.
    #[arg(long, value_enum)]
    thinking: Option<ThinkingArg>,

    /// Comma-separated model patterns for Ctrl+P cycling. Overrides
    /// `enabledModels` for this session; the last occurrence wins.
    #[arg(long, value_name = "PATTERNS", action = clap::ArgAction::Append)]
    models: Vec<String>,

    /// Choose the initial TUI theme without changing the saved preference.
    #[arg(long = "use-theme")]
    use_theme: Option<String>,

    /// Pi-style keybindings JSON. Defaults to ~/.vanora/keybindings.json.
    #[arg(long, value_name = "PATH")]
    keybindings: Option<PathBuf>,

    /// Provider credential. Falls back to the provider-specific environment variables.
    #[arg(long)]
    api_key: Option<String>,

    /// Tool permission policy.
    #[arg(long, value_enum, default_value_t = PermissionModeArg::Ask)]
    permission_mode: PermissionModeArg,

    /// Permission preset: ask-for-approval, approve-for-me, full-access, or read-only.
    #[arg(
        long,
        value_name = "PRESET",
        value_parser = [
            "ask-for-approval",
            "approve-for-me",
            "full-access",
            "read-only",
        ]
    )]
    permission_preset: Option<String>,

    /// Resume a session stored under `~/.vanora/sessions`.
    #[arg(long)]
    resume: Option<vanora_core::SessionId>,

    /// Connect to a Vanora server instead of running a local agent.
    #[arg(long)]
    server: Option<String>,

    /// Bearer token for --server. Falls back to VANORA_SERVER_TOKEN.
    #[arg(long)]
    server_token: Option<String>,

    /// Attach to the user-level Vanora daemon, starting it when it is not
    /// running. Uses a new session unless --session is given.
    #[arg(long)]
    daemon: bool,

    /// Attach to this remote session ID instead of choosing from the server list.
    #[arg(long, conflicts_with = "new_session")]
    session: Option<String>,

    /// Create a new remote session instead of choosing from the server list.
    #[arg(long, conflicts_with = "session")]
    new_session: bool,

    /// Working directory exposed to file tools and used for shell commands.
    /// Defaults to the current directory. Resumed sessions use their recorded
    /// working directory unless this flag is supplied.
    #[arg(long)]
    tool_dir: Option<PathBuf>,

    /// Load a plugin directory. May be repeated.
    #[arg(long = "plugin", value_name = "PATH")]
    plugins: Vec<PathBuf>,

    /// Trust project plugins for this run.
    #[arg(long)]
    trust_project: bool,

    /// Disable plugin loading.
    #[arg(long)]
    no_plugins: bool,

    /// Prefill the prompt editor with this text.
    #[arg(value_name = "PROMPT", num_args = 0..)]
    prompt: Vec<String>,
}

impl Args {
    fn tool_dir(&self) -> PathBuf {
        self.tool_dir.clone().unwrap_or_else(|| PathBuf::from("."))
    }

    fn tool_dir_is_explicit(&self) -> bool {
        self.tool_dir.is_some()
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
#[value(rename_all = "kebab-case")]
enum PermissionModeArg {
    Allow,
    #[default]
    Ask,
    ReadOnly,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "kebab-case")]
enum ThinkingArg {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingArg {
    fn selection(self) -> ThinkingSelection {
        match self {
            Self::Off => ThinkingSelection::Off,
            Self::Minimal => ThinkingSelection::Level(ThinkingLevel::Minimal),
            Self::Low => ThinkingSelection::Level(ThinkingLevel::Low),
            Self::Medium => ThinkingSelection::Level(ThinkingLevel::Medium),
            Self::High => ThinkingSelection::Level(ThinkingLevel::High),
            Self::Xhigh => ThinkingSelection::Level(ThinkingLevel::Xhigh),
            Self::Max => ThinkingSelection::Level(ThinkingLevel::Max),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunState {
    Connecting,
    Editing,
    Running,
    AwaitingInteraction,
    Cancelling,
    Uncertain,
    Unavailable,
}

#[derive(Clone)]
struct SessionSettings {
    provider: ProviderKind,
    api: Option<ProviderApi>,
    model: String,
    api_key: String,
    api_key_override: Option<String>,
    base_url_override: Option<String>,
    request_options: ProviderRequestOptions,
    thinking_selection: ThinkingSelection,
    base_url: Option<String>,
    google_cloud_project: Option<String>,
    google_cloud_location: Option<String>,
    tool_dir: PathBuf,
    agent_user_dir: PathBuf,
    agent_project_dir: PathBuf,
    /// Additional skill paths from settings.
    settings_skill_paths: Vec<PathBuf>,
    /// Additional prompt-template paths from settings.
    settings_prompt_paths: Vec<PathBuf>,
    store: vanora_core::SessionStore,
    permission_mode: PermissionModeArg,
    permission_preset: Option<vanora_core::permissions::PermissionPreset>,
    mcp: vanora_core::McpConfig,
    prompt_templates: Arc<PromptTemplates>,
    skills: Arc<SkillCatalog>,
    scoped_models: Vec<vanora_core::ScopedModel>,
    session_defaults: SessionDefaults,
    task_completion_notification_mode: TaskCompletionNotificationMode,
    settings: Arc<VanoraSettings>,
}

impl SessionSettings {
    fn run_config(&self) -> RunConfig {
        RunConfig {
            provider: self.provider.clone(),
            api: self.api,
            model: self.model.clone(),
            api_key: self.api_key.clone(),
            api_key_override: self.api_key_override.clone(),
            base_url_override: self.base_url_override.clone(),
            base_url: self.base_url.clone(),
            google_cloud_project: self.google_cloud_project.clone(),
            google_cloud_location: self.google_cloud_location.clone(),
            tool_dir: self.tool_dir.clone(),
            no_context_files: false,
            system_prompt: None,
            append_system_prompt: Vec::new(),
            agent_user_dir: self.agent_user_dir.clone(),
            agent_project_dir: self.agent_project_dir.clone(),
            request_options: self.request_options.clone(),
            thinking_selection: self.thinking_selection,
            permission_mode: self.permission_mode.into(),
            permission_preset: self.permission_preset,
            tool_execution_mode: ToolExecutionMode::Parallel,
            mcp: self.mcp.clone(),
            scoped_models: self.scoped_models.clone(),
            auto_resize_images: preferences::current().auto_resize_images,
        }
    }

    fn create_session(&self) -> Result<AgentSession> {
        let mut session = AgentSession::create(
            self.run_config()
                .with_session_defaults(self.session_defaults),
            self.store.clone(),
        )?;
        session.set_settings(Arc::clone(&self.settings));
        session.set_prompt_templates(Arc::clone(&self.prompt_templates));
        session.set_skill_catalog(Arc::clone(&self.skills));
        Ok(session)
    }
}

#[derive(Clone)]
enum SessionMode {
    Local(Box<LocalSessionMode>),
    Remote(Box<RemoteSessionMode>),
}

#[derive(Clone)]
struct LocalSessionMode {
    settings: SessionSettings,
    provider: ProviderKind,
    api: Option<ProviderApi>,
    model: String,
    model_autocomplete_items: Vec<PromptAutocompleteItem>,
    thinking_autocomplete_items: Vec<PromptAutocompleteItem>,
    scoped_model_options: Vec<ScopedModelOption>,
    keymap: keymap::KeymapCell,
    /// Whether the TUI started with no signed-in provider, so `settings` holds the signed-out
    /// placeholder model and every new tab starts signed out.
    signed_out: bool,
    /// The `provider/model` the first login in this TUI switched to; new signed-out tabs switch
    /// to it instead of asking to sign in again.
    login_model: Option<String>,
}

#[derive(Clone)]
struct RemoteSessionMode {
    client: RemoteServerClient,
    access: RemoteAccess,
    model_autocomplete_items: Vec<PromptAutocompleteItem>,
    keymap: keymap::KeymapCell,
}

impl SessionMode {
    async fn create_tab(
        &self,
        id: usize,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Result<Tab> {
        match self {
            Self::Local(local) => {
                let mut tab = Tab::new(NewTabParams {
                    id,
                    session: local.settings.create_session()?,
                    settings: local.settings.clone(),
                    provider: local.provider.clone(),
                    api: local.api,
                    model: local.model.clone(),
                    model_autocomplete_items: local.model_autocomplete_items.clone(),
                    thinking_autocomplete_items: local.thinking_autocomplete_items.clone(),
                    scoped_model_options: local.scoped_model_options.clone(),
                    keymap: local.keymap.clone(),
                    event_tx,
                });
                if local.signed_out {
                    tab.app.enter_signed_out(local.login_model.clone());
                }
                Ok(tab)
            }
            Self::Remote(remote) => {
                let session_id = match remote.access.session_id() {
                    Some(session_id) => session_id.to_owned(),
                    None => remote.client.create_session().await?,
                };
                let connection = remote.client.connect_session(&session_id).await?;
                Ok(Tab::new_remote(
                    id,
                    connection,
                    remote.client.clone(),
                    remote.access.clone(),
                    remote.model_autocomplete_items.clone(),
                    remote.keymap.clone(),
                    event_tx,
                ))
            }
        }
    }

    /// Loads a stored session and its transcript. Both parse the whole session file, so callers
    /// hand this to the blocking pool instead of running it on the event loop.
    fn load_resumed_session(
        &self,
        session_id: SessionId,
    ) -> Result<(AgentSession, Transcript, Vec<String>)> {
        match self {
            Self::Local(local) => {
                let (transcript, prompts) =
                    transcript_and_prompts_from_session(&local.settings.store, session_id)?;
                Ok((
                    AgentSession::resume(
                        local.settings.run_config(),
                        local.settings.store.clone(),
                        session_id,
                    )?,
                    transcript,
                    prompts,
                ))
            }
            Self::Remote(_) => bail!("resume is not available for remote tabs"),
        }
    }

    /// Builds the tab around a session that was already loaded off the event loop.
    fn create_tab_from_resumed(
        &self,
        id: usize,
        session: AgentSession,
        transcript: Transcript,
        prompts: Vec<String>,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Result<Tab> {
        match self {
            Self::Local(local) => {
                let mut tab = Tab::new(NewTabParams {
                    id,
                    session,
                    settings: local.settings.clone(),
                    provider: local.provider.clone(),
                    api: local.api,
                    model: local.model.clone(),
                    model_autocomplete_items: local.model_autocomplete_items.clone(),
                    thinking_autocomplete_items: local.thinking_autocomplete_items.clone(),
                    scoped_model_options: local.scoped_model_options.clone(),
                    keymap: local.keymap.clone(),
                    event_tx,
                });
                tab.app.transcript.merge_history_after_header(transcript);
                for prompt in prompts {
                    tab.app.add_prompt_history(&prompt);
                }
                Ok(tab)
            }
            Self::Remote(_) => bail!("resume is not available for remote tabs"),
        }
    }

    /// Creates the branch and loads it. The store parses and copies the session file, so
    /// callers run this in the blocking pool and build the tab from the result.
    fn create_branched_session(
        &self,
        source_id: SessionId,
        point: BranchPoint,
    ) -> Result<(AgentSession, Transcript, Vec<String>)> {
        match self {
            Self::Local(local) => {
                let at = match point {
                    BranchPoint::Current => local.settings.store.load(source_id)?.active_leaf,
                    BranchPoint::At(entry) => entry,
                };
                let branch = local.settings.store.create_branch(source_id, at)?;
                let session = AgentSession::resume(
                    local.settings.run_config(),
                    local.settings.store.clone(),
                    branch.id,
                )?;
                let (transcript, prompts) =
                    transcript_and_prompts_from_session(&local.settings.store, branch.id)?;
                Ok((session, transcript, prompts))
            }
            Self::Remote(_) => bail!("branch selection is not available for remote tabs"),
        }
    }
}

type ModelCatalogRefreshResult = std::result::Result<Vec<PromptAutocompleteItem>, String>;

/// A stored session loaded off the event loop, or why it could not be. Boxed in [`UiEvent`] because
/// the session and its transcript are far larger than the other payloads.
type ResumedSessionResult = std::result::Result<(AgentSession, Transcript, Vec<String>), String>;

enum UiEvent {
    PromptAutocompleteResults {
        request_id: u64,
        key: PromptAutocompleteKey,
        items: Vec<PromptAutocompleteItem>,
        explicit_tab: bool,
    },
    PromptCommandsLoaded {
        items: Vec<PromptAutocompleteItem>,
        reload: bool,
    },
    /// A stored session loaded off the event loop, ready to become a tab.
    TabResumed {
        result: Box<ResumedSessionResult>,
    },
    /// A branch created and loaded off the event loop, ready to become a tab.
    BranchedTabReady {
        result: Box<ResumedSessionResult>,
        prompt: Option<String>,
    },
    /// The `/resume` picker rows listed off the event loop.
    SessionsLoaded {
        request_id: u64,
        current_dir: Option<PathBuf>,
        current_session: Option<SessionId>,
        result: std::result::Result<Vec<SessionPickerItem>, String>,
    },
    QueueModesInfo {
        steering: Option<QueueMode>,
        follow_up: Option<QueueMode>,
        error: Option<String>,
        announce: bool,
    },
    CommandRefreshFailed(String),
    ModelCatalogRefreshed {
        request_id: u64,
        provider: String,
        result: ModelCatalogRefreshResult,
    },
    Agent(AgentEvent),
    AgentState {
        goal: GoalState,
        todos: TodoState,
        plan_active: bool,
        permission_preset: Option<PermissionPreset>,
    },
    /// A `/goal` mutation applied by the session worker.
    GoalChanged {
        goal: GoalState,
        message: String,
    },
    /// A `/goal` mutation the session worker rejected.
    GoalChangeFailed {
        message: String,
    },
    /// A `/plan` mutation applied by the session worker.
    PlanChanged {
        active: bool,
        message: String,
    },
    /// A `/plan` mutation the session worker rejected.
    PlanChangeFailed {
        message: String,
    },
    /// A `/permissions` preset applied by the session worker.
    PermissionPresetChanged {
        preset: PermissionPreset,
        message: String,
    },
    /// A `/permissions` preset the session worker rejected.
    PermissionPresetChangeFailed {
        message: String,
    },
    SessionNameInfo(Option<String>),
    /// A step of a running `/sandbox` subcommand, for the status line.
    SandboxCommandProgress(String),
    /// A `/sandbox` subcommand finished: Markdown for the transcript, if
    /// any, and a status line.
    SandboxCommandFinished {
        markdown: Option<String>,
        status: String,
    },
    SessionInfoFinished {
        session_name: Option<String>,
        session_file: Option<PathBuf>,
        stats: Option<vanora_core::SessionStatsSnapshot>,
        error: Option<String>,
        uncertain: bool,
    },
    /// The `/export` writer finished off the event loop.
    ExportFinished {
        result: std::result::Result<PathBuf, String>,
    },
    SessionNameFinished {
        command: String,
        name: Option<String>,
        error: Option<String>,
        uncertain: bool,
        changed: bool,
    },
    EntryLabelFinished {
        target: EntryId,
        label: Option<String>,
        label_timestamp: Option<String>,
        error: Option<String>,
    },
    TreeNavigationFinished {
        editor_text: Option<String>,
        error: Option<String>,
    },
    /// The stored session the `/tree` reader loaded off the event loop.
    LocalTreeLoaded {
        session_id: SessionId,
        snapshot: std::result::Result<vanora_core::SessionReadSnapshot, String>,
    },
    /// The stored session the `/fork` reader loaded off the event loop.
    ForkTargetsLoaded {
        session_id: SessionId,
        snapshot: std::result::Result<vanora_core::SessionSnapshot, String>,
    },
    /// The history a tree navigation re-read off the event loop. Replies from a
    /// superseded read are dropped.
    TranscriptRefreshed {
        id: u64,
        result: std::result::Result<Transcript, String>,
    },
    RemoteTreeLoaded {
        tree: Vec<Value>,
        leaf_id: Option<String>,
        error: Option<String>,
    },
    ContextReloadFinished {
        changed: bool,
        error: Option<String>,
    },
    ModelInfo(serde_json::Value),
    ModelSwitchFinished {
        command: String,
        model_info: Option<serde_json::Value>,
        error: Option<String>,
        uncertain: bool,
    },
    ThinkingInfo(ThinkingSelection),
    ThinkingLevelFinished {
        command: String,
        selection: Option<ThinkingSelection>,
        error: Option<String>,
        uncertain: bool,
    },
    ModelCycleFinished {
        model_info: Option<serde_json::Value>,
        thinking_level: Option<String>,
        error: Option<String>,
        uncertain: bool,
    },
    ThinkingCycleFinished {
        level: Option<String>,
        error: Option<String>,
        uncertain: bool,
    },
    BashStarted {
        command: String,
        exclude_from_context: bool,
    },
    BashOutput {
        chunk: String,
    },
    BashFinished {
        command: String,
        result: Option<BashExecutionResult>,
        error: Option<String>,
    },
    AgentSettingsInfo {
        auto_compaction_enabled: bool,
        auto_retry_enabled: bool,
        refresh_sync_id: Option<u64>,
    },
    AgentSettingsRefreshFailed {
        sync_id: u64,
    },
    AgentSettingFinished {
        command: String,
        sync_id: u64,
        setting: AutoAgentSetting,
        enabled: Option<bool>,
        error: Option<String>,
        uncertain: bool,
    },
    ImageAutoResizeFinished {
        enabled: Option<bool>,
        error: Option<String>,
    },
    /// The local session selected a new transport for subsequent requests.
    TransportFinished {
        transport: PreferredTransport,
    },
    /// The local session applied the install-telemetry setting.
    InstallTelemetryFinished {
        enabled: bool,
    },
    ManualCompactionFinished {
        command: String,
        result: Option<CompactResult>,
        error: Option<String>,
        uncertain: bool,
    },
    QueueInputFinished {
        request: QueuedInputRequest,
        error: Option<String>,
        uncertain: bool,
    },
    QueueDraftRestored(QueueDraftRestore),
    QueueClearUncertain,
    /// Queued steering and follow-up texts reported by a remote session snapshot.
    RemoteQueueTexts {
        steering: Vec<String>,
        follow_up: Vec<String>,
    },
    SessionStats(Option<vanora_core::SessionStatsSnapshot>),
    Interaction(UiInteractionRequest),
    InteractionWithdrawn(u64),
    Interrupted,
    PromptFinished {
        error: Option<String>,
    },
    RemoteInteractionResolved(u64),
    RemoteHistoryLoaded(Transcript),
    LastAssistantText(String),
    ClipboardPasteFinished {
        target: ClipboardPasteTarget,
        payload: ClipboardPayload,
    },
    ClipboardCopyFinished {
        text: String,
        truncated: bool,
        system_error: Option<String>,
        source: ClipboardCopySource,
    },
    /// The `/copy` reader found no message to copy.
    AssistantCopyUnavailable {
        error: Option<String>,
    },
    RemoteHistoryFailed(String),
    RemotePassEnded,
    RemoteObservedSettlement {
        success: bool,
    },
    RemotePromptSucceeded,
    RemotePromptRecovered,
    RemoteTurnInterrupted,
    RemotePromptFailed(String),
    RemoteProtocolError(String),
    RemoteProtocolMismatch(String),
    RemoteReconnecting(String),
    RemoteReconnected {
        status: String,
        active_prompt: bool,
    },
    RemoteEventsResyncing {
        active_prompt: bool,
    },
    RemoteHistoryReloaded(Transcript),
    RemoteAuthorizationFailed(String),
    DurableTasksLoaded {
        result: std::result::Result<Vec<RemoteDurableTask>, String>,
    },
    DurableTaskDetailLoaded {
        task_id: i64,
        result: std::result::Result<(RemoteDurableTask, RemoteDurableEntriesPage), String>,
    },
    DurableEntriesPageLoaded {
        task_id: i64,
        result: std::result::Result<RemoteDurableEntriesPage, String>,
    },
}

enum UiInteractionRequest {
    Local(InteractionRequest),
    Remote { id: u64, kind: InteractionKind },
}

struct RemoteInteractionReply {
    id: u64,
    response: RpcInteractionResponse,
}

#[derive(Default)]
struct ActiveRemotePrompt {
    id: Option<String>,
    run_id: Option<String>,
    error: Option<String>,
    acknowledged: bool,
    cancelled: bool,
    agent_started: bool,
    failure_reported: bool,
}

impl ActiveRemotePrompt {
    fn begin(&mut self, id: String) {
        self.id = Some(id);
        self.run_id = None;
        self.error = None;
        self.acknowledged = false;
        self.cancelled = false;
        self.agent_started = false;
        self.failure_reported = false;
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

struct PendingRemoteSettlement {
    success: bool,
    error: Option<String>,
}

impl UiInteractionRequest {
    fn kind(&self) -> &InteractionKind {
        match self {
            Self::Local(request) => request.kind(),
            Self::Remote { kind, .. } => kind,
        }
    }

    fn remote_id(&self) -> Option<u64> {
        match self {
            Self::Local(_) => None,
            Self::Remote { id, .. } => Some(*id),
        }
    }

    fn local_id(&self) -> Option<u64> {
        match self {
            Self::Local(request) => Some(request.id()),
            Self::Remote { .. } => None,
        }
    }

    fn respond(self, response: InteractionResponse) -> Result<Option<RemoteInteractionReply>> {
        match self {
            Self::Local(request) => {
                request.respond(response)?;
                Ok(None)
            }
            Self::Remote { id, .. } => Ok(Some(RemoteInteractionReply {
                id,
                response: match response {
                    InteractionResponse::Answer(answer) => RpcInteractionResponse::Answer(answer),
                    InteractionResponse::Permission(decision) => {
                        RpcInteractionResponse::Permission(match decision {
                            PermissionDecision::AllowOnce => RpcPermissionDecision::AllowOnce,
                            PermissionDecision::AllowSession => RpcPermissionDecision::AllowSession,
                            PermissionDecision::Deny => RpcPermissionDecision::Deny,
                        })
                    }
                    InteractionResponse::Plan(decision) => {
                        RpcInteractionResponse::Plan(match decision {
                            PlanDecision::Execute => RpcPlanDecision::Execute,
                            PlanDecision::KeepPlanning => RpcPlanDecision::KeepPlanning,
                            PlanDecision::Deny => RpcPlanDecision::Deny,
                        })
                    }
                },
            })),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CancelCommand {
    Idle,
    User,
    Shutdown,
}

const MAX_PROMPT_UNDO_STEPS: usize = 100;

struct PromptSnapshot {
    prompt: String,
    cursor: usize,
    prompt_pastes: BTreeMap<u64, Arc<str>>,
    prompt_paste_counter: u64,
}

struct PromptHistoryDraft {
    prompt: String,
    cursor: usize,
    prompt_pastes: BTreeMap<u64, Arc<str>>,
    prompt_paste_counter: u64,
}

struct PromptPasteMarker {
    id: u64,
    byte_start: usize,
    byte_end: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptAction {
    Other,
    Kill,
    Yank,
}

/// The ring of killed text: `Ctrl+Y` yanks the newest entry and `Alt+Y` cycles to the entry before
/// it. The prompt editor and the transcript search share the ring, so a kill in one can be yanked
/// in the other.
#[derive(Default)]
pub(crate) struct KillRing {
    entries: VecDeque<String>,
}

impl KillRing {
    /// Records `killed`, merging it into the newest entry while a run of kills continues.
    pub(crate) fn kill(&mut self, killed: &str, prepend: bool, accumulate: bool) {
        if accumulate && let Some(last) = self.entries.back_mut() {
            if prepend {
                last.insert_str(0, killed);
            } else {
                last.push_str(killed);
            }
            return;
        }
        self.entries.push_back(killed.to_owned());
    }

    /// The text `Ctrl+Y` yanks.
    pub(crate) fn newest(&self) -> Option<&str> {
        self.entries.back().map(String::as_str)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Moves the newest entry to the front, exposing the entry before it as the newest.
    pub(crate) fn rotate(&mut self) {
        if let Some(newest) = self.entries.pop_back() {
            self.entries.push_front(newest);
        }
    }
}

#[derive(Clone, Copy)]
enum PromptJumpDirection {
    Forward,
    Backward,
}

struct StreamingToolCall {
    id: String,
    name: String,
    arguments: String,
}

struct StreamingTextContent {
    content_index: Option<usize>,
    start_offset: usize,
    streamed: String,
}

struct TuiPrompt {
    text: String,
    images: Vec<RawImageContent>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum QueueInputMode {
    Steer,
    FollowUp,
}

impl QueueInputMode {
    fn label(self) -> &'static str {
        match self {
            Self::Steer => "Steering",
            Self::FollowUp => "Follow-up",
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::Steer => "/steer",
            Self::FollowUp => "/follow-up",
        }
    }
}

fn queue_mode_label(mode: QueueMode) -> &'static str {
    match mode {
        QueueMode::All => "all",
        QueueMode::OneAtATime => "one-at-a-time",
    }
}

fn next_queue_mode(mode: QueueMode) -> QueueMode {
    match mode {
        QueueMode::All => QueueMode::OneAtATime,
        QueueMode::OneAtATime => QueueMode::All,
    }
}

fn rpc_queue_mode(mode: QueueMode) -> RpcQueueMode {
    match mode {
        QueueMode::All => RpcQueueMode::All,
        QueueMode::OneAtATime => RpcQueueMode::OneAtATime,
    }
}

fn queue_mode_from_rpc(mode: RpcQueueMode) -> QueueMode {
    match mode {
        RpcQueueMode::All => QueueMode::All,
        RpcQueueMode::OneAtATime => QueueMode::OneAtATime,
    }
}

#[derive(Clone)]
struct QueuedInputRequest {
    mode: QueueInputMode,
    command: String,
    message: String,
    images: Vec<RawImageContent>,
    image_source_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueRestoreReason {
    Interrupted,
    Dequeue,
}

struct QueueDraftRestore {
    messages: Vec<String>,
    matched_requests: Vec<QueuedInputRequest>,
    images: Vec<RawImageContent>,
    image_source_bytes: usize,
    unmatched_messages: usize,
    reason: QueueRestoreReason,
}

#[derive(Clone)]
struct ModelSwitchRequest {
    command: String,
    provider: String,
    model_id: String,
}

#[derive(Clone)]
struct ThinkingLevelRequest {
    command: String,
    selection: ThinkingSelection,
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum AutoAgentSetting {
    Compaction,
    Retry,
}

impl AutoAgentSetting {
    fn label(self) -> &'static str {
        match self {
            Self::Compaction => "automatic compaction",
            Self::Retry => "automatic retry",
        }
    }
}

struct AgentSettingCompletion {
    sync_id: u64,
    setting: AutoAgentSetting,
    enabled: Option<bool>,
    error: Option<String>,
    uncertain: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PromptAutocompleteKey {
    prefix: String,
    replacement_start: usize,
    cursor_byte: usize,
    context: PromptAutocompleteContext,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PromptAutocompleteContext {
    Path,
    FilePath,
    SlashCommand,
    CommandArgument { command: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PromptAutocompleteItem {
    value: String,
    label: String,
    description: String,
    is_directory: bool,
}

struct PromptAutocompleteMenu {
    items: Vec<PromptAutocompleteItem>,
    selected: usize,
}

#[derive(Clone)]
struct AgentSettingRequest {
    command: String,
    sync_id: u64,
    setting: AutoAgentSetting,
    enabled: bool,
}

#[derive(Clone, Copy)]
struct SharedAgentSettingPending {
    sync_id: u64,
    setting: AutoAgentSetting,
    owner_tab_id: usize,
    uncertain: bool,
}

#[derive(Clone)]
struct ManualCompactionRequest {
    command: String,
    custom_instructions: Option<String>,
}

#[derive(Clone)]
struct SessionNameRequest {
    command: String,
    name: Option<String>,
    normalized: bool,
}

#[derive(Clone)]
struct SessionInfoRequest {
    session_name: Option<String>,
}

#[derive(Clone)]
enum SessionSettingRequest {
    Model(ModelSwitchRequest),
    CycleModel(ModelCycleDirection),
    PromptCommands,
    Bash {
        command: String,
        exclude_from_context: bool,
    },
    Name(SessionNameRequest),
    EntryLabel {
        target: EntryId,
        label: Option<String>,
    },
    NavigateTree {
        target: EntryId,
        summarize: bool,
        custom_instructions: Option<String>,
    },
    LoadTree,
    ReloadContext,
    SessionInfo(SessionInfoRequest),
    Thinking(ThinkingLevelRequest),
    CycleThinkingLevel,
    Agent(AgentSettingRequest),
    RefreshAgentSettings {
        sync_id: u64,
    },
    Compact(ManualCompactionRequest),
    QueueInput(QueuedInputRequest),
    QueueMode {
        mode: QueueInputMode,
        value: QueueMode,
    },
    ReloadResources {
        templates: Arc<PromptTemplates>,
        skills: Arc<SkillCatalog>,
    },
    PromptCommandsRefresh,
    ScopedModels(Vec<ScopedModel>),
    /// Toggle model-specific image resizing in the owning session.
    ImageAutoResize(bool),
    /// Select the transport for subsequent local-session provider requests.
    Transport(PreferredTransport),
    /// Add or remove Vanora's install-telemetry attribution on the owning
    /// session's provider requests.
    InstallTelemetry(bool),
    /// Apply a user-requested goal action through the owning session.
    Goal(serde_json::Value),
    /// Apply a user-requested plan-mode action through the owning session.
    Plan(serde_json::Value),
    /// Apply a user-requested permission preset through the owning session.
    PermissionPreset(PermissionPreset),
}

struct PendingRemotePrompt {
    text: String,
    image_count: usize,
}

struct ToolCallDetails {
    name: String,
    input: Value,
    output: Option<String>,
    /// The `\n` bytes in `output`, kept as the deltas arrive so the tail trim does not recount the
    /// output on every one of them.
    output_newlines: usize,
    preview_details: Option<Value>,
    result_details: Option<Value>,
    finished: bool,
    output_truncated: bool,
    image_previews: Vec<Vec<Line<'static>>>,
    is_error: bool,
    duration_ms: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ScopedModelOption {
    provider: String,
    model_id: String,
    name: String,
}

impl ScopedModelOption {
    fn key(&self) -> String {
        scoped_model_key(&self.provider, &self.model_id)
    }
}

/// The scoped-models editor's visible rows, pi's `maxVisible`; a page step moves by it.
pub(crate) const SCOPED_MODELS_VISIBLE: usize = 8;

struct ScopedModelsEditor {
    items: Vec<ScopedModelsEditorItem>,
    /// The position in the rows the editor's own search row keeps, not in `items`.
    selected: usize,
    enabled_ids: Option<Vec<String>>,
    dirty: bool,
}

struct ScopedModelsEditorItem {
    provider: String,
    model_id: String,
    key: String,
    name: String,
    current: bool,
}

struct ModelPicker {
    items: Vec<PromptAutocompleteItem>,
    query: LineEditor,
    /// The position in `items` of every row the picker shows, in display order. Rebuilt on open
    /// and whenever the query, scope or items change, never per frame.
    filtered: Vec<usize>,
    selected: usize,
}

impl ModelPicker {
    /// Builds a picker whose rows are the items `query` and the scope keep, in display order.
    fn new(
        items: Vec<PromptAutocompleteItem>,
        query: LineEditor,
        selected: usize,
        scope: ModelScope,
        scoped_models: &[ScopedModel],
        current_model: Option<&str>,
        default_model: Option<&str>,
    ) -> Self {
        let filtered = filtered_model_picker_indices(
            &items,
            &query,
            scope,
            scoped_models,
            current_model,
            default_model,
        );
        Self {
            items,
            query,
            filtered,
            selected,
        }
    }

    /// Rebuilds `filtered` after the query, scope or items changed.
    fn refilter(
        &mut self,
        scope: ModelScope,
        scoped_models: &[ScopedModel],
        current_model: Option<&str>,
        default_model: Option<&str>,
    ) {
        self.filtered = filtered_model_picker_indices(
            &self.items,
            &self.query,
            scope,
            scoped_models,
            current_model,
            default_model,
        );
    }

    /// The item a `filtered` position shows.
    fn filtered_item(&self, position: usize) -> Option<&PromptAutocompleteItem> {
        self.filtered
            .get(position)
            .and_then(|index| self.items.get(*index))
    }

    /// The position of `value` in the rows the picker shows.
    fn filtered_position(&self, value: &str) -> Option<usize> {
        self.filtered
            .iter()
            .position(|index| self.items[*index].value == value)
    }
}

/// The model picker's list scope: every authenticated model, or only the session's scoped models.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ModelScope {
    #[default]
    All,
    Scoped,
}

impl ModelScope {
    fn toggle(self) -> Self {
        match self {
            Self::All => Self::Scoped,
            Self::Scoped => Self::All,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Scoped => "scoped",
        }
    }
}

struct ThemePicker {
    items: Vec<String>,
    selected: usize,
}

/// The `Ask for approval`-style preset list opened by `/permissions`.
struct PermissionPresetPicker {
    selected: usize,
    setting_tx: Option<mpsc::UnboundedSender<SessionSettingRequest>>,
}

/// The picker label for one permission preset.
pub(crate) fn permission_preset_label(preset: PermissionPreset) -> &'static str {
    match preset {
        PermissionPreset::AskForApproval => "Ask for approval",
        PermissionPreset::ApproveForMe => "Approve for me",
        PermissionPreset::FullAccess => "Full access",
        PermissionPreset::ReadOnly => "Read only",
    }
}

/// The picker description for one permission preset.
pub(crate) fn permission_preset_description(preset: PermissionPreset) -> &'static str {
    match preset {
        PermissionPreset::AskForApproval => {
            "workspace writes allowed · ask before unconfined calls"
        }
        PermissionPreset::ApproveForMe => {
            "unconfined calls are reviewed automatically; uncertain calls ask"
        }
        PermissionPreset::FullAccess => "no sandbox · no prompts",
        PermissionPreset::ReadOnly => "inspection only · all writes denied",
    }
}

struct ThinkingPicker {
    items: Vec<PromptAutocompleteItem>,
    selected: usize,
}

/// The two-list `/settings` picker that edits per-model thinking overrides.
struct ModelThinkingPicker {
    /// The settings file the picker reads on open and writes on confirm.
    settings_path: PathBuf,
    /// The configured models, whose `value` is the `provider/model` settings key.
    models: Vec<PromptAutocompleteItem>,
    /// The overrides read when the picker opened and updated after each write.
    overrides: BTreeMap<String, ThinkingSelection>,
    stage: ModelThinkingStage,
    selected: usize,
}

/// The list [`ModelThinkingPicker`] is showing.
#[derive(Clone, Debug, Eq, PartialEq)]
enum ModelThinkingStage {
    Models,
    Levels { model: String },
}

/// The thinking levels the per-model override picker offers, in effort order.
const MODEL_THINKING_LEVEL_NAMES: [&str; 7] =
    ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// One row of the per-model thinking level list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ModelThinkingLevelChoice {
    Level(ThinkingSelection),
    ClearOverride,
}

/// The level list for `model`: every level, then the clear row when an override exists.
fn model_thinking_level_choices(
    model: &str,
    overrides: &BTreeMap<String, ThinkingSelection>,
) -> Vec<ModelThinkingLevelChoice> {
    let mut choices = MODEL_THINKING_LEVEL_NAMES
        .iter()
        .filter_map(|name| parse_thinking_level_name(name))
        .map(ModelThinkingLevelChoice::Level)
        .collect::<Vec<_>>();
    if overrides.contains_key(model) {
        choices.push(ModelThinkingLevelChoice::ClearOverride);
    }
    choices
}

struct SessionPicker {
    items: Vec<SessionPickerItem>,
    /// The position in `items` of every row the picker shows, in display order. Rebuilt on open
    /// and whenever the query, scope, filters, sort or items change, never per frame.
    filtered: Vec<usize>,
    selected: usize,
    rename: Option<SessionRenameEditor>,
    query: LineEditor,
    scope: SessionScope,
    /// The session awaiting a delete confirmation; `None` keeps normal picker input.
    pending_delete: Option<SessionId>,
    sort: SessionSort,
    /// The current tab's working directory; the `Current` scope filters on it and `None` behaves
    /// like `All`.
    current_dir: Option<PathBuf>,
    /// The session the tab has open; the picker marks that row as the current session.
    current_session: Option<SessionId>,
    /// Whether the rows show the session file instead of the last-message age; Ctrl+P toggles it.
    show_path: bool,
    /// Whether only sessions with a display name are listed; Ctrl+N toggles it.
    named_only: bool,
}

struct SessionRenameEditor {
    session_id: SessionId,
    name: String,
    cursor: usize,
}

struct SessionPickerItem {
    id: SessionId,
    /// The row label: the display name, else the first-message preview, else `(unnamed)`.
    name: String,
    /// The name the user set; the `Named` filter keeps only sessions that have one.
    display_name: Option<String>,
    entries: usize,
    cwd: Option<PathBuf>,
    /// Newest user or assistant message on the selected branch; the row shows its age.
    last_message_at_ms: Option<u64>,
    /// The session file; Ctrl+P shows it in place of the age.
    path: Option<PathBuf>,
    /// The session this one was forked from; the `Threaded` sort nests it under that parent.
    parent_session: Option<String>,
}

impl SessionPickerItem {
    /// Whether the user named the session; the named filter and its status count keep these.
    fn is_named(&self) -> bool {
        self.display_name
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty())
    }
}

impl SessionPicker {
    /// Builds a picker whose rows are every listed session, newest first.
    fn new(
        items: Vec<SessionPickerItem>,
        current_dir: Option<PathBuf>,
        current_session: Option<SessionId>,
    ) -> Self {
        let mut picker = Self {
            filtered: Vec::new(),
            items,
            selected: 0,
            rename: None,
            query: LineEditor::default(),
            scope: SessionScope::All,
            pending_delete: None,
            sort: SessionSort::Threaded,
            current_dir,
            current_session,
            show_path: false,
            named_only: false,
        };
        picker.refilter();
        picker
    }

    /// Rebuilds `filtered` after the query, scope, filters, sort or items changed.
    fn refilter(&mut self) {
        self.filtered = filtered_session_picker_indices(
            &self.items,
            &self.query,
            self.scope,
            self.current_dir.as_deref(),
            self.sort,
            self.named_only,
        );
    }

    /// The item a `filtered` position shows.
    fn filtered_item(&self, position: usize) -> Option<&SessionPickerItem> {
        self.filtered
            .get(position)
            .and_then(|index| self.items.get(*index))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionScope {
    All,
    Current,
}

impl SessionScope {
    fn toggle(self) -> Self {
        match self {
            Self::All => Self::Current,
            Self::Current => Self::All,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionSort {
    Threaded,
    Recent,
    Name,
    Fuzzy,
}

impl SessionSort {
    fn toggle(self) -> Self {
        match self {
            Self::Threaded => Self::Recent,
            Self::Recent => Self::Name,
            Self::Name => Self::Fuzzy,
            Self::Fuzzy => Self::Threaded,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Threaded => "Threaded",
            Self::Recent => "Recent",
            Self::Name => "Name",
            Self::Fuzzy => "Fuzzy",
        }
    }
}

/// The sessions the picker shows: `Current` keeps the sessions created in the tab's working
/// directory, `named_only` keeps the sessions the user named, and a non-empty query keeps the
/// names or ids that contain it, case-insensitively.
/// `Recent` keeps the store's newest-first order; `Name` sorts by lowercased name; `Threaded`
/// keeps that order at every tree level, after each parent.
fn filtered_session_picker_indices(
    items: &[SessionPickerItem],
    query: &str,
    scope: SessionScope,
    current_dir: Option<&Path>,
    sort: SessionSort,
    named_only: bool,
) -> Vec<usize> {
    // pi's `re:` prefix searches names and IDs as a regular expression; an invalid expression
    // matches nothing rather than silently falling back to a substring. A quoted query keeps its
    // words together as one phrase.
    let phrase = query
        .strip_prefix('"')
        .and_then(|query| query.strip_suffix('"'))
        .map(str::to_lowercase);
    let regex = query
        .strip_prefix("re:")
        .map(|pattern| regex::Regex::new(pattern).ok());
    let query = query.to_lowercase();
    let mut filtered = items
        .iter()
        .enumerate()
        .filter(|(_, item)| match scope {
            SessionScope::All => true,
            SessionScope::Current => current_dir.is_none_or(|dir| item.cwd.as_deref() == Some(dir)),
        })
        .filter(|(_, item)| !named_only || item.is_named())
        .filter(|(_, item)| {
            if query.is_empty() {
                return true;
            }
            let id = item.id.to_string();
            match &regex {
                Some(Some(regex)) => regex.is_match(&item.name) || regex.is_match(&id),
                Some(None) => false,
                None => {
                    let needle = phrase.as_deref().unwrap_or(&query);
                    item.name.to_lowercase().contains(needle) || id.to_lowercase().contains(needle)
                }
            }
        })
        .collect::<Vec<_>>();
    match sort {
        SessionSort::Recent => filtered
            .into_iter()
            .map(|(index, _)| index)
            .collect::<Vec<_>>(),
        SessionSort::Name => {
            filtered.sort_by_cached_key(|(_, item)| item.name.to_lowercase());
            filtered
                .into_iter()
                .map(|(index, _)| index)
                .collect::<Vec<_>>()
        }
        SessionSort::Fuzzy if !query.is_empty() => {
            let query = query.strip_prefix("re:").unwrap_or(&query);
            filtered.sort_by(|left, right| {
                let score = |item: &SessionPickerItem| {
                    autocomplete_fuzzy_score(&format!("{} {}", item.name, item.id), query)
                        .unwrap_or(usize::MIN)
                };
                score(right.1)
                    .cmp(&score(left.1))
                    .then_with(|| left.1.name.cmp(&right.1.name))
            });
            filtered
                .into_iter()
                .map(|(index, _)| index)
                .collect::<Vec<_>>()
        }
        SessionSort::Fuzzy => filtered
            .into_iter()
            .map(|(index, _)| index)
            .collect::<Vec<_>>(),
        SessionSort::Threaded => {
            let indices = filtered
                .into_iter()
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            session_picker_tree_rows(items, &indices)
                .into_iter()
                .map(|row| indices[row.position])
                .collect()
        }
    }
}

/// One row of the `Threaded` order: the item's position in the newest-first list, its depth, and
/// the lines its ancestors draw.
struct SessionPickerTreeRow {
    position: usize,
    depth: usize,
    is_last: bool,
    ancestor_continues: Vec<bool>,
}

/// The `Threaded` order: every root newest first, then its subtree depth first. A parent the
/// filter dropped leaves its children as roots, and a cycle keeps each session once.
fn session_picker_tree_rows(
    items: &[SessionPickerItem],
    filtered: &[usize],
) -> Vec<SessionPickerTreeRow> {
    let positions_by_id = filtered
        .iter()
        .enumerate()
        .map(|(position, index)| (items[*index].id.to_string(), position))
        .collect::<HashMap<_, _>>();
    let mut children = vec![Vec::new(); filtered.len()];
    let mut roots = Vec::new();
    for position in 0..filtered.len() {
        let parent = items[filtered[position]]
            .parent_session
            .as_deref()
            .and_then(|parent| positions_by_id.get(parent))
            .copied()
            .filter(|parent| *parent != position);
        match parent {
            Some(parent) => children[parent].push(position),
            None => roots.push(position),
        }
    }
    let mut rows = Vec::with_capacity(filtered.len());
    let mut visited = vec![false; filtered.len()];
    let mut pending = roots
        .into_iter()
        .rev()
        .map(|position| (position, 0, false, Vec::new()))
        .collect::<Vec<_>>();
    push_session_picker_tree_rows(&mut pending, &mut visited, &children, &mut rows);
    for position in 0..filtered.len() {
        if visited[position] {
            continue;
        }
        pending.push((position, 0, false, Vec::new()));
        push_session_picker_tree_rows(&mut pending, &mut visited, &children, &mut rows);
    }
    rows
}

/// Walks the pending subtree starts depth first, skipping sessions a cycle already emitted.
fn push_session_picker_tree_rows(
    pending: &mut Vec<(usize, usize, bool, Vec<bool>)>,
    visited: &mut [bool],
    children: &[Vec<usize>],
    rows: &mut Vec<SessionPickerTreeRow>,
) {
    while let Some((position, depth, is_last, ancestor_continues)) = pending.pop() {
        if visited[position] {
            continue;
        }
        visited[position] = true;
        rows.push(SessionPickerTreeRow {
            position,
            depth,
            is_last,
            ancestor_continues: ancestor_continues.clone(),
        });
        let continues = depth > 0 && !is_last;
        let child_count = children[position].len();
        for (child_slot, child) in children[position].iter().enumerate().rev() {
            let mut child_ancestor_continues = ancestor_continues.clone();
            child_ancestor_continues.push(continues);
            pending.push((
                *child,
                depth + 1,
                child_slot + 1 == child_count,
                child_ancestor_continues,
            ));
        }
    }
}

/// The `Threaded` row prefixes, aligned with `filtered`: a root has none, and a child gets one
/// `│  ` or three spaces per ancestor and a `├─ ` or `└─ ` branch. Other sorts stay flat.
fn session_picker_tree_prefixes(
    items: &[SessionPickerItem],
    filtered: &[usize],
    sort: SessionSort,
) -> Vec<String> {
    let mut prefixes = vec![String::new(); filtered.len()];
    if sort != SessionSort::Threaded {
        return prefixes;
    }
    for row in session_picker_tree_rows(items, filtered) {
        if row.depth == 0 {
            continue;
        }
        let mut prefix = row
            .ancestor_continues
            .iter()
            .map(|continues| if *continues { "│  " } else { "   " })
            .collect::<String>();
        prefix.push_str(if row.is_last { "└─ " } else { "├─ " });
        prefixes[row.position] = prefix;
    }
    prefixes
}

/// The session items the picker shows, in display order.
///
/// The picker itself reads its cached `filtered` indices; the tests that compare against the
/// frozen renderer still build the list here.
#[cfg_attr(not(test), allow(dead_code))]
fn filtered_session_picker_items<'a>(
    items: &'a [SessionPickerItem],
    query: &str,
    scope: SessionScope,
    current_dir: Option<&Path>,
    sort: SessionSort,
    named_only: bool,
) -> Vec<&'a SessionPickerItem> {
    filtered_session_picker_indices(items, query, scope, current_dir, sort, named_only)
        .into_iter()
        .map(|index| &items[index])
        .collect()
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The picker's relative age for the last message, in pi's units: `now` under a minute, then
/// minutes under an hour, hours under a day, days under a week, weeks under a month, months
/// under a year, and years. A session without a message shows `-`.
fn session_picker_age_label(last_message_at_ms: Option<u64>, now_ms: u64) -> String {
    const MINUTE_MS: u64 = 60_000;
    const HOUR_MS: u64 = 3_600_000;
    const DAY_MS: u64 = 86_400_000;
    let Some(last_message_at_ms) = last_message_at_ms else {
        return "-".to_owned();
    };
    let age_ms = now_ms.saturating_sub(last_message_at_ms);
    let minutes = age_ms / MINUTE_MS;
    let hours = age_ms / HOUR_MS;
    let days = age_ms / DAY_MS;
    if minutes < 1 {
        "now".to_owned()
    } else if minutes < 60 {
        format!("{minutes}m")
    } else if hours < 24 {
        format!("{hours}h")
    } else if days < 7 {
        format!("{days}d")
    } else if days < 30 {
        format!("{}w", days / 7)
    } else if days < 365 {
        format!("{}mo", days / 30)
    } else {
        format!("{}y", days / 365)
    }
}

/// The picker row's name column. The row's state colour, not a character in the text, marks the
/// session the tab has open, so the column stays the plain name.
fn session_picker_item_label(item: &SessionPickerItem) -> String {
    sanitize_single_line(&item.name)
}

/// The picker row's right-aligned stats: the entry count and the age of the last message.
fn session_picker_item_stats(item: &SessionPickerItem, now_ms: u64) -> String {
    format!(
        "{} {}",
        item.entries,
        session_picker_age_label(item.last_message_at_ms, now_ms)
    )
}

#[derive(Clone, Copy)]
enum BranchPoint {
    Current,
    At(Option<EntryId>),
}

#[derive(Clone, Copy)]
enum BranchPickerKind {
    Fork,
    Tree,
}

struct BranchPicker {
    session_id: SessionId,
    kind: BranchPickerKind,
    items: Vec<BranchPickerItem>,
    selected: usize,
    /// The last entry the cursor sat on, kept across a filter or search that hides it so the
    /// cursor returns to it when the entry becomes visible again.
    last_selected: Option<EntryId>,
    tree: Option<SessionTreeState>,
}

struct BranchPickerItem {
    point: BranchPoint,
    prompt: Option<String>,
    entry_id: Option<EntryId>,
    /// The row content: a fork entry prints one label, a tree entry prints its indented parts.
    row: BranchPickerRow,
}

/// The content of one branch picker row.
enum BranchPickerRow {
    /// The single label line of a fork entry.
    Fork(String),
    /// The indented, coloured parts of a tree entry.
    Tree(TreeRow),
}

/// One tree row split into the parts pi paints with a colour of their own.
struct TreeRow {
    /// The indentation in front of the entry text: three columns per level, ending with the
    /// connector `├`/`└` and the fold glyph `⊞`/`⊟`/`─` at the entry's own level.
    prefix: String,
    /// The `⊞ ` marker of a folded root, which has no connector to carry its fold state.
    fold_marker: &'static str,
    /// Whether this row is a branch segment start: it has visible children and its visible parent
    /// branches, so the fold key folds it.
    foldable: bool,
    /// Whether the entry is on the path to the current leaf.
    on_active_path: bool,
    /// The label pi prints in the warning colour.
    label: Option<String>,
    /// The label's timestamp, already formatted the way pi prints it.
    label_timestamp: Option<String>,
    /// The entry text in the colours of its kind.
    content: Vec<TreeTextRun>,
}

/// One run of a tree entry's text and the theme token pi paints it in.
struct TreeTextRun {
    text: String,
    foreground: Option<&'static str>,
}

#[derive(Clone)]
struct SessionTreeNode {
    parent_id: Option<EntryId>,
    children: Vec<EntryId>,
    text: String,
    /// An assistant message that carries only tool calls. Pi hides these rows in every filter
    /// mode unless the entry is the current leaf.
    tool_call_only: bool,
    label: Option<String>,
    label_timestamp: Option<String>,
}

#[derive(Clone)]
struct SessionTreeState {
    nodes: HashMap<EntryId, SessionTreeNode>,
    roots: Vec<EntryId>,
    active_path: HashSet<EntryId>,
    folded: HashSet<EntryId>,
    leaf: Option<EntryId>,
    filter: SessionTreeFilter,
    search_query: LineEditor,
    show_label_timestamps: bool,
}

struct TreeLabelEditor {
    target: EntryId,
    text: String,
    cursor: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum SessionTreeFilter {
    #[default]
    Default,
    NoTools,
    UserOnly,
    LabeledOnly,
    All,
}

impl SessionTreeFilter {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "default" => Some(Self::Default),
            "no-tools" => Some(Self::NoTools),
            "user-only" => Some(Self::UserOnly),
            "labeled-only" => Some(Self::LabeledOnly),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::NoTools => "no-tools",
            Self::UserOnly => "user-only",
            Self::LabeledOnly => "labeled-only",
            Self::All => "all",
        }
    }

    fn status_label(self) -> &'static str {
        match self {
            Self::Default => "",
            Self::NoTools => " [no-tools]",
            Self::UserOnly => " [user]",
            Self::LabeledOnly => " [labeled]",
            Self::All => " [all]",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Default => Self::NoTools,
            Self::NoTools => Self::UserOnly,
            Self::UserOnly => Self::LabeledOnly,
            Self::LabeledOnly => Self::All,
            Self::All => Self::Default,
        }
    }

    fn previous(self) -> Self {
        match self {
            Self::Default => Self::All,
            Self::NoTools => Self::Default,
            Self::UserOnly => Self::NoTools,
            Self::LabeledOnly => Self::UserOnly,
            Self::All => Self::LabeledOnly,
        }
    }
}

struct SettingsPicker {
    items: Vec<SettingsRow>,
    selected: usize,
}

/// The `Warnings` submenu. It opens from the settings list and leaves it
/// underneath; Escape returns to the list.
struct WarningsPicker {
    settings_path: PathBuf,
    selected: usize,
}

/// One project plugin hash and whether the saved settings trust that exact hash.
struct TrustPlugin {
    name: String,
    hash: String,
    trusted: bool,
}

/// What the saved settings say about the whole project. Vanora trusts plugin
/// hashes rather than directory paths, so a project can be partly trusted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TrustSavedDecision {
    Trusted,
    Untrusted,
    Partial,
}

/// The project trust picker `/trust` opens. It lists the project's plugin hashes
/// and two options: trust every hash, or remove these plugins from the saved
/// trust map. A saved decision only reaches later sessions; the current session
/// line is the full-hash judgment taken when the picker opened.
struct TrustPicker {
    workspace: PathBuf,
    plugins: Vec<TrustPlugin>,
    /// Whether every project hash was trusted when the picker opened.
    session_trusted: bool,
    /// The selected option: `0` trusts every hash, `1` removes them from the
    /// saved trust map.
    selected: usize,
}

/// The two rows the trust picker saves.
const TRUST_PICKER_OPTIONS: [&str; 2] = ["Trust project plugins", "Don't trust project plugins"];

impl TrustPicker {
    fn new(
        workspace: PathBuf,
        plugins: Vec<(String, String)>,
        trusted: &BTreeMap<String, String>,
    ) -> Self {
        let plugins = plugins
            .into_iter()
            .map(|(name, hash)| {
                let trusted = trusted.get(&name) == Some(&hash);
                TrustPlugin {
                    name,
                    hash,
                    trusted,
                }
            })
            .collect::<Vec<_>>();
        let session_trusted = plugins.iter().all(|plugin| plugin.trusted);
        let saved_decision = saved_decision(&plugins);
        let selected = usize::from(saved_decision == TrustSavedDecision::Untrusted);
        Self {
            workspace,
            plugins,
            session_trusted,
            selected,
        }
    }

    fn saved_decision(&self) -> TrustSavedDecision {
        saved_decision(&self.plugins)
    }

    /// Whether option `index` matches the saved project decision, so the picker
    /// marks it the way pi marks its saved path option.
    fn option_is_saved(&self, index: usize) -> bool {
        match self.saved_decision() {
            TrustSavedDecision::Trusted => index == 0,
            TrustSavedDecision::Untrusted => index == 1,
            TrustSavedDecision::Partial => false,
        }
    }

    /// Save the selected option and return the receipt for the status row.
    fn save(&self, settings_path: &Path) -> Result<String> {
        if self.selected == 0 {
            let hashes = self
                .plugins
                .iter()
                .map(|plugin| (plugin.name.clone(), plugin.hash.clone()))
                .collect::<Vec<_>>();
            preferences::merge_trusted_plugins(settings_path, &hashes)?;
            Ok(format!(
                "Trusted {} project plugin(s) for future sessions",
                hashes.len()
            ))
        } else {
            let names = self
                .plugins
                .iter()
                .map(|plugin| plugin.name.clone())
                .collect::<Vec<_>>();
            preferences::remove_trusted_plugins(settings_path, &names)?;
            Ok(format!(
                "Untrusted {} project plugin(s) for future sessions",
                names.len()
            ))
        }
    }
}

/// The project decision saved in `trustedPlugins`: all hashes match, none
/// match, or only some do.
fn saved_decision(plugins: &[TrustPlugin]) -> TrustSavedDecision {
    let trusted = plugins.iter().filter(|plugin| plugin.trusted).count();
    if trusted == 0 {
        TrustSavedDecision::Untrusted
    } else if trusted == plugins.len() {
        TrustSavedDecision::Trusted
    } else {
        TrustSavedDecision::Partial
    }
}

/// The docked picker a mouse row belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PickerMouseTarget {
    Thinking,
    Theme,
    Permissions,
    Session,
    Tree,
    Fork,
    Settings,
    Trust,
    Model,
    ScopedModels,
}

/// What a press on a picker's already-selected row does, which is what its confirm key does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PickerMouseActivate {
    /// Apply the row and close: the model, session, theme and thinking pickers.
    Select,
    /// Open the entry the row stands for: the `/tree` and `/fork` lists.
    Confirm,
    /// Flip the row's value in place: `/settings` and the model scope editor.
    Toggle,
}

/// One selectable row of a docked picker: the item it selects and how a second press activates it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PickerMouseRow {
    target: PickerMouseTarget,
    /// The index `selected` takes, in the space the picker navigates: the filtered list for the
    /// model and session pickers, the picker's own list otherwise.
    item: usize,
    activate: PickerMouseActivate,
}

/// The screen rows a picker panel covers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PickerMousePanel {
    /// The first screen row of the panel, its first row.
    first: u16,
    /// The last screen row of the panel, its last row.
    last: u16,
    target: PickerMouseTarget,
}

/// The picker rows a mouse event in the dock can hit, in screen rows.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct PickerMouseHits {
    /// The panel of every shown picker: a wheel over one moves that picker's selection instead of
    /// scrolling the transcript.
    panels: Vec<PickerMousePanel>,
    /// The selectable rows, in screen order.
    items: Vec<(u16, PickerMouseRow)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SettingsRow {
    Model,
    ThinkingLevel,
    Theme,
    TuiMode,
    FullscreenExitOutput,
    DefaultProjectTrust,
    AutoCompaction,
    AutoRetry,
    TaskCompletionNotifications,
    SteeringMode,
    FollowUpMode,
    Transport,
    HttpIdleTimeout,
    EditorPadding,
    OutputPadding,
    AutocompleteMaxVisible,
    ClearOnShrink,
    HideThinking,
    ShowCacheMissNotices,
    QuietStartup,
    InstallTelemetry,
    DoubleEscape,
    TreeFilter,
    Warnings,
    SkillCommands,
    ShowImages,
    ImageWidth,
    AutoResizeImages,
    BlockImages,
    HardwareCursor,
    TerminalProgress,
    Scrollbar,
    CopyOnSelect,
    WheelScroll,
    Mermaid,
    ModelThinking,
    CodeIndent,
}

impl SettingsRow {
    fn label(self) -> &'static str {
        match self {
            Self::Model => "Model",
            Self::ThinkingLevel => "Thinking level",
            Self::Theme => "Theme",
            Self::TuiMode => "TUI mode",
            Self::FullscreenExitOutput => "Fullscreen exit output",
            Self::DefaultProjectTrust => "Default project trust",
            Self::AutoCompaction => "Auto-compact",
            Self::AutoRetry => "Auto-retry",
            Self::TaskCompletionNotifications => "Task completion notifications",
            Self::SteeringMode => "Steering mode",
            Self::FollowUpMode => "Follow-up mode",
            Self::Transport => "Transport",
            Self::HttpIdleTimeout => "HTTP idle timeout",
            Self::EditorPadding => "Editor padding",
            Self::OutputPadding => "Output padding",
            Self::AutocompleteMaxVisible => "Autocomplete max items",
            Self::ClearOnShrink => "Clear on shrink",
            Self::HideThinking => "Hide thinking",
            Self::ShowCacheMissNotices => "Cache miss notices",
            Self::QuietStartup => "Quiet startup",
            Self::InstallTelemetry => "Install telemetry",
            Self::DoubleEscape => "Double-escape action",
            Self::TreeFilter => "Tree filter mode",
            Self::Warnings => "Warnings",
            Self::SkillCommands => "Skill commands",
            Self::ShowImages => "Show images",
            Self::ImageWidth => "Image width",
            Self::AutoResizeImages => "Auto-resize images",
            Self::BlockImages => "Block images",
            Self::HardwareCursor => "Show hardware cursor",
            Self::TerminalProgress => "Terminal progress",
            Self::Scrollbar => "Fullscreen scrollbar",
            Self::CopyOnSelect => "Copy on select",
            Self::WheelScroll => "Wheel scroll lines",
            Self::Mermaid => "Mermaid diagrams",
            Self::ModelThinking => "Default thinking level per model",
            Self::CodeIndent => "Code block indent",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Model => "Select the model for this session",
            Self::ThinkingLevel => "Reasoning effort for the current model",
            Self::Theme => "Color theme for the interface",
            Self::TuiMode => {
                "Paint in the main screen so finished frames stay in scrollback, or fullscreen; restart to apply"
            }
            Self::FullscreenExitOutput => {
                "Fullscreen exit prints the transcript, or a hint for resuming this session"
            }
            Self::DefaultProjectTrust => {
                "Project plugin trust at startup: ask, always trust, or never load project plugins"
            }
            Self::AutoCompaction => "Automatically compact context when it gets too large",
            Self::AutoRetry => "Automatically retry transient provider errors",
            Self::TaskCompletionNotifications => {
                "Notify when a task settles: always, in the background, or never"
            }
            Self::SteeringMode => {
                "Queued steering: one-at-a-time delivers one message, all delivers the whole queue"
            }
            Self::FollowUpMode => {
                "Queued follow-ups: one-at-a-time delivers one message, all delivers the whole queue"
            }
            Self::Transport => "Preferred transport for providers that support multiple transports",
            Self::HttpIdleTimeout => {
                "Maximum idle gap while waiting for HTTP headers or body chunks. Disable for local models that pause longer than five minutes."
            }
            Self::EditorPadding => "Horizontal padding for input editor (0-3)",
            Self::OutputPadding => {
                "Horizontal padding for messages, tool output, and command output"
            }
            Self::AutocompleteMaxVisible => "Max visible items in autocomplete dropdown (3-20)",
            Self::ClearOnShrink => "Clear empty rows when content shrinks (may cause flicker)",
            Self::HideThinking => {
                "Start with thinking blocks hidden; the thinking toggle flips them"
            }
            Self::ShowCacheMissNotices => {
                "Show transcript notices for cache costs and withheld provider diagnostics"
            }
            Self::QuietStartup => "Hide the startup logo, key hints, and onboarding rows",
            Self::InstallTelemetry => {
                "Send an anonymous version/update ping after changelog-detected updates"
            }
            Self::DoubleEscape => {
                "Action for pressing Escape twice in an empty editor: none, tree, or fork"
            }
            Self::TreeFilter => {
                "Initial session tree filter: default, no-tools, user-only, labeled-only, or all"
            }
            Self::Warnings => "Enable or disable individual warnings",
            Self::SkillCommands => "List /skill:* commands in prompt autocomplete",
            Self::ShowImages => "Render image previews in tool output and messages",
            Self::ImageWidth => "Thumbnail width for image previews in terminal cells (1-200)",
            Self::AutoResizeImages => "Resize images to the model's limits before sending them",
            Self::BlockImages => "Reject clipboard images and hide image previews",
            Self::HardwareCursor => "Keep the terminal cursor visible while the TUI runs",
            Self::TerminalProgress => {
                "Show the terminal's progress indicator while the agent works"
            }
            Self::Scrollbar => {
                "Fullscreen transcript scrollbar: auto shows it briefly after scrolling, always, or hidden"
            }
            Self::CopyOnSelect => "Copy a mouse selection to the clipboard when the drag ends",
            Self::WheelScroll => {
                "Transcript rows per mouse wheel notch: auto, or a value from 1 to 100"
            }
            Self::Mermaid => {
                "Render supported mermaid fences as diagrams, or keep them as code blocks"
            }
            Self::ModelThinking => {
                "Override the default thinking level for specific models; Shift+Tab cycles in-session"
            }
            Self::CodeIndent => "Indentation in front of fenced code lines",
        }
    }

    /// The description with the app's current keybindings, for rows whose copy names a key.
    fn description_for(self, app: &App) -> Cow<'static, str> {
        match self {
            Self::ModelThinking => Cow::Owned(format!(
                "Override the default thinking level for specific models. {} cycles in-session.",
                app.keymap.current().display_keys(keymap::THINKING_CYCLE)
            )),
            _ => Cow::Borrowed(self.description()),
        }
    }
}

/// Pi's five HTTP idle timeout choices, in picker order; zero disables it.
const HTTP_IDLE_TIMEOUT_CHOICES: [u64; 5] = [30_000, 60_000, 120_000, 300_000, 0];

/// The next HTTP idle timeout choice after `timeout_ms`.
fn next_http_idle_timeout(timeout_ms: u64) -> u64 {
    match HTTP_IDLE_TIMEOUT_CHOICES
        .iter()
        .position(|choice| *choice == timeout_ms)
    {
        Some(index) => HTTP_IDLE_TIMEOUT_CHOICES[(index + 1) % HTTP_IDLE_TIMEOUT_CHOICES.len()],
        None => HTTP_IDLE_TIMEOUT_CHOICES[0],
    }
}

/// One finished `!` command, painted as pi's bordered block.
#[derive(Clone, Debug)]
pub(crate) struct BashBlock {
    pub(crate) command: String,
    pub(crate) output: String,
    pub(crate) is_error: bool,
    pub(crate) cancelled: bool,
    pub(crate) exit_code: Option<i32>,
    pub(crate) full_output_path: Option<String>,
    pub(crate) exclude_from_context: bool,
    pub(crate) truncated: bool,
}

/// The rows of one finished `!` command: pi's `BashExecutionComponent` box with the command, the
/// last 20 output rows, the hidden-line count, and the exit/cancel/truncation notice.
fn bash_block_rows(
    block: &BashBlock,
    width: usize,
    expanded: bool,
    expand_key: &str,
) -> Vec<Line<'static>> {
    let color = if block.exclude_from_context {
        "dim"
    } else {
        "bashMode"
    };
    let width = width.max(1);
    let rule = || text::line(vec![text::span(theme::fg(color), "─".repeat(width))]);
    let mut header = text::span(
        theme::fg(color),
        format!("$ {}", sanitize_single_line(&block.command)),
    );
    header.style = header.style.add_modifier(Modifier::BOLD);
    let mut rows = vec![rule(), text::line(vec![header])];
    let output = sanitize_terminal_text(&block.output);
    let lines = output.lines().collect::<Vec<_>>();
    let hidden = lines.len().saturating_sub(20);
    let visible = if expanded {
        lines.as_slice()
    } else {
        &lines[lines.len().saturating_sub(20)..]
    };
    if !visible.is_empty() {
        rows.push(Line::default());
        for line in visible {
            rows.push(text::line(vec![text::span(
                theme::fg("muted"),
                (*line).to_owned(),
            )]));
        }
    }
    let mut status = Vec::new();
    if hidden > 0 {
        status.push(text::line(vec![text::span(
            theme::fg("muted"),
            if expanded {
                format!("({expand_key} to collapse)")
            } else {
                format!("... {hidden} more lines ({expand_key} to expand)")
            },
        )]));
    }
    if block.cancelled {
        status.push(text::line(vec![text::span(
            theme::fg("warning"),
            "(cancelled)",
        )]));
    } else if block.is_error
        && let Some(code) = block.exit_code
    {
        status.push(text::line(vec![text::span(
            theme::fg("error"),
            format!("(exit {code})"),
        )]));
    }
    if block.truncated
        && let Some(path) = block.full_output_path.as_deref()
    {
        status.push(text::line(vec![text::span(
            theme::fg("warning"),
            format!("Output truncated. Full output: {path}"),
        )]));
    }
    if !status.is_empty() {
        rows.push(Line::default());
        rows.extend(status);
    }
    rows.push(rule());
    rows
}

struct Transcript {
    text: String,
    tool_details: BTreeMap<u64, ToolCallDetails>,
    /// The finished `!` command blocks placed by their marker in `text`.
    bash_blocks: BTreeMap<u64, BashBlock>,
    next_bash_id: u64,
    call_detail_ids: HashMap<String, u64>,
    next_detail_id: u64,
    image_preview_count: usize,
    /// The rendered inline image previews, indexed by the marker that places them in `text`.
    inline_previews: Vec<Vec<Line<'static>>>,
    /// Whether new tool-result and message images become previews.
    image_previews_enabled: bool,
    /// The thumbnail width in terminal cells for new image previews.
    image_width_cells: u32,
    /// Tool detail ids in marker order; appended on `record_tool_start` and rebuilt when history is
    /// spliced into the transcript.
    tool_order: Vec<u64>,
    /// Monotonic counter per tool detail so the render cache can re-render only touched blocks.
    detail_revisions: BTreeMap<u64, u64>,
    /// Monotonic counter for text mutations so an unchanged transcript reuses the render cache.
    text_revision: u64,
    /// The laid-out transcript: blocks, their wrapped rows and the per-block line starts.
    layout: RefCell<Option<TranscriptLayout>>,
    /// The shortest length [`Transcript::truncate_text`] cut the text back to since the last
    /// layout, so the next one re-parses the blocks that held the text that is gone.
    truncated_to: std::cell::Cell<Option<usize>>,
    /// Whether a layout at another width is kept while the terminal is being resized; see
    /// [`Transcript::hold_layout_width`].
    hold_layout_width: std::cell::Cell<bool>,
}

impl Default for Transcript {
    fn default() -> Self {
        Self {
            text: String::new(),
            tool_details: BTreeMap::new(),
            bash_blocks: BTreeMap::new(),
            next_bash_id: 0,
            call_detail_ids: HashMap::new(),
            next_detail_id: 0,
            image_preview_count: 0,
            inline_previews: Vec::new(),
            image_previews_enabled: true,
            image_width_cells: TOOL_IMAGE_THUMBNAIL_WIDTH,
            tool_order: Vec::new(),
            detail_revisions: BTreeMap::new(),
            text_revision: 0,
            layout: RefCell::new(None),
            truncated_to: std::cell::Cell::new(None),
            hold_layout_width: std::cell::Cell::new(false),
        }
    }
}

const TOOL_DETAIL_MARKER_PREFIX: &str = "\u{e000}vanora-tool:";
/// One finished `!` command block; the payload is the block id.
const BASH_BLOCK_MARKER_PREFIX: &str = "\u{e000}vanora-bash:";
const TRANSCRIPT_IMAGE_MARKER_PREFIX: &str = "\u{e000}vanora-image:";
const TOOL_DETAIL_MARKER_SUFFIX: char = '\u{e001}';
const MARKDOWN_MARKER_PREFIX: &str = "\u{e000}vanora-md:";
const MARKDOWN_START_MARKER: &str = "\u{e000}vanora-md:start\u{e001}";
const MARKDOWN_END_MARKER: &str = "\u{e000}vanora-md:end\u{e001}";
const TRANSCRIPT_MARKER_LEAD: char = '\u{e000}';
const TRANSCRIPT_THEME_STYLE_MARKER_PREFIX: &str = "\u{e000}vanora-theme-style:";
const TRANSCRIPT_THEME_STYLE_END_MARKER: &str = "\u{e000}vanora-theme-style:end\u{e001}";
/// OSC 133 prompt zones, prefixed to the first and last painted row of a user message.
const OSC133_ZONE_START: &str = "\x1b]133;A\x07";
const OSC133_ZONE_END: &str = "\x1b]133;B\x07";
const OSC133_ZONE_FINAL: &str = "\x1b]133;C\x07";

/// How long a copy confirmation stays in the top-right corner, matching pi's flash.
const CLIPBOARD_FLASH_DURATION: Duration = Duration::from_secs(1);
/// The flash a copy that reached the system or the terminal clipboard shows.
const CLIPBOARD_COPIED_FLASH: &str = "Copied!";
/// The flash a copy both clipboards rejected shows.
const CLIPBOARD_COPY_FAILED_FLASH: &str = "Copy failed";

/// Theme background token that paints a user message as a full-width band.
const USER_MESSAGE_BACKGROUND_TOKEN: &str = "userMessageBg";
const THINKING_START_MARKER: &str = "\u{e000}vanora-thinking:start\u{e001}";
const THINKING_END_MARKER: &str = "\u{e000}vanora-thinking:end\u{e001}";
/// A collapsible compaction, branch, or skill card; the payload after the prefix is
/// `<kind>:<tokensBefore>:<entry id>` and a skill card appends `<name>` as a fourth field.
const SUMMARY_CARD_START_MARKER_PREFIX: &str = "\u{e000}vanora-summary-card:";
const SUMMARY_CARD_END_MARKER: &str = "\u{e000}vanora-summary-card:end\u{e001}";
/// How many rendered tool cards the transcript keeps; a long session paints many more.
const MAX_TOOL_IMAGE_PREVIEWS: usize = 3;
const MAX_TRANSCRIPT_IMAGE_PREVIEWS: usize = 24;
const MAX_MESSAGE_IMAGE_PREVIEWS: usize = 3;
const MAX_TOOL_OUTPUT_UPDATE_BYTES: usize = 50 * 1024;
/// The live `!` output kept for painting; the final result still holds the whole output.
const MAX_LIVE_BASH_BYTES: usize = 50 * 1024;
/// The live `!` lines kept for the box preview.
const MAX_LIVE_BASH_LINES: usize = 2_000;
const MAX_TOOL_OUTPUT_UPDATE_LINES: usize = 2_000;
const MAX_IMAGE_BASE64_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGE_DECODED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 16_384;
const TOOL_IMAGE_THUMBNAIL_WIDTH: u32 = 36;
const TOOL_IMAGE_THUMBNAIL_HEIGHT: u32 = 18;
const MAX_PROMPT_IMAGES: usize = 3;
const MAX_PROMPT_IMAGE_RAW_BYTES: usize = (MAX_IMAGE_BASE64_BYTES / 4) * 3;
const MAX_PROMPT_IMAGE_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TUI_RPC_CORRELATION_ID_BYTES: usize = 128;

impl Transcript {
    fn push_str(&mut self, value: &str) {
        let escaped = Self::escape_reserved_markers(value);
        self.text.push_str(&escaped);
        self.note_text_change();
    }

    fn push_escaped_str(&mut self, value: &str) {
        self.text.push_str(value);
        self.note_text_change();
    }

    fn note_text_change(&mut self) {
        self.text_revision = self.text_revision.wrapping_add(1);
    }

    /// Cuts the text back to `len` bytes, the way a retried or corrected stream drops what it had
    /// streamed. The layout only re-parses the text past the blocks it keeps, so the cut is recorded
    /// for it to drop the blocks that held the removed text.
    fn truncate_text(&mut self, len: usize) {
        if len >= self.text.len() {
            return;
        }
        self.text.truncate(len);
        self.note_text_change();
        let cut = self
            .truncated_to
            .get()
            .map_or(len, |earlier| earlier.min(len));
        self.truncated_to.set(Some(cut));
    }

    fn note_detail_change(&mut self, detail_id: u64) {
        let revision = self.detail_revisions.entry(detail_id).or_insert(0);
        *revision = revision.wrapping_add(1);
    }

    /// Escapes every reserved marker so it paints as text, in one pass instead of one rewrite per
    /// marker prefix: streaming text pays this on every delta.
    fn escape_reserved_markers(value: &str) -> String {
        const ESCAPED_PREFIX: &str = "\u{e000}vanora-text:";
        const PREFIXES: [&str; 6] = [
            TOOL_DETAIL_MARKER_PREFIX,
            BASH_BLOCK_MARKER_PREFIX,
            TRANSCRIPT_IMAGE_MARKER_PREFIX,
            MARKDOWN_MARKER_PREFIX,
            TRANSCRIPT_THEME_STYLE_MARKER_PREFIX,
            SUMMARY_CARD_START_MARKER_PREFIX,
        ];
        if !value.contains(TRANSCRIPT_MARKER_LEAD) {
            return value.to_owned();
        }
        let mut escaped = String::with_capacity(value.len());
        let mut rest = value;
        while let Some(index) = rest.find(TRANSCRIPT_MARKER_LEAD) {
            let (before, from_lead) = rest.split_at(index);
            escaped.push_str(before);
            match PREFIXES
                .iter()
                .find(|prefix| from_lead.starts_with(**prefix))
            {
                Some(prefix) => {
                    escaped.push_str(ESCAPED_PREFIX);
                    rest = &from_lead[prefix.len()..];
                }
                None => {
                    escaped.push(TRANSCRIPT_MARKER_LEAD);
                    rest = &from_lead[TRANSCRIPT_MARKER_LEAD.len_utf8()..];
                }
            }
        }
        escaped.push_str(rest);
        escaped
    }

    fn push(&mut self, value: char) {
        self.text.push(value);
        self.note_text_change();
    }

    fn begin_markdown(&mut self) {
        self.text.push_str(MARKDOWN_START_MARKER);
        self.note_text_change();
    }

    fn end_markdown(&mut self) {
        self.text.push_str(MARKDOWN_END_MARKER);
        self.note_text_change();
    }

    fn begin_theme_style(&mut self, foreground: &str, background: Option<&str>) {
        self.text.push_str(&format!(
            "{TRANSCRIPT_THEME_STYLE_MARKER_PREFIX}start:{foreground}:{}\u{e001}",
            background.unwrap_or_default()
        ));
        self.note_text_change();
    }

    fn end_theme_style(&mut self) {
        self.text.push_str(TRANSCRIPT_THEME_STYLE_END_MARKER);
        self.note_text_change();
    }

    /// Pushes `text` in the theme colour of `foreground`.
    fn push_theme_style(&mut self, foreground: &str, background: Option<&str>, text: &str) {
        self.begin_theme_style(foreground, background);
        self.push_str(text);
        self.end_theme_style();
    }

    fn begin_thinking(&mut self) {
        self.text.push_str(THINKING_START_MARKER);
        self.note_text_change();
    }

    fn end_thinking(&mut self) {
        self.text.push_str(THINKING_END_MARKER);
        self.note_text_change();
    }

    /// Places one finished `!` command in the transcript as a bordered block. The marker keeps its
    /// position when later text arrives, so the box stays where the command ran instead of moving
    /// to the tail of the document.
    fn record_bash_block(&mut self, block: BashBlock) {
        self.next_bash_id = self.next_bash_id.saturating_add(1).max(1);
        let id = self.next_bash_id;
        self.bash_blocks.insert(id, block);
        self.text.push('\n');
        self.text.push_str(&format!(
            "{BASH_BLOCK_MARKER_PREFIX}{id}{TOOL_DETAIL_MARKER_SUFFIX}"
        ));
        self.text.push('\n');
        self.note_text_change();
    }

    fn record_tool_start(&mut self, call_id: String, name: String, input: Value) {
        let detail_id = self
            .call_detail_ids
            .get(&call_id)
            .copied()
            .unwrap_or_else(|| {
                self.next_detail_id = self.next_detail_id.saturating_add(1).max(1);
                let detail_id = self.next_detail_id;
                self.tool_details.insert(
                    detail_id,
                    ToolCallDetails {
                        name: name.clone(),
                        input: input.clone(),
                        output: None,
                        output_newlines: 0,
                        preview_details: None,
                        result_details: None,
                        finished: false,
                        output_truncated: false,
                        image_previews: Vec::new(),
                        is_error: false,
                        duration_ms: None,
                    },
                );
                if !call_id.is_empty() {
                    self.call_detail_ids.insert(call_id.clone(), detail_id);
                }
                self.tool_order.push(detail_id);
                self.text.push('\n');
                self.text.push_str(&tool_detail_marker(detail_id));
                self.text.push('\n');
                self.note_text_change();
                detail_id
            });

        if let Some(detail) = self.tool_details.get_mut(&detail_id) {
            detail.name = name;
            detail.input = input;
        }
        self.note_detail_change(detail_id);
    }

    fn record_tool_preview(&mut self, call_id: &str, details: Value) -> bool {
        let Some(detail_id) = self.call_detail_ids.get(call_id).copied() else {
            return false;
        };
        let Some(detail) = self.tool_details.get_mut(&detail_id) else {
            return false;
        };
        if detail.name != "edit" || detail.finished {
            return false;
        }
        detail.preview_details = Some(details);
        self.note_detail_change(detail_id);
        true
    }

    fn record_tool_end(
        &mut self,
        call_id: &str,
        output: String,
        is_error: bool,
        duration_ms: Option<u64>,
        result_details: Option<Value>,
    ) -> bool {
        let Some(detail_id) = self.call_detail_ids.get(call_id).copied() else {
            return false;
        };
        let Some(detail) = self.tool_details.get_mut(&detail_id) else {
            return false;
        };
        detail.output_newlines = output.bytes().filter(|byte| *byte == b'\n').count();
        detail.output = Some(output);
        if detail.name == "edit" {
            if is_error {
                // A failed write never applied the previewed diff.
                detail.preview_details = None;
            } else if result_details
                .as_ref()
                .is_some_and(|details| details.get("diff").and_then(Value::as_str).is_some())
            {
                detail.preview_details = result_details;
            }
            detail.result_details = None;
        } else {
            detail.preview_details = None;
            detail.result_details = result_details;
        }
        detail.finished = true;
        detail.output_truncated = false;
        detail.is_error = is_error;
        detail.duration_ms = duration_ms;
        self.note_detail_change(detail_id);
        true
    }

    fn record_tool_output(&mut self, call_id: &str, delta: &str, truncated: bool) -> bool {
        if delta.is_empty() && !truncated {
            return false;
        }
        let Some(detail_id) = self.call_detail_ids.get(call_id).copied() else {
            return false;
        };
        let Some(detail) = self.tool_details.get_mut(&detail_id) else {
            return false;
        };
        if truncated {
            detail.output = Some(String::new());
            detail.output_newlines = 0;
            detail.output_truncated = true;
        }
        let output = detail.output.get_or_insert_with(String::new);
        output.push_str(delta);
        detail.output_newlines = detail
            .output_newlines
            .saturating_add(delta.bytes().filter(|byte| *byte == b'\n').count());
        detail.output_truncated |= trim_tool_output_tail(output, &mut detail.output_newlines);
        self.note_detail_change(detail_id);
        true
    }

    fn record_tool_result_images(&mut self, call_id: &str, content: &[Value]) {
        if !self.image_previews_enabled {
            return;
        }
        let available_previews =
            MAX_TRANSCRIPT_IMAGE_PREVIEWS.saturating_sub(self.image_preview_count);
        if available_previews == 0 {
            return;
        }
        let Some(detail_id) = self.call_detail_ids.get(call_id).copied() else {
            return;
        };
        let Some(detail) = self.tool_details.get_mut(&detail_id) else {
            return;
        };
        if !detail.image_previews.is_empty() {
            return;
        }
        let mut images = content
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("image"));
        let Some(first_image) = images.next() else {
            return;
        };
        let image_width_cells = self.image_width_cells;
        detail.image_previews.clear();
        detail.image_previews.push(render_image_preview_with_width(
            first_image,
            image_width_cells,
        ));
        let mut rendered_previews = 1usize;
        let per_result_limit = MAX_TOOL_IMAGE_PREVIEWS.min(available_previews);
        for image in images.by_ref().take(per_result_limit.saturating_sub(1)) {
            detail
                .image_previews
                .push(render_image_preview_with_width(image, image_width_cells));
            rendered_previews = rendered_previews.saturating_add(1);
        }
        if images.next().is_some() {
            detail.image_previews.push(widgets::text::raw_rows(&format!(
                "[Additional image previews omitted (limit: {MAX_TOOL_IMAGE_PREVIEWS} per tool result, {MAX_TRANSCRIPT_IMAGE_PREVIEWS} per transcript).]"
            )));
        }
        self.image_preview_count = self.image_preview_count.saturating_add(rendered_previews);
        self.note_detail_change(detail_id);
    }

    fn record_tool_result_message_images(&mut self, message: &Value) {
        if message.get("role").and_then(Value::as_str) != Some("toolResult") {
            return;
        }
        let Some(call_id) = message.get("toolCallId").and_then(Value::as_str) else {
            return;
        };
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            return;
        };
        self.record_tool_result_images(call_id, content);
    }

    fn record_message_images(&mut self, message: &Value) {
        let role = message.get("role").and_then(Value::as_str);
        if !matches!(role, Some("user" | "assistant")) {
            return;
        }
        let content = message
            .get("content")
            .and_then(Value::as_array)
            .or_else(|| {
                message
                    .get("replay")
                    .and_then(|replay| replay.get("content"))
                    .and_then(Value::as_array)
            });
        let Some(content) = content else {
            return;
        };
        self.record_inline_image_blocks(
            content
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("image")),
        );
    }

    fn record_persisted_user_images(&mut self, payload: &Value) {
        let Some(images) = payload.get("images").and_then(Value::as_array) else {
            return;
        };
        self.record_inline_image_blocks(images.iter());
    }

    fn record_inline_image_blocks<'a>(&mut self, images: impl Iterator<Item = &'a Value>) {
        if !self.image_previews_enabled {
            return;
        }
        let mut images = images.peekable();
        if images.peek().is_none() {
            return;
        }
        let allowed = MAX_MESSAGE_IMAGE_PREVIEWS
            .min(MAX_TRANSCRIPT_IMAGE_PREVIEWS.saturating_sub(self.image_preview_count));
        if allowed == 0 {
            return;
        }
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.push_escaped_str("\n");
        }
        let image_width_cells = self.image_width_cells;
        let mut preview_count = 0usize;
        for image in images.by_ref().take(allowed) {
            let index = self.inline_previews.len();
            self.inline_previews
                .push(render_image_preview_with_width(image, image_width_cells));
            self.push_escaped_str(&transcript_image_marker(index));
            self.push_escaped_str("\n");
            preview_count = preview_count.saturating_add(1);
        }
        if images.next().is_some() {
            self.push_escaped_str(&format!(
                "[Additional image previews omitted (limit: {MAX_MESSAGE_IMAGE_PREVIEWS} per message, {MAX_TRANSCRIPT_IMAGE_PREVIEWS} per transcript).]\n"
            ));
        }
        if preview_count == 0 {
            return;
        }
        self.push_escaped_str("\n");
        self.image_preview_count = self.image_preview_count.saturating_add(preview_count);
    }

    fn record_persisted_tool_result_images(&mut self, payload: &Value) {
        let replay = payload.get("replay");
        let Some(replay) = replay else {
            return;
        };
        let call_id = replay
            .get("tool_call_id")
            .or_else(|| replay.get("toolCallId"))
            .or_else(|| payload.get("id"))
            .and_then(Value::as_str);
        let Some(call_id) = call_id else {
            return;
        };
        let Some(content) = replay.get("content").and_then(Value::as_array) else {
            return;
        };
        self.record_tool_result_images(call_id, content);
    }

    fn tool_detail_ids_in_order(&self) -> &[u64] {
        &self.tool_order
    }

    /// Rescans the transcript text for tool detail markers; only needed when history is spliced in
    /// front of, or replaced by, existing text.
    fn rebuild_tool_order(&mut self) {
        self.tool_order.clear();
        let mut rest = self.text.as_str();
        while let Some(marker_start) = rest.find(TOOL_DETAIL_MARKER_PREFIX) {
            let marker_body = &rest[marker_start + TOOL_DETAIL_MARKER_PREFIX.len()..];
            let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                break;
            };
            if let Ok(detail_id) = marker_body[..marker_end].parse::<u64>()
                && self.tool_details.contains_key(&detail_id)
                && !self.tool_order.contains(&detail_id)
            {
                self.tool_order.push(detail_id);
            }
            rest = &marker_body[marker_end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
        }
    }

    /// Test-only mirror of `with_rendered` returning the concatenated rows, the focused tool's line
    /// and every tool's line; it takes the `RenderKey` inputs one by one.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn render(
        &self,
        expanded_details: &HashSet<u64>,
        focused_detail: Option<u64>,
        width: usize,
        workspace_root: Option<&Path>,
        hide_thinking: bool,
        toggled_thinking: &HashSet<usize>,
        tool_details_key: &str,
    ) -> (String, Option<usize>, Vec<(u64, usize)>) {
        let toggled_summary_cards = HashSet::new();
        let request = TranscriptRenderRequest {
            expanded: expanded_details,
            all_tool_details_expanded: false,
            focused: focused_detail,
            width,
            workspace_root,
            hide_thinking,
            toggled_thinking,
            summary_cards_expanded: false,
            toggled_summary_cards: &toggled_summary_cards,
            tool_details_key,
        };
        let key = RenderKey::new(&request);
        self.refresh_render_cache(&key);
        let cache = self.layout.borrow();
        let cache = cache.as_ref().expect("render cache was refreshed");
        let mut line = 0usize;
        let mut rendered = String::with_capacity(self.text.len());
        let mut focused_detail_offset = None;
        let mut tool_detail_offsets = Vec::new();
        for block in &cache.blocks {
            for tool in &block.tools {
                let tool_line = line + tool.line_offset;
                tool_detail_offsets.push((tool.id, tool_line));
                if focused_detail == Some(tool.id) {
                    focused_detail_offset = Some(tool_line);
                }
            }
            rendered.push_str(&block_text(&block.content.rows));
            line += block.content.rows.len().saturating_sub(1);
        }
        (rendered, focused_detail_offset, tool_detail_offsets)
    }

    /// Renders (or reuses) the block cache and hands the wrapped lines to `f`.
    ///
    /// `draw` keeps the transcript behind `&App`, so the cache lives behind a `RefCell`.
    pub(crate) fn with_rendered<R>(
        &self,
        request: &TranscriptRenderRequest<'_>,
        f: impl FnOnce(&RenderedTranscript<'_>) -> R,
    ) -> R {
        let key = RenderKey::new(request);
        self.refresh_render_cache(&key);
        let cache = self.layout.borrow();
        let cache = cache.as_ref().expect("render cache was refreshed");
        f(&RenderedTranscript {
            blocks: &cache.blocks,
            line_starts: &cache.line_starts,
            plain: &cache.plain,
            tool_detail_lines: &cache.tool_detail_lines,
            user_prompt_lines: &cache.user_prompt_lines,
            thinking_hit_lines: &cache.thinking_hit_lines,
            summary_card_hit_lines: &cache.summary_card_hit_lines,
            focused_line: cache.focused_line,
        })
    }

    /// Keeps a layout laid out at another width instead of laying the transcript out again at the
    /// width a frame asks for, while `hold` is set.
    ///
    /// A window being resized reports a new width for every frame, and each one would lay out
    /// every block again; the frame loop holds the layout while the size keeps changing and lets
    /// go once it settles, so the transcript is laid out at the size the resize ended on. Rows
    /// wider than the screen are clipped by the painter meanwhile.
    pub(crate) fn hold_layout_width(&self, hold: bool) {
        self.hold_layout_width.set(hold);
    }

    /// Brings the layout up to date with the text, the tool details and `requested`.
    ///
    /// A key that only expands, collapses or moves the focus between tool cards renders the blocks
    /// of those cards again, and one that only shows or collapses thinking runs or summary cards
    /// parses their stretch of the text again; any other setting lays the whole transcript out
    /// again. While [`Transcript::hold_layout_width`] is set, a layout at another width keeps its
    /// width.
    fn refresh_render_cache(&self, requested: &RenderKey) {
        let held_key = if self.hold_layout_width.get() {
            self.layout
                .borrow()
                .as_ref()
                .filter(|cache| cache.key.width != requested.width)
                .map(|cache| RenderKey {
                    width: cache.key.width,
                    ..requested.clone()
                })
        } else {
            None
        };
        let key = held_key.as_ref().unwrap_or(requested);
        let truncated_to = self.truncated_to.take();
        let mut slot = self.layout.borrow_mut();
        let cache = match slot.as_mut() {
            Some(cache) if cache.key == *key || cache.key.differs_only_in_toggles(key) => cache,
            _ => {
                *slot = Some(self.build_render_cache(key));
                return;
            }
        };
        let mut dirty_from = None;
        let mut reparse_tail = false;
        if let Some(len) = truncated_to {
            // The blocks the cut reached hold text that is gone; the tail refresh below parses
            // the text again from the first of them.
            cache.reopen_at(len);
        }
        if cache.key != *key {
            let previous = std::mem::replace(&mut cache.key, key.clone());
            dirty_from = self.refresh_render_cache_tool_cards(cache, &previous, key);
            match self.refresh_render_cache_regions(cache, &previous, key) {
                RegionRefresh::Spliced(None) => {}
                RegionRefresh::Spliced(Some(index)) => {
                    dirty_from =
                        Some(dirty_from.map_or(index, |current: usize| current.min(index)));
                }
                RegionRefresh::FromTail(index) => {
                    dirty_from =
                        Some(dirty_from.map_or(index, |current: usize| current.min(index)));
                    reparse_tail = true;
                }
                RegionRefresh::Rebuild => {
                    *slot = Some(self.build_render_cache(key));
                    return;
                }
            }
        }
        debug_assert!(cache.blocks.iter().all(|block| {
            block.hide_thinking == cache.key.hide_thinking
                && block.expanded
                    == block
                        .tools
                        .iter()
                        .any(|tool| cache.key.is_expanded(tool.id))
                && block.focused
                    == block
                        .tools
                        .iter()
                        .any(|tool| cache.key.focused == Some(tool.id))
                && match block.kind {
                    TranscriptBlockKind::Tool(detail_id) => {
                        block.tools.first().is_some_and(|tool| tool.id == detail_id)
                    }
                    TranscriptBlockKind::RawText
                    | TranscriptBlockKind::Markdown
                    | TranscriptBlockKind::Thinking
                    | TranscriptBlockKind::Bash => true,
                }
        }));
        if reparse_tail
            || cache.text_revision != self.text_revision
            || cache.text_len != self.text.len()
        {
            let index = self.refresh_render_cache_tail(cache, key);
            dirty_from = Some(dirty_from.map_or(index, |current: usize| current.min(index)));
        }
        if let Some(index) = self.refresh_render_cache_tool_details(cache, key) {
            dirty_from = Some(dirty_from.map_or(index, |current: usize| current.min(index)));
        }
        if let Some(from) = dirty_from {
            cache.refresh_summaries_from(from);
        }
    }

    fn build_render_cache(&self, key: &RenderKey) -> TranscriptLayout {
        let mut state = TranscriptParseState::default();
        let blocks = self.parse_transcript_blocks(
            &self.text,
            0,
            self.text.len(),
            &mut state,
            key,
            // A full build reads the whole text once; a later tail refresh splits the streamed
            // segment it re-parses.
            false,
        );
        let mut cache = TranscriptLayout {
            key: key.clone(),
            revision: 0,
            consumed: self.text.len(),
            markdown: MarkdownLayout::default(),
            in_markdown: false,
            in_user_message_band: false,
            carried_style: CarriedStyle::default(),
            thinking: ThinkingParsePoint::default(),
            summary_card: None,
            blocks,
            text_len: self.text.len(),
            text_revision: self.text_revision,
            line_starts: Vec::new(),
            tool_detail_lines: Vec::new(),
            user_prompt_lines: Vec::new(),
            thinking_hit_lines: Vec::new(),
            summary_card_hit_lines: Vec::new(),
            focused_line: None,
            plain: RefCell::default(),
        };
        cache.adopt_tail_state();
        cache.refresh_summaries();
        cache
    }

    /// Re-parses the open tail block (and anything appended after it), returning the index of the
    /// first block it rebuilt.
    fn refresh_render_cache_tail(&self, cache: &mut TranscriptLayout, key: &RenderKey) -> usize {
        let consumed = cache.consumed;
        // Blocks are in text order, so the ones the tail starts at are a suffix: dropping them
        // costs the tail, not a pass over every block on every streamed frame.
        let kept = cache
            .blocks
            .partition_point(|block| block.text_start < consumed);
        cache.blocks.truncate(kept);
        let mut first_rebuilt = cache.blocks.len();
        let mut state = TranscriptParseState {
            markdown: cache.markdown.clone(),
            in_markdown: cache.in_markdown,
            in_user_message_band: cache.in_user_message_band,
            carried_style: cache.carried_style,
            thinking: cache.thinking,
            summary_card: cache.summary_card,
            accumulated_ends_with_newline: cache.blocks.last().is_some_and(|block| {
                block
                    .content
                    .rows
                    .last()
                    .is_some_and(widgets::text::is_blank_row)
            }),
        };
        let tail = self.parse_transcript_blocks(
            &self.text,
            consumed,
            self.text.len(),
            &mut state,
            key,
            true,
        );
        let tail_was_empty = tail.is_empty();
        cache.blocks.extend(tail);
        if tail_was_empty && let Some(last) = cache.blocks.last_mut() {
            // Nothing follows the retained block now, so it owns the transcript's final line.
            last.set_lines(key.width, true);
            // The retained block is the rebuilt one, so the line summaries must resume there.
            first_rebuilt = first_rebuilt.saturating_sub(1);
        }
        cache.text_len = self.text.len();
        cache.text_revision = self.text_revision;
        cache.adopt_tail_state();
        first_rebuilt
    }

    /// Re-renders the blocks whose tool details changed since they were cached, returning the index
    /// of the first block it rebuilt.
    fn refresh_render_cache_tool_details(
        &self,
        cache: &mut TranscriptLayout,
        key: &RenderKey,
    ) -> Option<usize> {
        let mut first_rebuilt = None;
        for index in 0..cache.blocks.len() {
            let stale = cache.blocks[index].tools.iter().any(|tool| {
                self.detail_revisions.get(&tool.id).copied().unwrap_or(0) != tool.revision
            });
            if !stale {
                continue;
            }
            self.rerender_cached_block(cache, index, key);
            first_rebuilt.get_or_insert(index);
        }
        first_rebuilt
    }

    /// Renders again the blocks of the tool cards `key` expands, collapses, or focuses differently
    /// from `previous`, the key the layout was built with. Returns the index of the first block it
    /// rebuilt.
    fn refresh_render_cache_tool_cards(
        &self,
        cache: &mut TranscriptLayout,
        previous: &RenderKey,
        key: &RenderKey,
    ) -> Option<usize> {
        debug_assert!(previous.differs_only_in_toggles(key));
        if previous.expanded == key.expanded && previous.focused == key.focused {
            return None;
        }
        let mut first_rebuilt = None;
        for index in 0..cache.blocks.len() {
            let changed = cache.blocks[index]
                .tools
                .iter()
                .any(|tool| previous.tool_card_changes(key, tool.id));
            if !changed {
                continue;
            }
            self.rerender_cached_block(cache, index, key);
            first_rebuilt.get_or_insert(index);
        }
        first_rebuilt
    }

    /// Parses again the stretches of text whose thinking runs or summary cards `key` shows or
    /// collapses differently from `previous`, the key the layout was built with.
    ///
    /// A collapsed run or card renders as one label and consumes its whole text, so toggling one
    /// changes which blocks its stretch becomes. A stretch runs from the block its start marker is
    /// in to the first block after it that starts outside it; when parsing the stretch again
    /// arrives at that block in the state the block started from, every block after it is
    /// unchanged and only the stretch is replaced. A stretch that reaches the open tail, or a
    /// parse that arrives in another state, leaves the rest of the text to the tail refresh.
    fn refresh_render_cache_regions(
        &self,
        cache: &mut TranscriptLayout,
        previous: &RenderKey,
        key: &RenderKey,
    ) -> RegionRefresh {
        if previous.hide_thinking != key.hide_thinking {
            for block in &mut cache.blocks {
                block.hide_thinking = key.hide_thinking;
            }
        }
        let blocks = &cache.blocks;
        let count = blocks.len();
        let mut regions: Vec<(usize, usize)> = Vec::new();

        if previous.hide_thinking != key.hide_thinking
            || previous.toggled_thinking != key.toggled_thinking
        {
            // The runs whose own toggle changed; a run the last block may still start has no
            // upper bound to scan up to.
            let flipped_runs =
                symmetric_difference(&previous.toggled_thinking, &key.toggled_thinking);
            let mut index = 0;
            while index < count {
                let runs_before = blocks[index].thinking_before.runs;
                let starts_changed_run = match blocks.get(index + 1) {
                    Some(next) => (runs_before..next.thinking_before.runs)
                        .any(|run| previous.thinking_run_changes(key, run)),
                    None => {
                        previous.hide_thinking != key.hide_thinking
                            || flipped_runs.iter().any(|run| *run >= runs_before)
                    }
                };
                if !starts_changed_run {
                    index += 1;
                    continue;
                }
                let mut end = index + 1;
                while end < count
                    && blocks[end]
                        .thinking_before
                        .current
                        .is_some_and(|run| previous.thinking_run_changes(key, run))
                {
                    end += 1;
                }
                regions.push((index, end));
                index = end;
            }
        }

        // `summary_cards_expanded` is the same under both keys, so a card changes exactly when
        // its own toggle does.
        let changed_cards =
            symmetric_difference(&previous.toggled_summary_cards, &key.toggled_summary_cards);
        for card in changed_cards {
            // The first block holding the card's rows is the one its start marker is in, unless
            // the parse was already inside the card there.
            let Some(first) = blocks
                .iter()
                .position(|block| block.summary_card == Some(card))
                .filter(|first| blocks[*first].summary_card_before != Some(card))
            else {
                return RegionRefresh::Rebuild;
            };
            let mut end = first + 1;
            while end < count && blocks[end].summary_card_before == Some(card) {
                end += 1;
            }
            regions.push((first, end));
        }

        regions.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (first, end) in regions {
            match merged.last_mut() {
                Some(last) if first < last.1 => last.1 = last.1.max(end),
                _ => merged.push((first, end)),
            }
        }
        // From the last stretch back, so splicing one leaves the indexes of those before it
        // alone; a stretch handed to the tail refresh drops every block after its start.
        let mut first_rebuilt = None;
        let mut tail_from = None;
        for &(first, end) in merged.iter().rev() {
            first_rebuilt = Some(first);
            if !self.splice_reparsed_region(cache, first, end, key) {
                cache.blocks.truncate(first + 1);
                tail_from = Some(first);
            }
        }
        match tail_from {
            Some(first) => {
                cache.adopt_tail_state();
                // The stretches spliced after the fallback all sit before it.
                RegionRefresh::FromTail(first_rebuilt.unwrap_or(first))
            }
            None => RegionRefresh::Spliced(first_rebuilt),
        }
    }

    /// Parses blocks `first..end` again under `key`, and replaces them with the result once the
    /// parse arrives at the start of a cached block in the state that block started from. Returns
    /// whether it did.
    ///
    /// The new parse can close its blocks elsewhere than the old one did: a run that opens again
    /// ends with an end marker that starts a block of its own. Then the parse goes on to the next
    /// cached block, a few blocks at most, before it leaves the rest to the tail refresh.
    fn splice_reparsed_region(
        &self,
        cache: &mut TranscriptLayout,
        first: usize,
        mut end: usize,
        key: &RenderKey,
    ) -> bool {
        /// How many cached blocks past the stretch the parse may go to line up again.
        const MAX_EXTRA_BLOCKS: usize = 8;
        let ends_with_blank_row = |block: &CachedBlock| {
            block
                .content
                .rows
                .last()
                .is_some_and(widgets::text::is_blank_row)
        };
        let state_before =
            |block: &CachedBlock, accumulated_ends_with_newline: bool| TranscriptParseState {
                markdown: block.markdown_before.clone(),
                in_markdown: block.in_markdown_before,
                in_user_message_band: block.in_user_message_band_before,
                carried_style: block.carried_style_before,
                thinking: block.thinking_before,
                summary_card: block.summary_card_before,
                accumulated_ends_with_newline,
            };
        let starts_closed = first
            .checked_sub(1)
            .and_then(|previous| cache.blocks.get(previous))
            .is_some_and(ends_with_blank_row);
        let mut start = cache.blocks[first].text_start;
        let mut state = state_before(&cache.blocks[first], starts_closed);
        let mut parsed: Vec<CachedBlock> = Vec::new();
        for _ in 0..=MAX_EXTRA_BLOCKS {
            let Some(next) = cache.blocks.get(end) else {
                return false;
            };
            let limit = next.text_start;
            // A block at the very end only holds the closer of a segment still open, which
            // belongs to the tail; a cached block before `end` that is still open continues
            // into it.
            if limit >= self.text.len() || !ends_with_blank_row(&cache.blocks[end - 1]) {
                return false;
            }
            let mut blocks =
                self.parse_transcript_blocks(&self.text, start, limit, &mut state, key, true);
            if blocks.last().is_some_and(ends_with_blank_row)
                && let Some(last) = blocks.last_mut()
            {
                // The parse stopped at `limit`, so it wrapped its last block as the transcript's
                // last; blocks follow it here.
                last.set_lines(key.width, false);
            }
            parsed.extend(blocks);
            let next = &cache.blocks[end];
            let closed = parsed.last().is_some_and(ends_with_blank_row);
            if closed
                && state.markdown == next.markdown_before
                && state.in_markdown == next.in_markdown_before
                && state.in_user_message_band == next.in_user_message_band_before
                && state.carried_style == next.carried_style_before
                && state.thinking == next.thinking_before
                && state.summary_card == next.summary_card_before
            {
                let after = cache.blocks.split_off(end);
                cache.blocks.truncate(first);
                cache.blocks.extend(parsed);
                cache.blocks.extend(after);
                return true;
            }
            if !closed && let Some(open) = parsed.pop() {
                // The parse stopped inside a block, which is parsed again from its start
                // together with the next cached block.
                start = open.text_start;
                let open_starts_closed = parsed.last().map_or(starts_closed, ends_with_blank_row);
                state = state_before(&open, open_starts_closed);
            } else {
                start = limit;
            }
            end += 1;
        }
        false
    }

    /// Renders block `index` again from its own text range, with the parse state it started from.
    fn rerender_cached_block(&self, cache: &mut TranscriptLayout, index: usize, key: &RenderKey) {
        let accumulated_ends_with_newline = index
            .checked_sub(1)
            .and_then(|previous| cache.blocks.get(previous))
            .is_some_and(|block| {
                block
                    .content
                    .rows
                    .last()
                    .is_some_and(widgets::text::is_blank_row)
            });
        let (content, tools) =
            self.render_cached_block(&cache.blocks[index], key, accumulated_ends_with_newline);
        let is_last = index + 1 == cache.blocks.len();
        let block = &mut cache.blocks[index];
        block.expanded = tools.iter().any(|tool| key.is_expanded(tool.id));
        block.focused = tools.iter().any(|tool| key.focused == Some(tool.id));
        block.content = content;
        block.tools = tools;
        block.set_lines(key.width, is_last);
    }

    /// The card rows of one tool detail.
    ///
    /// A card renders again whenever its block is rebuilt, and a full layout (a new width, a theme
    /// or preference change) rebuilds every block, so the rows are not kept between layouts. The
    /// collapsed card reads only the output rows it shows, which keeps a full layout cheap.
    fn tool_card_rows(
        &self,
        detail_id: u64,
        detail: &ToolCallDetails,
        key: &RenderKey,
    ) -> Arc<Vec<Line<'static>>> {
        let expanded = key.is_expanded(detail_id);
        let focused = key.focused == Some(detail_id);
        let output_pad = crate::preferences::current().output_pad.min(1);
        Arc::new(widgets::tool_card::render_with_inset(
            detail,
            expanded,
            focused,
            key.width,
            key.workspace_root.as_deref(),
            &key.tool_details_key,
            output_pad,
        ))
    }

    /// Re-renders a single block by replaying the parse over its own text range.
    fn render_cached_block(
        &self,
        block: &CachedBlock,
        key: &RenderKey,
        accumulated_ends_with_newline: bool,
    ) -> (BlockRows, Vec<CachedToolDetail>) {
        let mut state = TranscriptParseState {
            markdown: block.markdown_before.clone(),
            in_markdown: block.in_markdown_before,
            in_user_message_band: block.in_user_message_band_before,
            carried_style: block.carried_style_before,
            thinking: block.thinking_before,
            summary_card: block.summary_card_before,
            accumulated_ends_with_newline,
        };
        let blocks = self.parse_transcript_blocks(
            &self.text,
            block.text_start,
            block.text_end,
            &mut state,
            key,
            false,
        );
        let mut content = BlockRows::default();
        let mut tools = Vec::new();
        for block in &blocks {
            for tool in &block.tools {
                tools.push(CachedToolDetail {
                    line_offset: tool.line_offset + content.rows.len().saturating_sub(1),
                    ..tool.clone()
                });
            }
            content.append(block.content.rows.clone(), block.content.band.clone());
        }
        (content, tools)
    }

    /// Drop every preview already recorded, so a settings change that disables images also
    /// clears the rows a resumed history brought in.
    fn clear_image_previews(&mut self) {
        if self.inline_previews.is_empty()
            && self.image_preview_count == 0
            && self
                .tool_details
                .values()
                .all(|detail| detail.image_previews.is_empty())
        {
            return;
        }
        for index in 0..self.inline_previews.len() {
            let marker = transcript_image_marker(index);
            self.text = self.text.replace(&marker, "");
        }
        self.inline_previews.clear();
        for detail in self.tool_details.values_mut() {
            detail.image_previews.clear();
        }
        self.image_preview_count = 0;
        self.note_text_change();
        // A card can paint the previews of its own result, and no detail revision reports their
        // removal, so the rendered rows are dropped instead of rebuilt from the cache.
        self.drop_render_cache();
    }

    /// Drops every cache of rendered rows, so the next frame reads the transcript again.
    fn drop_render_cache(&mut self) {
        self.layout.borrow_mut().take();
    }

    /// Replace the conversation, keeping the transcript rendering settings.
    fn replace_history_after_header(&mut self, mut history: Transcript) {
        let image_previews_enabled = self.image_previews_enabled;
        let image_width_cells = self.image_width_cells;
        if !image_previews_enabled {
            history.clear_image_previews();
        }
        *self = history;
        self.image_previews_enabled = image_previews_enabled;
        self.image_width_cells = image_width_cells;
        self.drop_render_cache();
        self.rebuild_tool_order();
    }

    fn merge_history_after_header(&mut self, mut history: Transcript) {
        if !self.image_previews_enabled {
            history.clear_image_previews();
        }
        let insert_at = self
            .text
            .find("\n\n")
            .map(|index| index + 2)
            .unwrap_or(self.text.len());
        let history_image_preview_count = history.image_preview_count;
        let mut detail_ids = HashMap::new();
        for (old_id, detail) in history.tool_details {
            self.next_detail_id = self.next_detail_id.saturating_add(1).max(1);
            let new_id = self.next_detail_id;
            detail_ids.insert(old_id, new_id);
            self.tool_details.insert(new_id, detail);
        }
        for (call_id, old_id) in history.call_detail_ids {
            if let Some(new_id) = detail_ids.get(&old_id) {
                self.call_detail_ids.insert(call_id, *new_id);
            }
        }
        let preview_offset = self.inline_previews.len();
        let history_preview_count = history.inline_previews.len();
        self.inline_previews.extend(history.inline_previews);
        // One pass renames every marker from the old numbering: renaming them one id at a time
        // copied the whole text per marker, and renamed again a marker whose new id another old
        // marker still had to give up.
        let history_text = renumber_transcript_markers(
            &history.text,
            &detail_ids,
            preview_offset,
            history_preview_count,
        );
        self.image_preview_count = self
            .image_preview_count
            .saturating_add(history_image_preview_count)
            .min(MAX_TRANSCRIPT_IMAGE_PREVIEWS);
        self.text.insert_str(insert_at, &history_text);
        self.note_text_change();
        self.drop_render_cache();
        self.rebuild_tool_order();
    }

    fn replace_history(&mut self, header: String, mut history: Transcript) {
        let image_previews_enabled = self.image_previews_enabled;
        let image_width_cells = self.image_width_cells;
        if !image_previews_enabled {
            history.clear_image_previews();
        }
        history.text.insert_str(0, &header);
        *self = history;
        self.image_previews_enabled = image_previews_enabled;
        self.image_width_cells = image_width_cells;
        self.note_text_change();
        self.drop_render_cache();
        self.rebuild_tool_order();
    }
}

impl Deref for Transcript {
    type Target = String;

    fn deref(&self) -> &Self::Target {
        &self.text
    }
}

/// What parsing again the stretches of text a thinking or summary card toggle changed did to the
/// layout.
enum RegionRefresh {
    /// Every stretch was replaced in place; the first block rebuilt, if any was.
    Spliced(Option<usize>),
    /// A stretch could not be replaced on its own, so the blocks after its start were dropped for
    /// the tail refresh to parse again; the first block rebuilt.
    FromTail(usize),
    /// A toggled summary card is not where the blocks say a card starts, so the whole transcript
    /// is laid out again.
    Rebuild,
}

/// The items in exactly one of `first` and `second`.
fn symmetric_difference<T: Copy + PartialEq>(first: &[T], second: &[T]) -> Vec<T> {
    first
        .iter()
        .filter(|item| !second.contains(item))
        .chain(second.iter().filter(|item| !first.contains(item)))
        .copied()
        .collect()
}

/// Everything that changes how a block renders; a mismatch rebuilds the whole cache.
#[derive(Clone, Debug, Eq, PartialEq)]
struct RenderKey {
    width: usize,
    hide_thinking: bool,
    /// Thinking runs whose visibility is flipped from `hide_thinking`, sorted.
    toggled_thinking: Vec<usize>,
    /// Whether summary cards start expanded; their own toggles flip that default.
    summary_cards_expanded: bool,
    /// Summary cards whose expansion is flipped from `summary_cards_expanded`, sorted by id.
    toggled_summary_cards: Vec<EntryId>,
    tool_details_key: String,
    workspace_root: Option<PathBuf>,
    expanded: Vec<u64>,
    all_tool_details_expanded: bool,
    focused: Option<u64>,
    /// The palette the rows were painted in: cached spans hold resolved colours, so a theme
    /// preview, save, or reload has to lay the transcript out again.
    theme_generation: u64,
    /// The preferences the rows were rendered with, such as the code-block indent, the mermaid
    /// mode, and the output padding.
    preferences_generation: u64,
}

impl RenderKey {
    fn new(request: &TranscriptRenderRequest<'_>) -> Self {
        let mut expanded = request.expanded.iter().copied().collect::<Vec<_>>();
        expanded.sort_unstable();
        let mut toggled = request.toggled_thinking.iter().copied().collect::<Vec<_>>();
        toggled.sort_unstable();
        // `EntryId` has no ordering of its own; the ids sort by their text so the key stays stable
        // across the unordered set it was read from.
        let mut toggled_summary_cards = request
            .toggled_summary_cards
            .iter()
            .copied()
            .collect::<Vec<_>>();
        toggled_summary_cards.sort_by_key(EntryId::to_string);
        Self {
            width: request.width,
            hide_thinking: request.hide_thinking,
            toggled_thinking: toggled,
            summary_cards_expanded: request.summary_cards_expanded,
            toggled_summary_cards,
            tool_details_key: request.tool_details_key.to_owned(),
            workspace_root: request.workspace_root.map(Path::to_path_buf),
            expanded,
            all_tool_details_expanded: request.all_tool_details_expanded,
            focused: request.focused,
            theme_generation: theme::generation(),
            preferences_generation: preferences::generation(),
        }
    }

    fn is_expanded(&self, detail_id: u64) -> bool {
        self.all_tool_details_expanded || self.expanded.binary_search(&detail_id).is_ok()
    }

    /// Whether laying the transcript out with `other` only changes which tool cards are expanded or
    /// focused, and which thinking runs and summary cards show their content.
    ///
    /// Only a card's own rows read the first two, so the blocks of the cards that changed are the
    /// only ones to render again; a run or card that is shown or collapsed changes the blocks of
    /// its own stretch of the text, which can be found and parsed again on their own. Expanding
    /// every tool detail also repaints the `!` command blocks, which carry no card, so it lays the
    /// whole transcript out again.
    fn differs_only_in_toggles(&self, other: &Self) -> bool {
        // Destructured so a new field has to say whether it is a toggle.
        let Self {
            width,
            hide_thinking: _,
            toggled_thinking: _,
            summary_cards_expanded,
            toggled_summary_cards: _,
            tool_details_key,
            workspace_root,
            expanded: _,
            all_tool_details_expanded,
            focused: _,
            theme_generation,
            preferences_generation,
        } = self;
        *width == other.width
            && *summary_cards_expanded == other.summary_cards_expanded
            && *tool_details_key == other.tool_details_key
            && *workspace_root == other.workspace_root
            && *all_tool_details_expanded == other.all_tool_details_expanded
            && *theme_generation == other.theme_generation
            && *preferences_generation == other.preferences_generation
    }

    /// Whether thinking run `run` shows its content under one of the keys and not the other.
    fn thinking_run_changes(&self, other: &Self, run: usize) -> bool {
        self.shows_thinking_content(run) != other.shows_thinking_content(run)
    }

    /// Whether the card of `detail_id` renders differently under `other`.
    fn tool_card_changes(&self, other: &Self, detail_id: u64) -> bool {
        self.is_expanded(detail_id) != other.is_expanded(detail_id)
            || (self.focused == Some(detail_id)) != (other.focused == Some(detail_id))
    }

    /// Whether thinking run `run` renders its content, `hide_thinking` flipped by its own toggle.
    fn shows_thinking_content(&self, run: usize) -> bool {
        !self.hide_thinking != self.toggled_thinking.binary_search(&run).is_ok()
    }

    /// Whether summary card `card` renders its content, `summary_cards_expanded` flipped by its
    /// own toggle.
    fn shows_summary_card_content(&self, card: EntryId) -> bool {
        self.summary_cards_expanded != self.toggled_summary_cards.contains(&card)
    }
}

/// Where the block parser stands relative to the transcript's thinking runs.
///
/// Blocks close on line boundaries, so a run spans several blocks and a re-parse can start in the
/// middle of one; every block keeps the point it started at, the way it keeps its style prefix.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ThinkingParsePoint {
    /// Runs whose start marker the parser has consumed.
    runs: usize,
    /// The run the parser is inside, if any.
    current: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TranscriptBlockKind {
    RawText,
    Markdown,
    Tool(u64),
    Bash,
    Thinking,
}

#[derive(Clone)]
struct CachedToolDetail {
    id: u64,
    revision: u64,
    /// Row offset of the tool rendering inside the owning block's rows.
    line_offset: usize,
}

struct CachedBlock {
    text_start: usize,
    text_end: usize,
    kind: TranscriptBlockKind,
    /// The block's logical rows, with the styles its producers gave them.
    content: BlockRows,
    /// `content` wrapped to the render width, with the user message band painted.
    lines: Vec<Line<'static>>,
    markdown_before: MarkdownLayout,
    in_markdown_before: bool,
    in_user_message_band_before: bool,
    carried_style_before: CarriedStyle,
    tools: Vec<CachedToolDetail>,
    expanded: bool,
    focused: bool,
    hide_thinking: bool,
    thinking_before: ThinkingParsePoint,
    /// The thinking run this block's rows belong to, when they belong to one.
    thinking_run: Option<usize>,
    /// The summary card whose rows this block belongs to, when they belong to one.
    summary_card_before: Option<EntryId>,
    summary_card: Option<EntryId>,
}

/// The block currently being accumulated by the parser. Blocks close on row boundaries, so every
/// block except the last one ends with a newline.
struct OpenBlock {
    text_start: usize,
    text_end: usize,
    kind: TranscriptBlockKind,
    content: BlockRows,
    tools: Vec<CachedToolDetail>,
    markdown_before: MarkdownLayout,
    in_markdown_before: bool,
    in_user_message_band_before: bool,
    carried_style_before: CarriedStyle,
    thinking_before: ThinkingParsePoint,
    thinking_run: Option<usize>,
    summary_card_before: Option<EntryId>,
    summary_card: Option<EntryId>,
}

impl CachedBlock {
    /// Re-wraps the block's rows at the current width.
    fn set_lines(&mut self, width: usize, is_last: bool) {
        self.lines = wrap_transcript_block_lines(&self.content, width, is_last);
    }
}

impl OpenBlock {
    fn finish(self, key: &RenderKey, is_last: bool) -> CachedBlock {
        let lines = wrap_transcript_block_lines(&self.content, key.width, is_last);
        CachedBlock {
            text_start: self.text_start,
            text_end: self.text_end,
            kind: self.kind,
            content: self.content,
            lines,
            markdown_before: self.markdown_before,
            in_markdown_before: self.in_markdown_before,
            in_user_message_band_before: self.in_user_message_band_before,
            carried_style_before: self.carried_style_before,
            expanded: self.tools.iter().any(|tool| key.is_expanded(tool.id)),
            focused: self.tools.iter().any(|tool| key.focused == Some(tool.id)),
            hide_thinking: key.hide_thinking,
            thinking_before: self.thinking_before,
            thinking_run: self.thinking_run,
            summary_card_before: self.summary_card_before,
            summary_card: self.summary_card,
            tools: self.tools,
        }
    }
}

/// The logical rows one block has accumulated, with the user message band flag of every row.
#[derive(Clone, Default)]
struct BlockRows {
    rows: Vec<Line<'static>>,
    /// Whether the row is inside the user message band.
    band: Vec<bool>,
}

impl BlockRows {
    /// Appends the rows of one parsed atom, continuing the block's open last row.
    ///
    /// The band paints a whole row as soon as any of its text was inside the band, so a row two
    /// atoms share keeps the flag either of them set.
    fn append(&mut self, rows: Vec<Line<'static>>, band: Vec<bool>) {
        let Some((first, rest)) = rows.split_first() else {
            return;
        };
        if self.rows.is_empty() || self.rows.last().is_some_and(widgets::text::is_blank_row) {
            self.rows.extend_from_slice(&rows);
            self.band.extend_from_slice(&band);
            return;
        }
        let spans = first
            .spans
            .iter()
            .map(|span| Span::styled(span.content.clone(), first.style.patch(span.style)));
        self.rows
            .last_mut()
            .expect("a row is open")
            .spans
            .extend(spans);
        if let Some(flag) = band.first().copied()
            && let Some(last) = self.band.last_mut()
        {
            *last |= flag;
        }
        self.rows.extend_from_slice(rest);
        self.band.extend_from_slice(&band[1..]);
    }
}

/// The colours an open theme-style marker carries onto the rows after it.
///
/// The marker emitted an ANSI sequence for the tokens the active theme resolves; a token it could
/// not resolve emitted nothing, so it inherits whatever style is already in force.
#[derive(Clone, Copy, Default, PartialEq)]
struct CarriedStyle {
    foreground: Option<Color>,
    background: Option<Color>,
}

impl CarriedStyle {
    fn of(foreground: &str, background: Option<&str>) -> Self {
        Self {
            foreground: theme::color(foreground),
            background: background.and_then(theme::color),
        }
    }

    fn is_empty(self) -> bool {
        self.foreground.is_none() && self.background.is_none()
    }
}

/// Parse state captured at the start of a block, needed to render that block in isolation.
struct TranscriptBlockStart {
    markdown: MarkdownLayout,
    in_markdown: bool,
    in_user_message_band: bool,
    carried_style: CarriedStyle,
    thinking: ThinkingParsePoint,
    summary_card: Option<EntryId>,
}

/// One parsed fragment of the transcript text: its rows and the tools it carries.
///
/// `rows` are the rows of the fragment's text, so the text is `rows.join("\n")` and a blank last
/// row means the fragment ended with a newline.
struct TranscriptAtom {
    text_start: usize,
    text_end: usize,
    kind: TranscriptBlockKind,
    rows: Vec<Line<'static>>,
    tools: Vec<CachedToolDetail>,
    thinking_run: Option<usize>,
    summary_card: Option<EntryId>,
}

impl TranscriptAtom {
    fn new(text_start: usize, text_end: usize, kind: TranscriptBlockKind) -> Self {
        Self {
            text_start,
            text_end,
            kind,
            rows: Vec::new(),
            tools: Vec::new(),
            thinking_run: None,
            summary_card: None,
        }
    }

    /// Appends `rows`, continuing the atom's open last row when it has no newline.
    fn append(&mut self, rows: &[Line<'static>]) {
        widgets::text::append_rows(&mut self.rows, rows);
    }

    /// Whether the atom's text ends with a newline.
    fn ends_with_newline(&self) -> bool {
        self.rows.last().is_some_and(widgets::text::is_blank_row)
    }
}

#[derive(Clone, Default)]
struct TranscriptParseState {
    markdown: MarkdownLayout,
    in_markdown: bool,
    carried_style: CarriedStyle,
    thinking: ThinkingParsePoint,
    /// The summary card the parser is inside, when the markers opened one.
    summary_card: Option<EntryId>,
    /// Whether the rendered output emitted so far ends with a newline. Closing an open code fence
    /// depends on the accumulated output, not on the fragment being built.
    accumulated_ends_with_newline: bool,
    /// Whether the output emitted so far is inside a theme-style span whose background is the user
    /// message band.
    in_user_message_band: bool,
}

struct TranscriptLayout {
    key: RenderKey,
    /// Blocks covering `0..consumed`, plus the open tail block that starts at `consumed`.
    blocks: Vec<CachedBlock>,
    /// Bumped whenever the cached rows or their text change, so a caller can tell a repaint of the
    /// same document from a frame that has to read it again.
    revision: u64,
    consumed: usize,
    markdown: MarkdownLayout,
    in_markdown: bool,
    in_user_message_band: bool,
    carried_style: CarriedStyle,
    thinking: ThinkingParsePoint,
    summary_card: Option<EntryId>,
    text_len: usize,
    text_revision: u64,
    /// `line_starts[i]` is the first line index of block `i`; the last entry is the total.
    line_starts: Vec<usize>,
    tool_detail_lines: Vec<(u64, usize)>,
    /// The first transcript line of every user message band, in document order.
    user_prompt_lines: Vec<usize>,
    /// Every transcript line a thinking run occupies, so a click anywhere on the run toggles it.
    thinking_hit_lines: Vec<(usize, usize)>,
    /// Every transcript line a summary card occupies, so a click anywhere on the card toggles it.
    summary_card_hit_lines: Vec<(EntryId, usize)>,
    focused_line: Option<usize>,
    /// The visible text of the laid-out rows, extracted when a frame first asks for it.
    plain: RefCell<PlainRows>,
}

/// The visible text of the laid-out rows, one entry per row.
///
/// An open search and a live selection read the text of the whole document on every frame, so it
/// is kept between frames: an unchanged document is shared, and a changed one extracts the rows
/// from the first block that changed onwards.
#[derive(Default)]
struct PlainRows {
    rows: Arc<Vec<String>>,
    /// How many leading entries of `rows` still hold the text of the rows laid out now.
    valid: usize,
}

impl TranscriptLayout {
    /// Points the re-parse of the open tail at the last block.
    fn adopt_tail_state(&mut self) {
        match self.blocks.last() {
            Some(block) => {
                self.consumed = block.text_start;
                self.markdown = block.markdown_before.clone();
                self.in_markdown = block.in_markdown_before;
                self.in_user_message_band = block.in_user_message_band_before;
                self.carried_style = block.carried_style_before;
                self.thinking = block.thinking_before;
                self.summary_card = block.summary_card_before;
            }
            None => {
                self.consumed = self.text_len;
                self.markdown = MarkdownLayout::default();
                self.in_markdown = false;
                self.in_user_message_band = false;
                self.carried_style = CarriedStyle::default();
                self.thinking = ThinkingParsePoint::default();
                self.summary_card = None;
            }
        }
    }

    /// Points the re-parse of the open tail at the first block whose text reaches past `len`, so
    /// the tail refresh drops that block and every block after it and parses their text again.
    fn reopen_at(&mut self, len: usize) {
        let Some(first) = self.blocks.iter().position(|block| block.text_end > len) else {
            return;
        };
        self.blocks.truncate(first + 1);
        self.adopt_tail_state();
    }

    fn refresh_summaries(&mut self) {
        self.refresh_summaries_from(0);
    }

    /// Recomputes the line prefix sums and the tool, user-prompt, thinking, and summary-card line
    /// indexes from `from` onwards.
    fn refresh_summaries_from(&mut self, from: usize) {
        let from = from.min(self.blocks.len());
        let mut line_starts = std::mem::take(&mut self.line_starts);
        let mut tool_detail_lines = std::mem::take(&mut self.tool_detail_lines);
        let mut user_prompt_lines = std::mem::take(&mut self.user_prompt_lines);
        let mut thinking_hit_lines = std::mem::take(&mut self.thinking_hit_lines);
        let mut summary_card_hit_lines = std::mem::take(&mut self.summary_card_hit_lines);
        line_starts.truncate(from + 1);
        if line_starts.is_empty() {
            line_starts.push(0);
        }
        let mut line = *line_starts.last().expect("line starts has the first entry");
        let plain = self.plain.get_mut();
        plain.valid = plain.valid.min(line);
        tool_detail_lines.retain(|(_, tool_line)| *tool_line < line);
        user_prompt_lines.retain(|prompt_line| *prompt_line < line);
        thinking_hit_lines.retain(|(_, hit_line)| *hit_line < line);
        summary_card_hit_lines.retain(|(_, hit_line)| *hit_line < line);
        if self.focused_line.is_some_and(|focused| focused >= line) {
            self.focused_line = None;
        }
        self.revision = self.revision.wrapping_add(1);
        // The band can open in the block before `from`; only its first row is a prompt start.
        let mut in_user_band = from
            .checked_sub(1)
            .and_then(|previous| self.blocks.get(previous))
            .is_some_and(|block| {
                let last_row = block.lines.len().saturating_sub(1);
                block.content.band.get(last_row).copied().unwrap_or(false)
            });
        for index in from..self.blocks.len() {
            for tool in &self.blocks[index].tools {
                tool_detail_lines.push((tool.id, line));
                if self.key.focused == Some(tool.id) {
                    self.focused_line = Some(line);
                }
            }
            let band_rows = self.blocks[index].lines.len();
            for row in 0..band_rows {
                let band = self.blocks[index]
                    .content
                    .band
                    .get(row)
                    .copied()
                    .unwrap_or(false);
                if band && !in_user_band {
                    user_prompt_lines.push(line.saturating_add(row));
                }
                in_user_band = band;
            }
            if let Some(run) = self.blocks[index].thinking_run {
                let rows = self.blocks[index].lines.len();
                thinking_hit_lines.extend((line..line.saturating_add(rows)).map(|row| (run, row)));
            }
            if let Some(card) = self.blocks[index].summary_card {
                let rows = self.blocks[index].lines.len();
                summary_card_hit_lines
                    .extend((line..line.saturating_add(rows)).map(|row| (card, row)));
            }
            line = line.saturating_add(self.blocks[index].lines.len());
            line_starts.push(line);
        }
        self.line_starts = line_starts;
        self.tool_detail_lines = tool_detail_lines;
        self.user_prompt_lines = user_prompt_lines;
        self.thinking_hit_lines = thinking_hit_lines;
        self.summary_card_hit_lines = summary_card_hit_lines;
    }
}

/// Inputs that change what the transcript renders; any difference rebuilds the block cache.
pub(crate) struct TranscriptRenderRequest<'a> {
    pub(crate) expanded: &'a HashSet<u64>,
    pub(crate) all_tool_details_expanded: bool,
    pub(crate) focused: Option<u64>,
    pub(crate) width: usize,
    pub(crate) workspace_root: Option<&'a Path>,
    pub(crate) hide_thinking: bool,
    pub(crate) toggled_thinking: &'a HashSet<usize>,
    pub(crate) summary_cards_expanded: bool,
    pub(crate) toggled_summary_cards: &'a HashSet<EntryId>,
    pub(crate) tool_details_key: &'a str,
}

/// Borrowed view over the cached, already wrapped transcript lines.
pub(crate) struct RenderedTranscript<'a> {
    blocks: &'a [CachedBlock],
    line_starts: &'a [usize],
    /// The visible text of every cached row, indexed by transcript line.
    plain: &'a RefCell<PlainRows>,
    tool_detail_lines: &'a [(u64, usize)],
    user_prompt_lines: &'a [usize],
    thinking_hit_lines: &'a [(usize, usize)],
    summary_card_hit_lines: &'a [(EntryId, usize)],
    focused_line: Option<usize>,
}

impl RenderedTranscript<'_> {
    pub(crate) fn line_count(&self) -> usize {
        self.line_starts.last().copied().unwrap_or(0).max(1)
    }

    pub(crate) fn line(&self, index: usize) -> &Line<'static> {
        if self.line_starts.last().copied().unwrap_or(0) == 0 {
            return &widgets::text::EMPTY_LINE;
        }
        let index = index.min(self.line_count() - 1);
        let block_index = match self.line_starts.binary_search(&index) {
            Ok(block_index) => block_index.min(self.blocks.len() - 1),
            Err(insert_at) => insert_at.saturating_sub(1),
        };
        let block = &self.blocks[block_index];
        block
            .lines
            .get(index.saturating_sub(self.line_starts[block_index]))
            .unwrap_or(&widgets::text::EMPTY_LINE)
    }

    /// Whether the cached line at `index` belongs to a user message band.
    pub(crate) fn line_is_band(&self, index: usize) -> bool {
        if self.line_starts.last().copied().unwrap_or(0) == 0 {
            return false;
        }
        let index = index.min(self.line_count() - 1);
        let block_index = match self.line_starts.binary_search(&index) {
            Ok(block_index) => block_index.min(self.blocks.len() - 1),
            Err(insert_at) => insert_at.saturating_sub(1),
        };
        self.blocks[block_index]
            .content
            .band
            .get(index.saturating_sub(self.line_starts[block_index]))
            .copied()
            .unwrap_or(false)
    }

    /// Transcript line where each visible tool block starts, in transcript order.
    pub(crate) fn tool_detail_lines(&self) -> &[(u64, usize)] {
        self.tool_detail_lines
    }

    /// The first transcript line of every user message band, in document order.
    pub(crate) fn user_prompt_lines(&self) -> &[usize] {
        self.user_prompt_lines
    }

    /// Transcript lines each thinking run occupies, in transcript order.
    pub(crate) fn thinking_hit_lines(&self) -> &[(usize, usize)] {
        self.thinking_hit_lines
    }

    /// Transcript lines each summary card occupies, in transcript order.
    pub(crate) fn summary_card_hit_lines(&self) -> &[(EntryId, usize)] {
        self.summary_card_hit_lines
    }

    pub(crate) fn focused_line(&self) -> Option<usize> {
        self.focused_line
    }

    /// The visible text of every row, `line_count` entries, extracting only the rows that changed
    /// since a frame last asked for it.
    pub(crate) fn plain_rows(&self) -> Arc<Vec<String>> {
        let mut plain = self.plain.borrow_mut();
        let rows = self.line_count();
        if plain.valid < rows || plain.rows.len() != rows {
            let valid = plain.valid.min(rows).min(plain.rows.len());
            let text = Arc::make_mut(&mut plain.rows);
            text.truncate(valid);
            text.extend((valid..rows).map(|index| line_text(self.line(index))));
            plain.valid = rows;
        }
        Arc::clone(&plain.rows)
    }
}

impl Transcript {
    /// Parses the transcript text between `from` and `limit` into cached blocks.
    ///
    /// `split_blank_lines` ends a block at every markdown cut, a blank line outside a fence or a
    /// line inside one, which is what makes a streamed segment re-parse one block per frame
    /// instead of whole: the settled blocks are retained and only the block after the last cut is
    /// parsed again.
    fn parse_transcript_blocks(
        &self,
        text: &str,
        from: usize,
        limit: usize,
        state: &mut TranscriptParseState,
        key: &RenderKey,
        split_blank_lines: bool,
    ) -> Vec<CachedBlock> {
        let limit = limit.min(text.len());
        if from > limit {
            return Vec::new();
        }
        let width = key.width;
        let mut blocks = Vec::new();
        let mut open: Option<OpenBlock> = None;
        let mut offset = from;
        while offset < limit {
            let rest = &text[offset..limit];
            let marker = next_transcript_marker(rest);
            let segment_end = marker.map_or(limit, |(position, _)| offset + position);
            if segment_end > offset {
                let mut chunk_start = offset;
                // A markdown segment is split into lines and scanned once, however many chunks
                // it is rendered in.
                let normalized = state
                    .in_markdown
                    .then(|| widgets::markdown::normalize(&text[offset..segment_end]));
                let mut source: Option<widgets::markdown::MarkdownSource<'_>> = None;
                let mut source_line = 0;
                // A chunk ends at a cut, so it is the whole of a markdown block and its rows do
                // not depend on the text after it.
                while chunk_start < segment_end {
                    let start = transcript_block_start(&open, state);
                    let kind = if state.in_markdown {
                        TranscriptBlockKind::Markdown
                    } else {
                        TranscriptBlockKind::RawText
                    };
                    let mut atom = TranscriptAtom::new(chunk_start, segment_end, kind);
                    atom.thinking_run = state.thinking.current;
                    atom.summary_card = state.summary_card;
                    let thinking = state.thinking.current.is_some();
                    let chunk_end = match normalized.as_deref() {
                        Some(normalized) => {
                            // Preparing the segment adds its reference definitions to the layout,
                            // so it waits until the first chunk's block captured the layout it
                            // started from.
                            let source = source.get_or_insert_with(|| {
                                widgets::markdown::MarkdownSource::new(
                                    normalized,
                                    &mut state.markdown,
                                )
                            });
                            let (chunk_end, used_lines) = append_markdown_chunk(
                                &mut atom,
                                text,
                                chunk_start,
                                segment_end,
                                source,
                                source_line,
                                &mut state.markdown,
                                width,
                                thinking,
                                split_blank_lines,
                            );
                            source_line += used_lines;
                            chunk_end
                        }
                        None => append_transcript_piece(
                            &mut atom,
                            text,
                            chunk_start,
                            segment_end,
                            false,
                            &mut state.markdown,
                            width,
                            thinking,
                            split_blank_lines,
                        ),
                    };
                    atom.text_end = chunk_end;
                    push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                    chunk_start = chunk_end;
                }
                offset = segment_end;
            }

            let Some((_, marker_kind)) = marker else {
                break;
            };
            let marker_start = offset;
            let marker_rest = &text[marker_start..limit];
            let start = transcript_block_start(&open, state);
            let kind = if state.in_markdown {
                TranscriptBlockKind::Markdown
            } else {
                TranscriptBlockKind::RawText
            };
            let mut atom = TranscriptAtom::new(marker_start, marker_start, kind);
            atom.thinking_run = state.thinking.current;
            atom.summary_card = state.summary_card;
            match marker_kind {
                TranscriptMarkerKind::MarkdownStart => {
                    append_markdown_closer(
                        &mut atom,
                        &state.markdown,
                        state.accumulated_ends_with_newline,
                    );
                    state.markdown = MarkdownLayout::default();
                    state.in_markdown = true;
                    atom.kind = TranscriptBlockKind::Markdown;
                    atom.text_end = marker_start + MARKDOWN_START_MARKER.len();
                }
                TranscriptMarkerKind::MarkdownEnd => {
                    append_markdown_closer(
                        &mut atom,
                        &state.markdown,
                        state.accumulated_ends_with_newline,
                    );
                    state.markdown = MarkdownLayout::default();
                    state.in_markdown = false;
                    atom.kind = TranscriptBlockKind::Markdown;
                    atom.text_end = marker_start + MARKDOWN_END_MARKER.len();
                }
                TranscriptMarkerKind::Tool => {
                    let marker_body = &marker_rest[TOOL_DETAIL_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        // Unterminated marker: the rest of the text renders literally.
                        append_transcript_piece(
                            &mut atom,
                            marker_rest,
                            0,
                            marker_rest.len(),
                            state.in_markdown,
                            &mut state.markdown,
                            width,
                            state.thinking.current.is_some(),
                            false,
                        );
                        atom.text_end = limit;
                        push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                        offset = limit;
                        continue;
                    };
                    let marker_id = &marker_body[..marker_end];
                    atom.text_end = marker_start
                        + TOOL_DETAIL_MARKER_PREFIX.len()
                        + marker_end
                        + TOOL_DETAIL_MARKER_SUFFIX.len_utf8();
                    if let Ok(detail_id) = marker_id.parse::<u64>() {
                        if let Some(detail) = self.tool_details.get(&detail_id) {
                            atom.kind = TranscriptBlockKind::Tool(detail_id);
                            atom.tools.push(CachedToolDetail {
                                id: detail_id,
                                revision: self
                                    .detail_revisions
                                    .get(&detail_id)
                                    .copied()
                                    .unwrap_or(0),
                                line_offset: 0,
                            });
                            atom.append(&self.tool_card_rows(detail_id, detail, key));
                        } else {
                            atom.append(&widgets::text::raw_rows("[tool details unavailable]"));
                        }
                    } else {
                        atom.append(&widgets::text::raw_rows("[invalid tool details marker]"));
                    }
                }
                TranscriptMarkerKind::Bash => {
                    let marker_body = &marker_rest[BASH_BLOCK_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        append_transcript_piece(
                            &mut atom,
                            marker_rest,
                            0,
                            marker_rest.len(),
                            state.in_markdown,
                            &mut state.markdown,
                            width,
                            state.thinking.current.is_some(),
                            false,
                        );
                        atom.text_end = limit;
                        push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                        offset = limit;
                        continue;
                    };
                    let marker_id = &marker_body[..marker_end];
                    atom.text_end = marker_start
                        + BASH_BLOCK_MARKER_PREFIX.len()
                        + marker_end
                        + TOOL_DETAIL_MARKER_SUFFIX.len_utf8();
                    match marker_id
                        .parse::<u64>()
                        .ok()
                        .and_then(|id| self.bash_blocks.get(&id))
                    {
                        Some(block) => {
                            atom.kind = TranscriptBlockKind::Bash;
                            atom.append(&bash_block_rows(
                                block,
                                width,
                                key.all_tool_details_expanded,
                                &key.tool_details_key,
                            ));
                        }
                        None => atom.append(&widgets::text::raw_rows("[bash block unavailable]")),
                    }
                }
                TranscriptMarkerKind::Image => {
                    let marker_body = &marker_rest[TRANSCRIPT_IMAGE_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        // Unterminated marker: the rest of the text renders literally.
                        append_transcript_piece(
                            &mut atom,
                            marker_rest,
                            0,
                            marker_rest.len(),
                            state.in_markdown,
                            &mut state.markdown,
                            width,
                            state.thinking.current.is_some(),
                            false,
                        );
                        atom.text_end = limit;
                        push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                        offset = limit;
                        continue;
                    };
                    atom.text_end = marker_start
                        + TRANSCRIPT_IMAGE_MARKER_PREFIX.len()
                        + marker_end
                        + TOOL_DETAIL_MARKER_SUFFIX.len_utf8();
                    match marker_body[..marker_end]
                        .parse::<usize>()
                        .ok()
                        .and_then(|index| self.inline_previews.get(index))
                    {
                        Some(preview) => atom.append(preview),
                        None => {
                            atom.append(&widgets::text::raw_rows("[image preview unavailable]"))
                        }
                    }
                }
                TranscriptMarkerKind::ThinkingStart => {
                    atom.kind = TranscriptBlockKind::Thinking;
                    let run = state.thinking.runs;
                    state.thinking.runs += 1;
                    atom.thinking_run = Some(run);
                    if key.shows_thinking_content(run) {
                        state.thinking.current = Some(run);
                        atom.text_end = marker_start + THINKING_START_MARKER.len();
                    } else {
                        // A collapsed run renders as one row, so the whole run is consumed here.
                        atom.rows = vec![
                            widgets::text::thinking_label(),
                            widgets::text::line(Vec::new()),
                        ];
                        let after_start = &marker_rest[THINKING_START_MARKER.len()..];
                        atom.text_end = match after_start.find(THINKING_END_MARKER) {
                            Some(end) => {
                                marker_start
                                    + THINKING_START_MARKER.len()
                                    + end
                                    + THINKING_END_MARKER.len()
                            }
                            // Still streaming: the row stands in for the run received so far.
                            None => limit,
                        };
                    }
                }
                TranscriptMarkerKind::ThinkingEnd => {
                    atom.kind = TranscriptBlockKind::Thinking;
                    state.thinking.current = None;
                    atom.thinking_run = None;
                    atom.text_end = marker_start + THINKING_END_MARKER.len();
                }
                TranscriptMarkerKind::SummaryCardStart => {
                    let marker_body = &marker_rest[SUMMARY_CARD_START_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        // Unterminated marker: the rest of the text renders literally.
                        append_transcript_piece(
                            &mut atom,
                            marker_rest,
                            0,
                            marker_rest.len(),
                            state.in_markdown,
                            &mut state.markdown,
                            width,
                            state.thinking.current.is_some(),
                            false,
                        );
                        atom.text_end = limit;
                        push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                        offset = limit;
                        continue;
                    };
                    atom.text_end = marker_start
                        + SUMMARY_CARD_START_MARKER_PREFIX.len()
                        + marker_end
                        + TOOL_DETAIL_MARKER_SUFFIX.len_utf8();
                    match summary_card_from_marker(&marker_body[..marker_end]) {
                        Some(card) if key.shows_summary_card_content(card.id) => {
                            atom.summary_card = Some(card.id);
                            state.summary_card = Some(card.id);
                            atom.append(&summary_card_expanded_header_rows(&card));
                        }
                        Some(card) => {
                            // A collapsed card renders as its label and one summary row, so the
                            // whole card is consumed here.
                            atom.summary_card = Some(card.id);
                            atom.append(&summary_card_collapsed_rows(&card, &key.tool_details_key));
                            let after_marker = &text[atom.text_end..limit];
                            atom.text_end = match after_marker.find(SUMMARY_CARD_END_MARKER) {
                                Some(end) => atom.text_end + end + SUMMARY_CARD_END_MARKER.len(),
                                None => limit,
                            };
                        }
                        None => {
                            atom.append(&widgets::text::raw_rows("[invalid summary card marker]"))
                        }
                    }
                }
                TranscriptMarkerKind::SummaryCardEnd => {
                    state.summary_card = None;
                    atom.summary_card = None;
                    atom.text_end = marker_start + SUMMARY_CARD_END_MARKER.len();
                }
                TranscriptMarkerKind::ThemeStyle => {
                    if marker_rest.starts_with(TRANSCRIPT_THEME_STYLE_END_MARKER) {
                        state.in_user_message_band = false;
                        state.carried_style = CarriedStyle::default();
                        atom.text_end = marker_start + TRANSCRIPT_THEME_STYLE_END_MARKER.len();
                    } else {
                        let marker_body =
                            &marker_rest[TRANSCRIPT_THEME_STYLE_MARKER_PREFIX.len()..];
                        let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                            append_transcript_piece(
                                &mut atom,
                                marker_rest,
                                0,
                                marker_rest.len(),
                                state.in_markdown,
                                &mut state.markdown,
                                width,
                                state.thinking.current.is_some(),
                                false,
                            );
                            atom.text_end = limit;
                            push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
                            offset = limit;
                            continue;
                        };
                        atom.text_end = marker_start
                            + TRANSCRIPT_THEME_STYLE_MARKER_PREFIX.len()
                            + marker_end
                            + TOOL_DETAIL_MARKER_SUFFIX.len_utf8();
                        if let Some(styles) = marker_body[..marker_end].strip_prefix("start:")
                            && let Some((foreground, background)) = styles.split_once(':')
                        {
                            state.in_user_message_band =
                                background == USER_MESSAGE_BACKGROUND_TOKEN;
                            state.carried_style = CarriedStyle::of(
                                foreground,
                                (!background.is_empty()).then_some(background),
                            );
                        }
                    }
                }
            }
            let atom_end = atom.text_end;
            push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
            offset = atom_end;
        }

        if state.in_markdown && limit == text.len() {
            let start = transcript_block_start(&open, state);
            let mut atom = TranscriptAtom::new(limit, limit, TranscriptBlockKind::Markdown);
            atom.thinking_run = state.thinking.current;
            atom.summary_card = state.summary_card;
            append_markdown_closer(
                &mut atom,
                &state.markdown,
                state.accumulated_ends_with_newline,
            );
            if !atom.rows.is_empty() {
                push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
            }
        }

        match open.take() {
            Some(block) => blocks.push(block.finish(key, true)),
            None => {
                if let Some(last) = blocks.last_mut() {
                    last.set_lines(key.width, true);
                }
            }
        }
        blocks
    }
}

fn transcript_block_start(
    open: &Option<OpenBlock>,
    state: &TranscriptParseState,
) -> Option<TranscriptBlockStart> {
    open.is_none().then(|| TranscriptBlockStart {
        markdown: state.markdown.clone(),
        in_markdown: state.in_markdown,
        in_user_message_band: state.in_user_message_band,
        carried_style: state.carried_style,
        thinking: state.thinking,
        summary_card: state.summary_card,
    })
}

fn push_transcript_atom(
    blocks: &mut Vec<CachedBlock>,
    open: &mut Option<OpenBlock>,
    start: Option<TranscriptBlockStart>,
    mut atom: TranscriptAtom,
    state: &mut TranscriptParseState,
    key: &RenderKey,
) {
    if !atom.rows.is_empty() {
        state.accumulated_ends_with_newline = atom.ends_with_newline();
    }
    let carried_style = state.carried_style;
    fold_carried_style(&mut atom.rows, carried_style);
    // The band paints each row the marker covered; the blank row a trailing newline opens sits
    // past the band, the way the band's byte range ended on that newline.
    let mut band = vec![state.in_user_message_band; atom.rows.len()];
    if state.in_user_message_band
        && atom.ends_with_newline()
        && let Some(last) = band.last_mut()
    {
        *last = false;
    }
    let rows = atom.rows;
    match open {
        None => {
            let start = start.expect("block start state is captured for a new block");
            let mut content = BlockRows::default();
            content.append(rows, band);
            *open = Some(OpenBlock {
                text_start: atom.text_start,
                text_end: atom.text_end,
                kind: atom.kind,
                content,
                tools: atom.tools,
                markdown_before: start.markdown,
                in_markdown_before: start.in_markdown,
                in_user_message_band_before: start.in_user_message_band,
                carried_style_before: start.carried_style,
                thinking_before: start.thinking,
                thinking_run: atom.thinking_run,
                summary_card_before: start.summary_card,
                summary_card: atom.summary_card,
            });
        }
        Some(block) => {
            let line_offset = block.content.rows.len().saturating_sub(1);
            block
                .tools
                .extend(atom.tools.into_iter().map(|tool| CachedToolDetail {
                    line_offset: tool.line_offset.saturating_add(line_offset),
                    ..tool
                }));
            block.content.append(rows, band);
            block.text_end = atom.text_end;
            block.thinking_run = block.thinking_run.or(atom.thinking_run);
            block.summary_card = block.summary_card.or(atom.summary_card);
        }
    }
    if open.as_ref().is_some_and(|block| {
        block
            .content
            .rows
            .last()
            .is_some_and(widgets::text::is_blank_row)
    }) {
        let block = open.take().expect("open transcript block is present");
        blocks.push(block.finish(key, false));
    }
}

/// Applies the carried style under the styles `rows` already carry.
///
/// A span overrides the carried colour only with the colour its own sequence carried, which the
/// line producers wrote as `Indexed`/`Rgb`: a `Reset` colour emitted no sequence at all and so kept
/// the carried colour.
fn fold_carried_style(rows: &mut [Line<'static>], carried: CarriedStyle) {
    if carried.is_empty() {
        return;
    }
    for row in rows {
        let line_style = row.style;
        for span in &mut row.spans {
            let style = line_style.patch(span.style);
            span.style = Style {
                fg: match style.fg {
                    Some(Color::Indexed(_) | Color::Rgb(..)) => style.fg,
                    _ => carried.foreground.or(style.fg),
                },
                bg: match style.bg {
                    Some(Color::Indexed(_) | Color::Rgb(..)) => style.bg,
                    _ => carried.background.or(style.bg),
                },
                ..style
            };
        }
        row.style = Style::new();
    }
}

/// The characters of `rows`, one row per newline, without their styles.
#[cfg(test)] // The frozen cache oracle compares the rendered text.
fn block_text(rows: &[Line<'static>]) -> String {
    rows.iter()
        .map(|row| {
            row.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Wraps one block's logical rows to `width`, painting the rows of the user message band.
///
/// The rows are wrapped once, when the block is built or rebuilt; a steady-state frame only reads
/// the cached lines. The blank row a trailing newline opens belongs to the block only when it is
/// the last one, so every block ends where the next one starts.
fn wrap_transcript_block_lines(
    content: &BlockRows,
    width: usize,
    is_last: bool,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let band_width = u16::try_from(width).unwrap_or(u16::MAX);
    if content.rows.is_empty() {
        // An empty block still occupies the row its empty text painted.
        return vec![Line::default()];
    }
    let mut lines = Vec::new();
    for (index, row) in content.rows.iter().enumerate() {
        if !is_last && index + 1 == content.rows.len() && widgets::text::is_blank_row(row) {
            break;
        }
        let rows = widgets::text::wrap_lines(std::slice::from_ref(row), width);
        if content.band.get(index).copied().unwrap_or(false) {
            lines.extend(
                rows.into_iter()
                    .map(|row| widgets::text::user_message_band_row(row, band_width)),
            );
        } else {
            lines.extend(rows);
        }
    }
    lines
}

/// Finds the next transcript marker in a single forward pass.
fn next_transcript_marker(text: &str) -> Option<(usize, TranscriptMarkerKind)> {
    let mut cursor = 0;
    while let Some(offset) = text[cursor..].find(TRANSCRIPT_MARKER_LEAD) {
        let position = cursor + offset;
        let rest = &text[position..];
        let kind = if rest.starts_with(TOOL_DETAIL_MARKER_PREFIX) {
            TranscriptMarkerKind::Tool
        } else if rest.starts_with(BASH_BLOCK_MARKER_PREFIX) {
            TranscriptMarkerKind::Bash
        } else if rest.starts_with(TRANSCRIPT_IMAGE_MARKER_PREFIX) {
            TranscriptMarkerKind::Image
        } else if rest.starts_with(MARKDOWN_START_MARKER) {
            TranscriptMarkerKind::MarkdownStart
        } else if rest.starts_with(MARKDOWN_END_MARKER) {
            TranscriptMarkerKind::MarkdownEnd
        } else if rest.starts_with(TRANSCRIPT_THEME_STYLE_MARKER_PREFIX) {
            TranscriptMarkerKind::ThemeStyle
        } else if rest.starts_with(THINKING_START_MARKER) {
            TranscriptMarkerKind::ThinkingStart
        } else if rest.starts_with(THINKING_END_MARKER) {
            TranscriptMarkerKind::ThinkingEnd
        } else if rest.starts_with(SUMMARY_CARD_END_MARKER) {
            // The end marker shares the start prefix, so it is matched first.
            TranscriptMarkerKind::SummaryCardEnd
        } else if rest.starts_with(SUMMARY_CARD_START_MARKER_PREFIX) {
            TranscriptMarkerKind::SummaryCardStart
        } else {
            cursor = position + TRANSCRIPT_MARKER_LEAD.len_utf8();
            continue;
        };
        return Some((position, kind));
    }
    None
}

fn tool_detail_marker(detail_id: u64) -> String {
    format!("{TOOL_DETAIL_MARKER_PREFIX}{detail_id}{TOOL_DETAIL_MARKER_SUFFIX}")
}

fn transcript_image_marker(index: usize) -> String {
    format!("{TRANSCRIPT_IMAGE_MARKER_PREFIX}{index}{TOOL_DETAIL_MARKER_SUFFIX}")
}

/// `text` with every tool detail marker named in `detail_ids` moved to its new id, and every image
/// marker below `preview_count` moved up by `preview_offset`, in one pass.
///
/// Each marker is read once from the old numbering, so a new id that an old marker still holds is
/// never renamed a second time. Markers outside both ranges, and bodies that are not the canonical
/// number a marker is written with, are copied unchanged, the way an exact replace left them.
fn renumber_transcript_markers(
    text: &str,
    detail_ids: &HashMap<u64, u64>,
    preview_offset: usize,
    preview_count: usize,
) -> String {
    /// The marker body when it is the canonical decimal number a marker is written with.
    fn canonical_number<T: std::str::FromStr + ToString>(body: &str) -> Option<T> {
        let number = body.parse::<T>().ok()?;
        (number.to_string() == body).then_some(number)
    }

    let mut renumbered = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(lead) = rest.find(TRANSCRIPT_MARKER_LEAD) {
        renumbered.push_str(&rest[..lead]);
        let from_lead = &rest[lead..];
        let prefix = [TOOL_DETAIL_MARKER_PREFIX, TRANSCRIPT_IMAGE_MARKER_PREFIX]
            .into_iter()
            .find(|prefix| from_lead.starts_with(prefix));
        // Only a whole marker with a canonical number is one; anything else is text, and the scan
        // resumes right after its lead so a marker that follows is still found.
        let marker = prefix.and_then(|prefix| {
            let body = &from_lead[prefix.len()..];
            let end = body.find(TOOL_DETAIL_MARKER_SUFFIX)?;
            let length = prefix.len() + end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8();
            let renamed = if prefix == TOOL_DETAIL_MARKER_PREFIX {
                let old_id = canonical_number::<u64>(&body[..end])?;
                detail_ids
                    .get(&old_id)
                    .map(|new_id| tool_detail_marker(*new_id))
            } else {
                let index = canonical_number::<usize>(&body[..end])?;
                (index < preview_count).then(|| transcript_image_marker(preview_offset + index))
            };
            Some((length, renamed))
        });
        match marker {
            Some((length, renamed)) => {
                match renamed {
                    Some(renamed) => renumbered.push_str(&renamed),
                    None => renumbered.push_str(&from_lead[..length]),
                }
                rest = &from_lead[length..];
            }
            None => {
                renumbered.push(TRANSCRIPT_MARKER_LEAD);
                rest = &from_lead[TRANSCRIPT_MARKER_LEAD.len_utf8()..];
            }
        }
    }
    renumbered.push_str(rest);
    renumbered
}

/// The marker that opens one collapsible summary card in the transcript text.
fn summary_card_marker(
    kind: SummaryCardKind,
    tokens_before: u64,
    id: EntryId,
    name: &str,
) -> String {
    let name = match kind {
        SummaryCardKind::Skill => format!(":{}", encode_summary_card_name(name)),
        SummaryCardKind::Compaction | SummaryCardKind::Branch => String::new(),
    };
    format!(
        "{SUMMARY_CARD_START_MARKER_PREFIX}{}:{tokens_before}:{id}{name}{TOOL_DETAIL_MARKER_SUFFIX}",
        kind.marker_name()
    )
}

/// The card a summary marker names, as the parser reads it back from the text.
#[derive(Clone, Debug, Eq, PartialEq)]
struct SummaryCard {
    kind: SummaryCardKind,
    tokens_before: u64,
    id: EntryId,
    /// A skill card's name; the summary kinds leave it empty.
    name: String,
}

impl SummaryCard {
    /// The one-line title a collapsed card shows.
    fn collapsed_title(&self) -> String {
        self.kind
            .summary_title(self.tokens_before)
            .unwrap_or_else(|| self.name.clone())
    }

    /// The bold heading an open card shows above its body.
    fn heading(&self) -> String {
        self.kind
            .summary_heading(self.tokens_before)
            .unwrap_or_else(|| self.name.clone())
    }
}

/// Which collapsible card a marker carries; they share pi's card frame and differ in their label.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SummaryCardKind {
    Compaction,
    Branch,
    Skill,
}

impl SummaryCardKind {
    fn marker_name(self) -> &'static str {
        match self {
            Self::Compaction => "compaction",
            Self::Branch => "branch",
            Self::Skill => "skill",
        }
    }

    fn from_marker_name(name: &str) -> Option<Self> {
        match name {
            "compaction" => Some(Self::Compaction),
            "branch" => Some(Self::Branch),
            "skill" => Some(Self::Skill),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Compaction => "[compaction]",
            Self::Branch => "[branch]",
            Self::Skill => "[skill]",
        }
    }

    /// pi's collapsed line: a compaction names the tokens it replaced, a branch summary does not.
    ///
    /// A skill card has no summary title; it shows its name instead.
    fn summary_title(self, tokens_before: u64) -> Option<String> {
        match self {
            Self::Compaction if tokens_before > 0 => {
                Some(format!("Compacted from {tokens_before} tokens"))
            }
            Self::Compaction => Some("Compacted".to_owned()),
            Self::Branch => Some("Branch summary".to_owned()),
            Self::Skill => None,
        }
    }

    /// pi's markdown heading above the summary body, which a skill card replaces with its name.
    fn summary_heading(self, tokens_before: u64) -> Option<String> {
        match self {
            Self::Branch => Some("Branch Summary".to_owned()),
            Self::Compaction => self.summary_title(tokens_before),
            Self::Skill => None,
        }
    }
}

/// Reads the `<kind>:<tokensBefore>:<entry id>[:<skill name>]` payload between the marker prefix
/// and suffix. Older markers without the skill name field keep parsing.
fn summary_card_from_marker(marker: &str) -> Option<SummaryCard> {
    let mut fields = marker.splitn(4, ':');
    let kind = SummaryCardKind::from_marker_name(fields.next()?)?;
    let tokens_before = fields.next()?.parse::<u64>().ok()?;
    let id = fields.next()?.parse::<EntryId>().ok()?;
    let name = match kind {
        SummaryCardKind::Skill => decode_summary_card_name(fields.next()?)?,
        SummaryCardKind::Compaction | SummaryCardKind::Branch => String::new(),
    };
    Some(SummaryCard {
        kind,
        tokens_before,
        id,
        name,
    })
}

/// Encodes a skill name into one marker field: bytes outside the marker-safe set become `%XX`, so
/// a name cannot end the marker or add a field.
fn encode_summary_card_name(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Reverses [`encode_summary_card_name`]; a malformed field decodes to `None` and the marker is
/// dropped as invalid.
fn decode_summary_card_name(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = encoded.get(index + 1..index + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// The card rows of a collapsed summary: pi's bold label and one summary row naming its title and
/// the key that opens it. A skill card puts its label, name, and hint on one row.
fn summary_card_collapsed_rows(card: &SummaryCard, expand_key: &str) -> Vec<Line<'static>> {
    let label = |text: &'static str| {
        widgets::text::span(
            theme::fg("customMessageLabel").add_modifier(Modifier::BOLD),
            text,
        )
    };
    let text_style = theme::fg("customMessageText");
    if card.kind == SummaryCardKind::Skill {
        return vec![widgets::text::line(vec![
            label(card.kind.label()),
            widgets::text::span(text_style, format!(" {}", card.name)),
            widgets::text::span(text_style, " ("),
            widgets::text::span(theme::fg("dim"), expand_key.to_lowercase()),
            widgets::text::span(text_style, " to expand)"),
        ])];
    }
    let label = widgets::text::line(vec![label(card.kind.label())]);
    let summary = widgets::text::line(vec![
        widgets::text::span(text_style, format!("{} (", card.collapsed_title())),
        widgets::text::span(theme::fg("dim"), expand_key.to_lowercase()),
        widgets::text::span(text_style, " to expand)"),
    ]);
    vec![
        label,
        widgets::text::line(Vec::new()),
        summary,
        widgets::text::line(Vec::new()),
    ]
}

/// The rows an open summary card starts with: pi's bold label, a blank row, and the bold heading
/// above the markdown body that follows them. A skill card's heading is its name.
fn summary_card_expanded_header_rows(card: &SummaryCard) -> Vec<Line<'static>> {
    let label = widgets::text::line(vec![widgets::text::span(
        theme::fg("customMessageLabel").add_modifier(Modifier::BOLD),
        card.kind.label(),
    )]);
    let heading = widgets::text::line(vec![widgets::text::span(
        theme::fg("customMessageText").add_modifier(Modifier::BOLD),
        card.heading(),
    )]);
    vec![
        label,
        widgets::text::line(Vec::new()),
        heading,
        widgets::text::line(Vec::new()),
    ]
}

fn append_user_transcript_message(
    transcript: &mut Transcript,
    text: &str,
    image_marker: &str,
    output_pad: usize,
) {
    transcript.begin_theme_style("userMessageText", Some("userMessageBg"));
    transcript.begin_markdown();
    // pi's Markdown paddingY=1: the blank rows above and below the text belong to the message, so
    // they carry `userMessageBg` like the text does. The trailing blank row the block ends on sits
    // past the band, which is what separates the message from the output that follows it.
    let indent = " ".repeat(output_pad.min(1));
    let mut content = String::from("\n");
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            content.push('\n');
        }
        content.push_str(&indent);
        content.push_str(line);
    }
    content.push_str(image_marker);
    // The message ends on a blank band row of its own; the row past the band separates it from
    // the output below, the way pi's Markdown padding sits inside the message.
    content.push_str("\n\n");
    transcript.push_str(&content);
    transcript.end_markdown();
    transcript.end_theme_style();
}

/// The thumbnail rows of an image tool result: a header row and one row of half-block cells per
/// two pixel rows, each cell carrying the colours of the pixels it covers on its own span.
#[cfg_attr(not(test), allow(dead_code))] // Read by the frozen image-preview oracle.
fn render_image_preview(image: &Value) -> Vec<Line<'static>> {
    render_image_preview_with_width(image, TOOL_IMAGE_THUMBNAIL_WIDTH)
}

fn render_image_preview_with_width(image: &Value, width_cells: u32) -> Vec<Line<'static>> {
    let Some(mime_type) = image
        .get("mimeType")
        .or_else(|| image.get("mime_type"))
        .and_then(Value::as_str)
    else {
        return vec![plain_row("[Image preview unavailable: missing MIME type.]")];
    };
    let safe_mime_type = sanitize_single_line(mime_type);
    let Some(format) = tool_image_format(mime_type) else {
        return preview_notice(format!(
            "[Image preview unavailable: unsupported {safe_mime_type} format.]"
        ));
    };
    let Some(encoded) = image.get("data").and_then(Value::as_str) else {
        return preview_notice(format!(
            "[Image preview unavailable: invalid {safe_mime_type} data.]"
        ));
    };
    if encoded.len() > MAX_IMAGE_BASE64_BYTES {
        return preview_notice(format!(
            "[Image preview skipped: {safe_mime_type} payload is too large.]"
        ));
    }
    let Ok(bytes) = STANDARD.decode(encoded) else {
        return preview_notice(format!(
            "[Image preview unavailable: invalid {safe_mime_type} data.]"
        ));
    };
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_DECODED_BYTES);
    reader.limits(limits);
    let Ok(decoded) = reader.decode() else {
        return preview_notice(format!(
            "[Image preview unavailable: could not decode {safe_mime_type}.]"
        ));
    };
    let (source_width, source_height) = decoded.dimensions();
    let thumbnail = decoded.thumbnail(width_cells.max(1), TOOL_IMAGE_THUMBNAIL_HEIGHT);
    let mut lines = vec![plain_row(format!(
        "Image preview · {safe_mime_type} · {source_width}×{source_height}"
    ))];
    for y in (0..thumbnail.height()).step_by(2) {
        let mut spans = Vec::with_capacity(thumbnail.width() as usize);
        for x in 0..thumbnail.width() {
            let top = blend_preview_pixel(thumbnail.get_pixel(x, y).0);
            let bottom = (y + 1 < thumbnail.height())
                .then(|| blend_preview_pixel(thumbnail.get_pixel(x, y + 1).0));
            let mut style = Style::new().fg(Color::Rgb(top[0], top[1], top[2]));
            if let Some(bottom) = bottom {
                style = style.bg(Color::Rgb(bottom[0], bottom[1], bottom[2]));
            }
            spans.push(text::span(style, "▀"));
        }
        lines.push(text::line(spans));
    }
    // The builder closed every row with a reset and a newline, which opens a last empty row.
    lines.push(text::line(Vec::new()));
    lines
}

/// A one-row preview notice followed by the empty row the builder's trailing newline painted.
fn preview_notice(message: String) -> Vec<Line<'static>> {
    vec![plain_row(message), text::line(Vec::new())]
}

fn tool_image_format(mime_type: &str) -> Option<ImageFormat> {
    match mime_type {
        "image/bmp" => Some(ImageFormat::Bmp),
        "image/gif" => Some(ImageFormat::Gif),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/png" => Some(ImageFormat::Png),
        "image/webp" => Some(ImageFormat::WebP),
        _ => None,
    }
}

fn load_prompt_image(argument: &str) -> Result<(RawImageContent, String, usize)> {
    let path_text = unquote_image_path(argument.trim());
    if path_text.is_empty() {
        bail!("provide a file path");
    }
    let path = PathBuf::from(path_text);
    let mut reader = File::open(&path)
        .with_context(|| format!("open {}", path.display()))?
        .take((MAX_PROMPT_IMAGE_RAW_BYTES as u64).saturating_add(1));
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    if bytes.len() > MAX_PROMPT_IMAGE_RAW_BYTES {
        bail!(
            "image file exceeds the {} MiB attachment limit",
            MAX_PROMPT_IMAGE_RAW_BYTES / (1024 * 1024)
        );
    }
    if bytes.is_empty() {
        bail!("image file is empty");
    }

    let image = RawImageContent::from_image_bytes(&bytes).context("read image attachment")?;
    let source_bytes = bytes.len();
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(sanitize_single_line)
        .unwrap_or_else(|| "image".to_owned());
    Ok((image, name, source_bytes))
}

fn unquote_image_path(path: &str) -> &str {
    if path.len() >= 2 {
        let (first, last) = (path.as_bytes()[0], path.as_bytes()[path.len() - 1]);
        if matches!((first, last), (b'"', b'"') | (b'\'', b'\'')) {
            return &path[1..path.len() - 1];
        }
    }
    path
}

fn blend_preview_pixel([red, green, blue, alpha]: [u8; 4]) -> [u8; 3] {
    const BACKGROUND: u32 = 20;
    let alpha = u32::from(alpha);
    let blend =
        |channel: u8| ((u32::from(channel) * alpha + BACKGROUND * (255 - alpha) + 127) / 255) as u8;
    [blend(red), blend(green), blend(blue)]
}

fn compact_tool_summary(value: &str) -> String {
    const MAX_GRAPHEMES: usize = 160;
    let mut graphemes = value.graphemes(true);
    let mut summary = String::new();
    for grapheme in graphemes.by_ref().take(MAX_GRAPHEMES) {
        summary.push_str(&sanitize_single_line(grapheme));
    }
    if graphemes.next().is_some() {
        summary.push('…');
    }
    summary
}

fn tool_render_limit(input: &Value) -> Option<String> {
    let value = input.get("limit").filter(|value| !value.is_null())?;
    parse_render_number(value)
        .and_then(|limit| limit.is_finite().then(|| format!("{}", limit as u64)))
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

fn shorten_display_path(path: &str, workspace_root: Option<&Path>, home: Option<&Path>) -> String {
    if path.is_empty() || path == "~" || path.starts_with("~/") {
        return path.to_owned();
    }
    let path_buf = Path::new(path);
    if !path_buf.is_absolute() {
        return path.to_owned();
    }
    if let Some(root) = workspace_root {
        if path_buf == root {
            return ".".to_owned();
        }
        if let Ok(relative) = path_buf.strip_prefix(root)
            && !relative.as_os_str().is_empty()
        {
            return relative.to_string_lossy().into_owned();
        }
    }
    if let Some(home) = home {
        if path_buf == home {
            return "~".to_owned();
        }
        if let Ok(relative) = path_buf.strip_prefix(home)
            && !relative.as_os_str().is_empty()
        {
            return format!("~/{}", relative.to_string_lossy());
        }
    }
    path.to_owned()
}

fn shorten_paths_in_text(text: &str, workspace_root: Option<&Path>, home: Option<&Path>) -> String {
    let mut shortened = text.to_owned();
    if let Some(root) = workspace_root {
        let root = root.to_string_lossy();
        let root = root.trim_end_matches(['/', '\\']);
        if !root.is_empty() {
            shortened = shortened.replace(&format!("{root}/"), "");
            shortened = shortened.replace(&format!("{root}\\"), "");
        }
    }
    if let Some(home) = home {
        let home_text = home.to_string_lossy();
        let home_text = home_text.trim_end_matches(['/', '\\']);
        if !home_text.is_empty() {
            shortened = shortened.replace(&format!("{home_text}/"), "~/");
            shortened = shortened.replace(&format!("{home_text}\\"), "~\\");
            if shortened == home_text {
                shortened = "~".to_owned();
            }
        }
    }
    shortened
}

fn tool_render_path(input: &Value, workspace_root: Option<&Path>) -> String {
    input
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(|path| {
            compact_tool_summary(&shorten_display_path(
                path,
                workspace_root,
                home_dir().as_deref(),
            ))
        })
        .unwrap_or_else(|| ".".to_owned())
}

/// One painted part of a tool card title.
///
/// pi's call renderers color the tool name, the path or search pattern and a read line range in
/// separate tokens, so the title keeps its parts apart: the card paints them as spans and the
/// plain summary joins the same text.
struct ToolTitleSegment {
    token: &'static str,
    bold: bool,
    text: String,
}

fn tool_title_segments(
    detail: &ToolCallDetails,
    workspace_root: Option<&Path>,
) -> Vec<ToolTitleSegment> {
    let home = home_dir();
    let shorten = |path: &str| {
        compact_tool_summary(&shorten_display_path(path, workspace_root, home.as_deref()))
    };
    let name = |name: &str| ToolTitleSegment {
        token: "toolTitle",
        bold: true,
        text: name.to_owned(),
    };
    let path = || ToolTitleSegment {
        token: "accent",
        bold: false,
        text: format!(
            " {}",
            detail
                .input
                .get("path")
                .and_then(Value::as_str)
                .map(shorten)
                .unwrap_or_else(|| "?".to_owned())
        ),
    };
    let pattern = || {
        detail
            .input
            .get("pattern")
            .and_then(Value::as_str)
            .map(compact_tool_summary)
            .unwrap_or_else(|| "?".to_owned())
    };
    let limit = |prefix: &str, suffix: &str| {
        tool_render_limit(&detail.input).map(|limit| ToolTitleSegment {
            token: "toolOutput",
            bold: false,
            text: format!("{prefix}{limit}{suffix}"),
        })
    };
    let plain = |text: String| {
        vec![ToolTitleSegment {
            token: "toolTitle",
            bold: false,
            text,
        }]
    };
    match detail.name.as_str() {
        "bash" => plain(bash_call_summary(detail, workspace_root)),
        "read" => {
            let mut segments = vec![name("read"), path()];
            let range = read_line_range_suffix(&detail.input);
            if !range.is_empty() {
                segments.push(ToolTitleSegment {
                    token: "warning",
                    bold: false,
                    text: range,
                });
            }
            segments
        }
        "edit" | "write" => vec![name(&detail.name), path()],
        "find" => {
            let mut segments = vec![
                name("find"),
                ToolTitleSegment {
                    token: "accent",
                    bold: false,
                    text: format!(" {}", pattern()),
                },
                ToolTitleSegment {
                    token: "toolOutput",
                    bold: false,
                    text: format!(" in {}", tool_render_path(&detail.input, workspace_root)),
                },
            ];
            segments.extend(limit(" (limit ", ")"));
            segments
        }
        "grep" => {
            let mut segments = vec![
                name("grep"),
                ToolTitleSegment {
                    token: "accent",
                    bold: false,
                    text: format!(" /{}/", pattern()),
                },
                ToolTitleSegment {
                    token: "toolOutput",
                    bold: false,
                    text: format!(" in {}", tool_render_path(&detail.input, workspace_root)),
                },
            ];
            if let Some(glob) = detail
                .input
                .get("glob")
                .and_then(Value::as_str)
                .filter(|glob| !glob.is_empty())
            {
                segments.push(ToolTitleSegment {
                    token: "toolOutput",
                    bold: false,
                    text: format!(" ({})", compact_tool_summary(glob)),
                });
            }
            segments.extend(limit(" limit ", ""));
            segments
        }
        "ls" => {
            let mut segments = vec![
                name("ls"),
                ToolTitleSegment {
                    token: "accent",
                    bold: false,
                    text: format!(" {}", tool_render_path(&detail.input, workspace_root)),
                },
            ];
            segments.extend(limit(" (limit ", ")"));
            segments
        }
        _ => plain(sanitize_single_line(&detail.name)),
    }
}

/// The tool card title line in pi's segmented call style: the tool name bold, paths and patterns
/// in `accent`, and a read line range in `warning`.
fn tool_call_title(detail: &ToolCallDetails, workspace_root: Option<&Path>) -> Line<'static> {
    text::line(
        tool_title_segments(detail, workspace_root)
            .into_iter()
            .map(|segment| {
                let style = theme::fg(segment.token);
                let style = if segment.bold {
                    style.add_modifier(Modifier::BOLD)
                } else {
                    style
                };
                text::span(style, segment.text)
            })
            .collect(),
    )
}

/// The title's text alone, for the places that only compare or search it.
#[cfg_attr(not(test), allow(dead_code))]
fn tool_call_summary(detail: &ToolCallDetails, workspace_root: Option<&Path>) -> String {
    tool_title_segments(detail, workspace_root)
        .into_iter()
        .map(|segment| segment.text)
        .collect()
}

fn bash_call_summary(detail: &ToolCallDetails, workspace_root: Option<&Path>) -> String {
    let home = home_dir();
    detail
        .input
        .get("command")
        .and_then(Value::as_str)
        .map(|command| {
            format!(
                "$ {}",
                compact_tool_summary(&shorten_paths_in_text(
                    command,
                    workspace_root,
                    home.as_deref()
                ))
            )
        })
        .unwrap_or_else(|| sanitize_single_line(&detail.name))
}

/// The `lines()` count of an output whose `\n` bytes are already counted.
fn tool_output_line_count(output: &str, newlines: usize) -> usize {
    if output.is_empty() {
        0
    } else if output.ends_with('\n') {
        newlines
    } else {
        newlines.saturating_add(1)
    }
}

/// How many `\n` bytes `output` holds; the one scan a fresh output needs.
fn count_output_newlines(output: &str) -> usize {
    output.bytes().filter(|byte| *byte == b'\n').count()
}

/// Trims the streamed tool output to the newest bytes and lines.
///
/// `newlines` is the number of `\n` bytes in `output`, tracked as the deltas arrive, so the check
/// costs a comparison instead of a walk over up to `MAX_TOOL_OUTPUT_UPDATE_BYTES` on every delta.
fn trim_tool_output_tail(output: &mut String, newlines: &mut usize) -> bool {
    let mut removed_output = false;
    if output.len() > MAX_TOOL_OUTPUT_UPDATE_BYTES {
        let mut start = output.len() - MAX_TOOL_OUTPUT_UPDATE_BYTES;
        while !output.is_char_boundary(start) {
            start += 1;
        }
        if let Some(newline) = output[start..].find('\n') {
            start += newline + 1;
        }
        *newlines = newlines.saturating_sub(count_output_newlines(&output[..start]));
        output.drain(..start);
        removed_output = true;
    }

    let excess_lines =
        tool_output_line_count(output, *newlines).saturating_sub(MAX_TOOL_OUTPUT_UPDATE_LINES);
    if excess_lines > 0 {
        let mut start = 0;
        let mut removed_newlines = 0usize;
        for _ in 0..excess_lines {
            let Some(newline) = output[start..].find('\n') else {
                break;
            };
            start += newline + 1;
            removed_newlines += 1;
        }
        if start > 0 {
            *newlines = newlines.saturating_sub(removed_newlines);
            output.drain(..start);
            removed_output = true;
        }
    }
    removed_output
}

fn read_line_range_suffix(input: &Value) -> String {
    let offset_arg = input.get("offset").filter(|value| !value.is_null());
    let limit_arg = input.get("limit").filter(|value| !value.is_null());
    let offset = offset_arg.and_then(parse_render_number);
    let limit = limit_arg.and_then(parse_render_number);
    if offset_arg.is_some() && offset.is_none() || limit_arg.is_some() && limit.is_none() {
        return String::new();
    }
    if offset_arg.is_none() && limit_arg.is_none() {
        return String::new();
    }
    let start = offset.unwrap_or(1.0);
    if !start.is_finite() {
        return String::new();
    }
    let Some(limit) = limit else {
        return format!(":{start}");
    };
    if !limit.is_finite() {
        return String::new();
    }
    let end = start + limit - 1.0;
    if end == 0.0 {
        format!(":{start}")
    } else {
        format!(":{start}-{end}")
    }
}

fn parse_render_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(value) if !value.trim().is_empty() => value.trim().parse().ok(),
        _ => None,
    }
}

/// The delay before the next automatic retry attempt, as the status row counts it down.
#[derive(Clone, Copy)]
struct RetryStatus {
    attempt: u32,
    max_attempts: u32,
    deadline: Instant,
    remaining_secs: u64,
}

fn retry_status_text(attempt: u32, max_attempts: u32, remaining_secs: u64) -> String {
    format!("Retrying ({attempt}/{max_attempts}) in {remaining_secs}s… · Esc cancel")
}

/// The status `App::apply_model_catalog_refresh` leaves after a failed refresh, which the model
/// picker repeats below its list.
const MODEL_CATALOG_REFRESH_FAILED: &str = "Model catalog refresh failed";

#[derive(Clone, Debug, Eq, PartialEq)]
struct ModelCatalogRefreshRequest {
    request_id: u64,
    provider: String,
}

#[derive(Clone)]
struct ModelCatalogRefreshSink {
    tab_id: usize,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
}

/// Reasoning or thinking blocks a provider reported as withheld from one reply.
#[derive(Clone, Debug, Eq, PartialEq)]
struct DroppedReasoning {
    diagnostic: &'static str,
    provider: &'static str,
    singular: &'static str,
    plural: &'static str,
    count: usize,
    reasons: Vec<String>,
}

fn dropped_reasoning_from_message(message: &Value) -> Option<DroppedReasoning> {
    let diagnostics = message.get("diagnostics")?.as_array()?;
    for diagnostic in diagnostics {
        let (diagnostic_type, provider, dropped_type, singular, plural) =
            match diagnostic.get("type").and_then(Value::as_str) {
                Some("anthropic_input_transformations") => (
                    "anthropic_input_transformations",
                    "Anthropic",
                    "thinking_dropped",
                    "thinking block",
                    "thinking blocks",
                ),
                Some("openai_input_transformations") => (
                    "openai_input_transformations",
                    "OpenAI",
                    "reasoning",
                    "reasoning item",
                    "reasoning items",
                ),
                _ => continue,
            };
        let transformations = diagnostic
            .get("details")
            .and_then(|details| details.get("transformations"))
            .and_then(Value::as_array)?;
        let mut count = 0;
        let mut reasons = Vec::new();
        for transformation in transformations {
            if transformation.get("type").and_then(Value::as_str) != Some(dropped_type) {
                continue;
            }
            count += 1;
            if let Some(reason) = transformation.get("reason").and_then(Value::as_str)
                && !reasons.iter().any(|existing| existing == reason)
            {
                reasons.push(reason.to_owned());
            }
        }
        if count == 0 {
            continue;
        }
        return Some(DroppedReasoning {
            diagnostic: diagnostic_type,
            provider,
            singular,
            plural,
            count,
            reasons,
        });
    }
    None
}

fn dropped_reasoning_notice(dropped: &DroppedReasoning) -> String {
    let noun = if dropped.count == 1 {
        dropped.singular
    } else {
        dropped.plural
    };
    let reasons = if dropped.reasons.is_empty() {
        String::new()
    } else {
        format!(": {}", dropped.reasons.join(", "))
    };
    format!(
        "{} dropped {} {}{} (details in session)",
        dropped.provider, dropped.count, noun, reasons
    )
}

/// A short message the frame composites over the top-right corner until `until`.
struct Flash {
    message: String,
    until: Instant,
}

/// Converts wheel events into line counts. `auto` follows the event velocity the way pi's
/// `WheelScrollAccelerator` does: a slow notch moves one line, a fast spin up to six.
struct WheelScrollAccelerator {
    last_time: Option<Instant>,
    last_direction: i8,
    average_gap_ms: Option<f32>,
    carry: f32,
}

impl Default for WheelScrollAccelerator {
    fn default() -> Self {
        Self {
            last_time: None,
            last_direction: 0,
            average_gap_ms: None,
            carry: 0.0,
        }
    }
}

impl WheelScrollAccelerator {
    /// The positive line count for a wheel event in `direction` at `now`.
    fn next(&mut self, direction: i8, now: Instant) -> usize {
        if self.last_direction != direction
            || self
                .last_time
                .is_none_or(|last| now.duration_since(last).as_millis() > 200)
        {
            self.last_time = Some(now);
            self.last_direction = direction;
            self.average_gap_ms = None;
            self.carry = 0.0;
            return 1;
        }
        let gap = now
            .duration_since(self.last_time.expect("the last event is present"))
            .as_millis() as f32;
        self.last_time = Some(now);
        if gap < 5.0 {
            return 1;
        }
        let average = self
            .average_gap_ms
            .map_or(gap, |previous| (previous + gap) / 2.0);
        self.average_gap_ms = Some(average);
        let lines = (100.0 / average).clamp(1.0, 6.0) + self.carry;
        let whole = lines.floor();
        self.carry = lines - whole;
        (whole as usize).max(1)
    }
}

struct App {
    provider_label: String,
    api_label: Option<String>,
    model_label: String,
    session_name: Option<String>,
    session_name_pending: bool,
    session_info_pending: bool,
    /// A `/sandbox` subcommand is running off the event loop.
    sandbox_command_pending: bool,
    model_switch_pending: bool,
    model_switch_uncertain: bool,
    /// Set while the tab's session runs on the signed-out placeholder model: prompts stay in the
    /// editor until `/login` or `/model` selects a model with a credential.
    needs_login: bool,
    /// A `provider/model` the main loop switches this tab to, set when a login finishes while
    /// the tab is signed out.
    pending_login_model: Option<String>,
    thinking_selection: ThinkingSelection,
    thinking_switch_pending: bool,
    thinking_switch_uncertain: bool,
    auto_compaction_enabled: bool,
    auto_retry_enabled: bool,
    retry_status: Option<RetryStatus>,
    agent_setting_pending: Option<AutoAgentSetting>,
    agent_setting_sync_id: Option<u64>,
    agent_setting_sync_owner: Option<usize>,
    shared_agent_setting_pending: Option<SharedAgentSettingPending>,
    agent_setting_uncertain: HashSet<AutoAgentSetting>,
    manual_compaction_pending: bool,
    manual_compaction_uncertain: bool,
    /// Result of the last run or manual compaction, reported to the terminal until
    /// the next run starts.
    program_outcome: ProgramOutcome,
    task_completion_notification_mode: TaskCompletionNotificationMode,
    notification_prompt: Option<String>,
    notification_assistant_text: Option<String>,
    notification_stop_reason: Option<String>,
    notification_error: Option<String>,
    pending_queue_input: Option<QueuedInputRequest>,
    uncertain_queue_drafts: Vec<QueuedInputRequest>,
    queue_input_uncertain: bool,
    prompt: String,
    keymap: keymap::KeymapCell,
    show_thinking_blocks: bool,
    show_cache_miss_notices: bool,
    /// Diagnostics of the previous assistant reply, for Pi's new-loss comparison.
    last_dropped_reasoning: Option<DroppedReasoning>,
    editor_padding_x: usize,
    output_pad: usize,
    autocomplete_max_visible: usize,
    quiet_startup: bool,
    double_escape_action: preferences::DoubleEscapeAction,
    tree_filter_mode: SessionTreeFilter,
    enable_skill_commands: bool,
    show_images: bool,
    image_width_cells: usize,
    auto_resize_images: bool,
    block_images: bool,
    show_hardware_cursor: bool,
    show_terminal_progress: bool,
    scrollbar_mode: preferences::ScrollbarMode,
    copy_on_select: bool,
    /// Wheel scroll rows per notch; `None` keeps the automatic three-row step.
    wheel_scroll_lines: Option<usize>,
    /// The velocity state for `wheel_scroll_lines = None` (`auto`).
    wheel_accelerator: WheelScrollAccelerator,
    /// The resource groups the startup header lists, in Context/Skills/Prompts/Themes order.
    startup_resources: Vec<(String, Vec<String>)>,
    /// Thinking runs whose visibility is flipped from `show_thinking_blocks`, by run index.
    toggled_thinking_runs: HashSet<usize>,
    /// Whether summary cards start expanded; the expand key flips this default with the tool
    /// cards, the way pi's `toolOutputExpanded` opens every expandable component at once.
    summary_cards_expanded: bool,
    /// Summary cards whose expansion is flipped from `summary_cards_expanded`, by entry id.
    toggled_summary_cards: HashSet<EntryId>,
    cursor: usize,
    prompt_vertical_column: Option<usize>,
    prompt_undo: Vec<PromptSnapshot>,
    prompt_redo: Vec<PromptSnapshot>,
    prompt_pastes: BTreeMap<u64, Arc<str>>,
    prompt_paste_counter: u64,
    last_prompt_edit_was_word: bool,
    prompt_kill_ring: KillRing,
    last_prompt_action: PromptAction,
    prompt_yank_byte_range: Option<(usize, usize)>,
    prompt_jump: Option<PromptJumpDirection>,
    last_ctrl_c: Option<Instant>,
    last_escape: Option<Instant>,
    /// The copy confirmation the frame composites over the top-right corner, if one is still live.
    flash: Option<Flash>,
    prompt_history: VecDeque<String>,
    prompt_history_index: Option<usize>,
    prompt_history_draft: Option<PromptHistoryDraft>,
    prompt_autocomplete_request: Option<PromptAutocompleteKey>,
    prompt_autocomplete_request_id: u64,
    prompt_autocomplete_task: Option<tokio::task::AbortHandle>,
    prompt_autocomplete_menu: Option<PromptAutocompleteMenu>,
    pending_paste_autocomplete: bool,
    model_autocomplete_items: Vec<PromptAutocompleteItem>,
    thinking_autocomplete_items: Vec<PromptAutocompleteItem>,
    /// The per-model thinking levels loaded with the session settings.
    model_thinking_levels: BTreeMap<String, ThinkingSelection>,
    prompt_resource_items: Vec<PromptAutocompleteItem>,
    current_model_value: Option<String>,
    /// The `defaultModel` setting last read from or written to the user settings file.
    default_model_value: Option<String>,
    last_assistant_text: Option<String>,
    /// Provider-reported model of the last assistant response when it differed
    /// from the selected model, such as an OpenRouter router picking a concrete
    /// model.
    last_routed_model: Option<String>,
    pending_images: Vec<RawImageContent>,
    pending_image_source_bytes: usize,
    transcript: Transcript,
    status: String,
    last_cache_hit_rate: Option<f64>,
    context_window: Option<u64>,
    context_percent: Option<f64>,
    session_usage: Option<SessionUsageTotals>,
    /// Queued steering texts reported by a remote session snapshot.
    remote_queue_steering: Vec<String>,
    /// Queued follow-up texts reported by a remote session snapshot.
    remote_queue_follow_up: Vec<String>,
    /// Whether the current provider credential is a subscription (OAuth) credential.
    subscription_credential: bool,
    /// Whether `warnings.anthropicExtraUsage` may warn about paid extra usage.
    anthropic_extra_usage_warning: bool,
    /// Set after this app has appended the Anthropic extra-usage warning.
    anthropic_warning_shown: bool,
    spinner_frame: usize,
    streaming_tool_calls: BTreeMap<usize, StreamingToolCall>,
    streaming_thinking: BTreeMap<usize, String>,
    streaming_text_content: Option<StreamingTextContent>,
    retry_stream_start_offset: Option<usize>,
    assistant_markdown_open: bool,
    state: RunState,
    goal_state: GoalState,
    plan_active: bool,
    /// The preset reported by the owning session; `None` until its first state event.
    permission_preset: Option<PermissionPreset>,
    todo_state: TodoState,
    show_progress_details: bool,
    show_todos: bool,
    todos_scroll_from_bottom: usize,
    show_goal: bool,
    goal_scroll_from_bottom: usize,
    expanded_tool_details: HashSet<u64>,
    all_tool_details_expanded: bool,
    tool_detail_focus: Option<usize>,
    reveal_focused_tool_detail: bool,
    show_streaming_tool_details: bool,
    scroll_from_bottom: usize,
    /// The `scroll_from_bottom` the reader last parked away from the end, held still while new
    /// output grows the document below it.
    ///
    /// Only a reader who scrolled away from the end sets it; a frame that merely repositions a
    /// follow-to-bottom reader leaves it `None`. While it is set, new rows below the window move
    /// nothing above the window, so streamed model output never slides the text the reader is
    /// looking at.
    transcript_frozen_scroll: Option<usize>,
    /// The transcript rows the last painted frame had room for, which is what a page step
    /// scrolls by.
    transcript_rows: usize,
    /// The transcript drag selection, in document rows and columns.
    transcript_selection: Option<TranscriptSelection>,
    /// The prompt screen selection: the grapheme ends of a drag inside the input rows.
    prompt_selection: Option<PromptSelection>,
    /// Set while a transcript drag past the window edge scrolls one row per interval.
    transcript_autoscroll: Option<TranscriptAutoScroll>,
    /// The last left press that started a transcript selection, which counts the clicks a double
    /// or triple click needs.
    transcript_last_click: Option<TranscriptClick>,
    /// The open transcript search, `None` while the prompt editor owns the keys.
    search: Option<TranscriptSearch>,
    /// Set when the search opens before the frame that reports the text it matches against.
    search_pending_refresh: bool,
    /// The plain text of every transcript document row the last painted frame drew from, which is
    /// what an open search matches against.
    last_transcript_text: TranscriptText,
    /// The document rows the last painted frame drew from, which is what a prompt jump measures by
    /// and does not need the plain text for.
    document_rows: usize,
    /// The document row that starts each user prompt of the last painted frame, in document order,
    /// which is what a prompt jump scrolls to.
    last_user_prompt_rows: Vec<usize>,
    /// The clickable link labels the last painted transcript frame drew, in screen cells.
    last_hyperlink_hits: Vec<HyperlinkHit>,
    /// Set while a left press that landed on the transcript scrollbar is dragging it.
    transcript_scrollbar_drag: bool,
    /// Track rows between the pointer and the top of the thumb when the drag started.
    transcript_scrollbar_grab: usize,
    /// When the transcript last scrolled, which keeps the `Auto` scrollbar on screen briefly.
    transcript_scroll_activity: Option<Instant>,
    /// The screen cell the newest pointer report landed on: a bare pointer move updates it and the
    /// scrollbar hover reads it, so a `Moved` report never starts a selection or a click.
    pointer: Option<(u16, u16)>,
    /// The text the last transcript paint extracted from the document, reused while a frame paints
    /// the same lines.
    /// The overlay rows the last frame built, with the state they were built from, so a frame with
    /// nothing new to show reuses them instead of sanitizing, styling and wrapping them again.
    pending_interactions: VecDeque<UiInteractionRequest>,
    pending_remote_prompt: Option<PendingRemotePrompt>,
    remote_turn_uncertain: bool,
    interaction_input: String,
    interaction_cursor: usize,
    interaction_vertical_column: Option<usize>,
    interaction_choice: usize,
    remote_access: Option<RemoteAccess>,
    access_panel: Option<AccessPanel>,
    model_picker: Option<ModelPicker>,
    model_picker_scope: ModelScope,
    model_catalog_refresh: Option<ModelCatalogRefreshRequest>,
    next_model_catalog_refresh_id: u64,
    model_catalog_refresh_sink: Option<ModelCatalogRefreshSink>,
    theme_picker: Option<ThemePicker>,
    permission_preset_picker: Option<PermissionPresetPicker>,
    thinking_picker: Option<ThinkingPicker>,
    model_thinking_picker: Option<ModelThinkingPicker>,
    login: Option<login::LoginUi>,
    /// The `/im` setup wizard, when the user opened it.
    im_setup: Option<im_setup::ImSetupUi>,
    session_picker: Option<SessionPicker>,
    /// The newest `/resume` listing; rows from a superseded request are dropped.
    session_picker_request_id: u64,
    settings_picker: Option<SettingsPicker>,
    warnings_picker: Option<WarningsPicker>,
    trust_picker: Option<TrustPicker>,
    scoped_models: Vec<ScopedModel>,
    scoped_model_options: Vec<ScopedModelOption>,
    scoped_models_editor: Option<ScopedModelsEditor>,
    /// The scoped-models editor's search row; `/scoped-models` resets it on open.
    scoped_models_query: LineEditor,
    durable_panel: Option<DurablePanel>,
    pending_resume_session: Option<SessionId>,
    branch_picker: Option<BranchPicker>,
    tree_label_edit: Option<TreeLabelEditor>,
    tree_navigation_confirm: bool,
    /// The newest post-navigation transcript re-read; snapshots from a superseded
    /// read are dropped instead of replacing fresher history.
    transcript_refresh_id: u64,
    pending_branch: Option<(SessionId, BranchPoint, Option<String>)>,
    rename_prefill: bool,
    reload_status_pending: Option<String>,
    steering_mode: QueueMode,
    follow_up_mode: QueueMode,
    /// Preferred provider transport from settings; the settings row cycles it.
    preferred_transport: PreferredTransport,
    /// Install telemetry from settings; the settings row toggles it.
    install_telemetry: bool,
    /// The HTTP header or body idle timeout from settings; the settings row cycles it.
    http_idle_timeout_ms: u64,
    queue_modes_initialized: bool,
    workspace_root: Option<PathBuf>,
    bash_running: bool,
    /// The `!` command still running, streamed above the transcript tail until it finishes.
    live_bash: Option<LiveBash>,
}

/// The live output of one `!` command, painted as a box while the command runs.
#[derive(Clone, Debug)]
struct LiveBash {
    command: String,
    output: String,
    exclude_from_context: bool,
}

#[cfg(test)]
impl App {
    /// A model picker whose rows match `query` and this app's model scope, for tests that seed
    /// the picker directly instead of opening it.
    fn model_picker_with(
        &self,
        items: Vec<PromptAutocompleteItem>,
        query: LineEditor,
        selected: usize,
    ) -> ModelPicker {
        ModelPicker::new(
            items,
            query,
            selected,
            self.model_picker_scope,
            &self.scoped_models,
            self.current_model_value.as_deref(),
            self.default_model_value.as_deref(),
        )
    }
}

struct AccessPanel {
    identity: RemoteAccess,
    session_id: String,
    grants: Vec<RemoteSessionGrant>,
    selected: usize,
    created_token: Option<RemoteCreatedGrant>,
    revoke_confirmation: Option<String>,
    status: String,
}

struct DurablePanel {
    tasks: Vec<RemoteDurableTask>,
    selected: usize,
    loading: bool,
    detail: Option<DurableTaskDetail>,
}

struct DurableTaskDetail {
    task: RemoteDurableTask,
    entries: Vec<RemoteDurableEntry>,
    next_after: Option<i64>,
    loading: bool,
}

struct Tab {
    id: usize,
    title: String,
    app: App,
    autocomplete_root: Option<PathBuf>,
    git_branch: Option<String>,
    session_reader: Option<SessionReadHandle>,
    session_store: Option<SessionStore>,
    session_id: Option<SessionId>,
    bash_control: BashControlHandle,
    queue_control: Option<AgentQueueHandle>,
    remote_session_id: Option<String>,
    prompt_tx: mpsc::UnboundedSender<TuiPrompt>,
    queue_tx: mpsc::UnboundedSender<QueuedInputRequest>,
    dequeue_tx: mpsc::UnboundedSender<()>,
    setting_tx: mpsc::UnboundedSender<SessionSettingRequest>,
    remote_interaction_tx: Option<mpsc::UnboundedSender<RemoteInteractionReply>>,
    cancel_tx: tokio::sync::watch::Sender<CancelCommand>,
    worker: Option<JoinHandle<Result<()>>>,
    interaction_worker: Option<JoinHandle<()>>,
}

struct NewTabParams {
    id: usize,
    session: AgentSession,
    settings: SessionSettings,
    provider: ProviderKind,
    api: Option<ProviderApi>,
    model: String,
    model_autocomplete_items: Vec<PromptAutocompleteItem>,
    thinking_autocomplete_items: Vec<PromptAutocompleteItem>,
    scoped_model_options: Vec<ScopedModelOption>,
    keymap: keymap::KeymapCell,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
}

impl Tab {
    fn new(params: NewTabParams) -> Self {
        let NewTabParams {
            id,
            mut session,
            settings,
            provider,
            api,
            model,
            model_autocomplete_items,
            thinking_autocomplete_items,
            scoped_model_options,
            keymap,
            event_tx,
        } = params;
        let autocomplete_root = settings.tool_dir.canonicalize().ok();
        let git_branch = read_git_branch(&settings.tool_dir);
        let session_store = Some(settings.store.clone());
        session.set_prompt_templates(Arc::clone(&settings.prompt_templates));
        session.set_skill_catalog(Arc::clone(&settings.skills));
        let mut prompt_resource_items = prompt_resource_autocomplete_items(
            settings.prompt_templates.commands(),
            settings.skills.iter(),
            preferences::current().enable_skill_commands,
        );
        prompt_resource_items.extend(global_plugin_prompt_autocomplete_items());
        let session_reader = session.session_read_handle();
        let bash_control = session.bash_control_handle();
        let queue_control = Some(session.queue_handle());
        let session_id_value = session.session_id();
        let session_id = session_id_value.map(|id| id.to_string());
        let (interaction_client, interaction_receiver) = InteractionClient::channel();
        session.set_interaction_client(interaction_client.clone());
        let session_name = session.session_name();
        let mut app = App::new(
            provider.name(),
            api.map(|api| api.to_string()),
            &model,
            String::new(),
            session_id,
        );
        app.startup_resources = startup_resources(
            &settings.tool_dir,
            &settings.prompt_templates,
            &settings.skills,
        );
        app.keymap = keymap;
        if !app.keymap.current().diagnostics().is_empty() {
            app.status = format!(
                "{} · Keybindings: {}",
                app.status,
                app.keymap.current().diagnostics().join(" · ")
            );
        }
        app.model_autocomplete_items = model_autocomplete_items;
        app.model_catalog_refresh_sink = Some(ModelCatalogRefreshSink {
            tab_id: id,
            event_tx: event_tx.clone(),
        });
        app.task_completion_notification_mode = settings.task_completion_notification_mode;
        app.http_idle_timeout_ms = settings.settings.http_idle_timeout_ms;
        app.preferred_transport = settings.settings.preferred_transport;
        app.install_telemetry = settings.settings.enable_install_telemetry;
        app.anthropic_extra_usage_warning = settings.settings.anthropic_extra_usage_warning;
        app.thinking_autocomplete_items = thinking_autocomplete_items;
        app.model_thinking_levels = settings.settings.model_thinking_levels.clone();
        app.scoped_model_options = scoped_model_options;
        app.scoped_models = session.scoped_models().to_vec();
        app.prompt_resource_items = prompt_resource_items;
        app.current_model_value = Some(format!("{}/{}", provider.id(), model));
        app.session_name = session_name.clone();
        app.workspace_root = settings
            .tool_dir
            .canonicalize()
            .ok()
            .or_else(|| Some(settings.tool_dir.clone()));
        let queue_status = session.queue_handle().status();
        app.steering_mode = queue_status.steering_mode;
        app.follow_up_mode = queue_status.follow_up_mode;
        app.update_thinking_selection(session.thinking_selection());
        app.update_agent_settings(
            session.auto_compaction_enabled(),
            session.auto_retry_enabled(),
        );
        app.permission_preset = Some(session.permission_preset());
        let (prompt_tx, prompt_rx) = mpsc::unbounded_channel::<TuiPrompt>();
        let (queue_tx, queue_rx) = mpsc::unbounded_channel::<QueuedInputRequest>();
        let (dequeue_tx, dequeue_rx) = mpsc::unbounded_channel::<()>();
        let (setting_tx, setting_rx) = mpsc::unbounded_channel::<SessionSettingRequest>();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(CancelCommand::Idle);
        let interaction_worker = tokio::spawn(forward_interactions(
            id,
            interaction_receiver,
            event_tx.clone(),
        ));
        let worker = tokio::spawn(run_session_worker(SessionWorkerParams {
            tab_id: id,
            session,
            prompt_rx,
            queue_rx,
            dequeue_rx,
            setting_rx,
            cancel_rx,
            event_tx,
        }));
        Self {
            id,
            title: session_name
                .as_deref()
                .map(|name| tab_title(name, id))
                .unwrap_or_else(|| format!("Session {id}")),
            app,
            autocomplete_root,
            git_branch,
            session_reader,
            session_store,
            session_id: session_id_value,
            bash_control,
            queue_control,
            remote_session_id: None,
            prompt_tx,
            queue_tx,
            dequeue_tx,
            setting_tx,
            remote_interaction_tx: None,
            cancel_tx,
            worker: Some(worker),
            interaction_worker: Some(interaction_worker),
        }
    }

    fn new_remote(
        id: usize,
        connection: RemoteSessionConnection,
        client: RemoteServerClient,
        access: RemoteAccess,
        model_autocomplete_items: Vec<PromptAutocompleteItem>,
        keymap: keymap::KeymapCell,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Self {
        let session_id = connection.session_id().to_owned();
        let mut app = App::new(
            "Remote server",
            None,
            "server-configured model",
            String::new(),
            Some(session_id.clone()),
        );
        app.keymap = keymap;
        app.model_autocomplete_items = model_autocomplete_items;
        app.remote_access = Some(access);
        app.state = RunState::Connecting;
        app.status = "Loading remote session history…".to_owned();
        if !app.keymap.current().diagnostics().is_empty() {
            app.status = format!(
                "{} · Keybindings: {}",
                app.status,
                app.keymap.current().diagnostics().join(" · ")
            );
        }
        let (prompt_tx, prompt_rx) = mpsc::unbounded_channel::<TuiPrompt>();
        let (queue_tx, queue_rx) = mpsc::unbounded_channel::<QueuedInputRequest>();
        let (dequeue_tx, dequeue_rx) = mpsc::unbounded_channel::<()>();
        let (setting_tx, setting_rx) = mpsc::unbounded_channel::<SessionSettingRequest>();
        let _ = setting_tx.send(SessionSettingRequest::PromptCommands);
        let (remote_interaction_tx, remote_interaction_rx) =
            mpsc::unbounded_channel::<RemoteInteractionReply>();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(CancelCommand::Idle);
        let (writer, reader) = connection.into_parts();
        let worker = tokio::spawn(run_remote_session_worker(RemoteSessionWorkerParams {
            tab_id: id,
            session_id: session_id.clone(),
            client,
            writer,
            reader,
            prompt_rx,
            queue_rx,
            dequeue_rx,
            setting_rx,
            interaction_rx: remote_interaction_rx,
            cancel_rx,
            event_tx,
        }));
        Self {
            id,
            title: format!("Session {id}"),
            app,
            autocomplete_root: None,
            git_branch: None,
            session_reader: None,
            session_store: None,
            session_id: None,
            bash_control: BashControlHandle::default(),
            queue_control: None,
            remote_session_id: Some(session_id),
            prompt_tx,
            queue_tx,
            dequeue_tx,
            setting_tx,
            remote_interaction_tx: Some(remote_interaction_tx),
            cancel_tx,
            worker: Some(worker),
            interaction_worker: None,
        }
    }
}

fn send_image_auto_resize_request(
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    enabled: bool,
) -> bool {
    setting_tx
        .send(SessionSettingRequest::ImageAutoResize(enabled))
        .is_ok()
}

fn dispatch_worker_event(
    tabs: &mut [Tab],
    tab_id: usize,
    event: UiEvent,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let remote_session_id = tabs
        .iter()
        .find(|tab| tab.id == tab_id)
        .and_then(|tab| tab.remote_session_id.clone());
    let session_name_update = match &event {
        UiEvent::SessionNameInfo(name) => Some(name.clone()),
        UiEvent::SessionNameFinished {
            name, error: None, ..
        } => Some(name.clone()),
        _ => None,
    };
    let model_info = match &event {
        UiEvent::ModelInfo(model_info) => Some(model_info.clone()),
        UiEvent::ModelSwitchFinished {
            model_info: Some(model_info),
            ..
        } => Some(model_info.clone()),
        _ => None,
    };
    let thinking_selection = match &event {
        UiEvent::ThinkingInfo(selection) => Some(*selection),
        UiEvent::ThinkingLevelFinished {
            selection: Some(selection),
            ..
        } => Some(*selection),
        _ => None,
    };
    let agent_setting_completion = match &event {
        UiEvent::AgentSettingFinished {
            sync_id,
            setting,
            enabled,
            error,
            uncertain,
            ..
        } => Some(AgentSettingCompletion {
            sync_id: *sync_id,
            setting: *setting,
            enabled: *enabled,
            error: error.clone(),
            uncertain: *uncertain,
        }),
        _ => None,
    };
    let agent_settings_info = match &event {
        UiEvent::AgentSettingsInfo {
            auto_compaction_enabled,
            auto_retry_enabled,
            refresh_sync_id,
        } => Some((
            *auto_compaction_enabled,
            *auto_retry_enabled,
            *refresh_sync_id,
        )),
        _ => None,
    };
    let failed_agent_settings_refresh = match &event {
        UiEvent::AgentSettingsRefreshFailed { sync_id } => Some(*sync_id),
        _ => None,
    };

    let tree_navigation_finished =
        matches!(&event, UiEvent::TreeNavigationFinished { error: None, .. });
    if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == tab_id) {
        tab.app.handle_worker_event(event);
    }
    if tree_navigation_finished
        && let Some(tab) = tabs.iter_mut().find(|tab| tab.id == tab_id)
        && let (Some(store), Some(session_id)) = (tab.session_store.clone(), tab.session_id)
    {
        // The store parses the whole session file, so the re-read runs off the event
        // loop; the reply replaces the history the navigation invalidated.
        let id = tab.app.begin_transcript_refresh();
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                transcript_from_session(&store, session_id).map_err(|error| format!("{error:#}"))
            })
            .await;
            let result = match result {
                Ok(result) => result,
                Err(error) => Err(format!("transcript refresh task failed: {error}")),
            };
            let _ = event_tx.send((tab_id, UiEvent::TranscriptRefreshed { id, result }));
        });
    }

    if let Some(name) = session_name_update {
        for tab in tabs.iter_mut().filter(|tab| {
            tab.id == tab_id
                || remote_session_id
                    .as_deref()
                    .is_some_and(|session_id| tab.remote_session_id.as_deref() == Some(session_id))
        }) {
            tab.app.session_name = name.clone();
            if let Some(name) = name.as_deref() {
                tab.title = tab_title(name, tab.id);
            }
        }
    }

    if let (Some(session_id), Some(model_info)) = (remote_session_id.as_deref(), model_info) {
        for tab in tabs
            .iter_mut()
            .filter(|tab| tab.id != tab_id && tab.remote_session_id.as_deref() == Some(session_id))
        {
            tab.app.update_model_info(&model_info);
        }
    }
    if let (Some(session_id), Some(selection)) = (remote_session_id.as_deref(), thinking_selection)
    {
        for tab in tabs
            .iter_mut()
            .filter(|tab| tab.id != tab_id && tab.remote_session_id.as_deref() == Some(session_id))
        {
            tab.app.update_thinking_selection(selection);
        }
    }
    if let (
        Some(session_id),
        Some((auto_compaction_enabled, auto_retry_enabled, Some(refresh_sync_id))),
    ) = (remote_session_id.as_deref(), agent_settings_info)
    {
        for tab in tabs
            .iter_mut()
            .filter(|tab| tab.id != tab_id && tab.remote_session_id.as_deref() == Some(session_id))
        {
            tab.app.apply_agent_settings_info(
                auto_compaction_enabled,
                auto_retry_enabled,
                Some(refresh_sync_id),
            );
        }
    }
    if let (Some(session_id), Some(sync_id)) =
        (remote_session_id.as_deref(), failed_agent_settings_refresh)
    {
        for tab in tabs
            .iter_mut()
            .filter(|tab| tab.id != tab_id && tab.remote_session_id.as_deref() == Some(session_id))
        {
            tab.app.mark_agent_settings_refresh_failed(sync_id);
        }
    }
    if let (Some(session_id), Some(completion)) = (
        remote_session_id.as_deref(),
        agent_setting_completion.as_ref(),
    ) {
        for tab in tabs
            .iter_mut()
            .filter(|tab| tab.id != tab_id && tab.remote_session_id.as_deref() == Some(session_id))
        {
            let Some(mut pending) = tab.app.shared_agent_setting_pending else {
                continue;
            };
            if pending.sync_id != completion.sync_id {
                continue;
            }
            if completion.uncertain {
                pending.uncertain = true;
                tab.app.shared_agent_setting_pending = Some(pending);
                tab.app.status = format!(
                    "{} result uncertain · waiting for remote state refresh",
                    completion.setting.label()
                );
                let _ = tab
                    .setting_tx
                    .send(SessionSettingRequest::RefreshAgentSettings {
                        sync_id: completion.sync_id,
                    });
                continue;
            }
            tab.app.shared_agent_setting_pending = None;
            if let Some(enabled) = completion.enabled {
                tab.app.update_agent_setting(completion.setting, enabled);
                tab.app.status = format!(
                    "{} set to {} in shared remote session",
                    completion.setting.label(),
                    if enabled { "on" } else { "off" }
                );
            } else {
                tab.app.agent_setting_uncertain.remove(&completion.setting);
                tab.app.status = format!(
                    "{} change failed in shared remote session: {}",
                    completion.setting.label(),
                    sanitize_terminal_text(
                        completion
                            .error
                            .as_deref()
                            .unwrap_or("unknown session setting error")
                    )
                );
            }
        }
    }
    if let (Some(session_id), Some(completion)) = (
        remote_session_id.as_deref(),
        agent_setting_completion.as_ref(),
    ) && completion.uncertain
        && let Some(tab) = tabs
            .iter()
            .find(|tab| tab.id == tab_id && tab.remote_session_id.as_deref() == Some(session_id))
    {
        let _ = tab
            .setting_tx
            .send(SessionSettingRequest::RefreshAgentSettings {
                sync_id: completion.sync_id,
            });
    }
}

fn dispatch_worker_event_with_notification(
    tabs: &mut [Tab],
    tab_id: usize,
    event: UiEvent,
    background: bool,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let notification_outcome = match &event {
        UiEvent::PromptFinished { error, .. } => Some(if error.is_some() {
            TaskCompletionOutcome::Failed
        } else {
            TaskCompletionOutcome::Completed
        }),
        UiEvent::Interrupted => Some(TaskCompletionOutcome::Aborted),
        UiEvent::RemotePromptSucceeded => Some(TaskCompletionOutcome::Completed),
        UiEvent::RemotePromptFailed(_) => Some(TaskCompletionOutcome::Failed),
        UiEvent::RemoteTurnInterrupted => Some(TaskCompletionOutcome::Aborted),
        _ => None,
    };
    dispatch_worker_event(tabs, tab_id, event, event_tx);
    let Some(outcome) = notification_outcome else {
        return;
    };
    let Some(tab) = tabs.iter().find(|tab| tab.id == tab_id) else {
        return;
    };
    let Some(prompt) = tab.app.notification_prompt.as_deref() else {
        return;
    };
    let outcome = if matches!(outcome, TaskCompletionOutcome::Completed)
        && tab.app.notification_stop_reason.as_deref() == Some("aborted")
    {
        TaskCompletionOutcome::Aborted
    } else if matches!(outcome, TaskCompletionOutcome::Completed)
        && tab.app.notification_stop_reason.as_deref() == Some("length")
    {
        TaskCompletionOutcome::Incomplete
    } else if matches!(outcome, TaskCompletionOutcome::Completed)
        && (tab.app.notification_stop_reason.as_deref() == Some("error")
            || tab.app.notification_error.is_some())
    {
        TaskCompletionOutcome::Failed
    } else {
        outcome
    };
    let error = tab
        .app
        .notification_error
        .as_deref()
        .or_else(|| tab.app.program_outcome.error_message());
    vanora_core::notify_task_completion(
        tab.app.task_completion_notification_mode,
        background,
        Some(prompt),
        tab.app.notification_assistant_text.as_deref(),
        error,
        outcome,
        true,
    );
}

/// The requester's status while its stored session loads off the event loop.
const RESUME_LOADING_STATUS: &str = "Resuming session…";

/// Builds the tab a [`UiEvent::TabResumed`] loaded, or the message for the tab that asked.
fn resumed_tab(
    mode: &SessionMode,
    id: usize,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    loaded: ResumedSessionResult,
) -> std::result::Result<Tab, String> {
    loaded.and_then(|(session, transcript, prompts)| {
        mode.create_tab_from_resumed(id, session, transcript, prompts, event_tx.clone())
            .map_err(|error| format!("{error:#}"))
    })
}

/// Builds the tab a branch created off the event loop, or reports why it could not open.
#[allow(clippy::too_many_arguments)]
fn place_branched_tab(
    tabs: &mut Vec<Tab>,
    active_tab: &mut usize,
    next_tab_id: &mut usize,
    mode: &SessionMode,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    requester: usize,
    result: ResumedSessionResult,
    prompt: Option<String>,
) {
    match result {
        Ok((session, transcript, prompts)) => {
            match mode.create_tab_from_resumed(
                *next_tab_id,
                session,
                transcript,
                prompts,
                event_tx.clone(),
            ) {
                Ok(mut tab) => {
                    if let Some(prompt) = prompt {
                        tab.app.set_prompt(prompt);
                    }
                    tabs.push(tab);
                    *active_tab = tabs.len() - 1;
                    *next_tab_id += 1;
                }
                Err(error) => {
                    if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == requester) {
                        tab.app.status = format!("Could not open branch: {error:#}");
                    }
                }
            }
        }
        Err(error) => {
            if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == requester) {
                tab.app.status = format!("Could not open branch: {error}");
            }
        }
    }
}

/// Makes the one tab a resume built the active tab, or reports the failure on the tab that asked
/// for the resume and leaves the tab list alone.
fn place_resumed_tab(
    tabs: &mut Vec<Tab>,
    active_tab: &mut usize,
    next_tab_id: &mut usize,
    requester: usize,
    placed: std::result::Result<Tab, String>,
) {
    match placed {
        Ok(tab) => {
            if let Some(requesting_tab) = tabs
                .iter_mut()
                .find(|tab| tab.id == requester)
                .filter(|tab| tab.app.status == RESUME_LOADING_STATUS)
            {
                requesting_tab.app.status.clear();
            }
            tabs.push(tab);
            *active_tab = tabs.len() - 1;
            *next_tab_id += 1;
        }
        // Events name the tab by id, which is not its position once another tab has closed.
        Err(error) => {
            if let Some(requesting_tab) = tabs.iter_mut().find(|tab| tab.id == requester) {
                requesting_tab.app.status = format!("Could not resume session: {error}");
            }
        }
    }
}

fn reset_double_key_timers(app: &mut App) {
    app.last_ctrl_c = None;
    app.last_escape = None;
}

fn autocomplete_value_provider(value: &str) -> Option<&str> {
    value
        .split_once('/')
        .map(|(provider, _)| provider)
        .filter(|provider| !provider.is_empty())
}

fn merge_model_autocomplete_items(
    old_items: Vec<PromptAutocompleteItem>,
    provider: &str,
    refreshed: Vec<PromptAutocompleteItem>,
    current_model: Option<&str>,
) -> Vec<PromptAutocompleteItem> {
    let mut seen = HashSet::new();
    let mut refreshed = refreshed
        .into_iter()
        .filter(|item| autocomplete_value_provider(&item.value) == Some(provider))
        .filter(|item| seen.insert(item.value.clone()))
        .collect::<Vec<_>>();
    if let Some(current_model) = current_model
        && autocomplete_value_provider(current_model) == Some(provider)
        && !refreshed.iter().any(|item| item.value == current_model)
    {
        let current_item = old_items
            .iter()
            .find(|item| item.value == current_model)
            .cloned()
            .unwrap_or_else(|| {
                let model = current_model
                    .strip_prefix(&format!("{provider}/"))
                    .unwrap_or(current_model);
                prompt_model_autocomplete_item(provider, model, None)
            });
        refreshed.push(current_item);
    }
    let insert_at = old_items
        .iter()
        .position(|item| autocomplete_value_provider(&item.value) == Some(provider));
    let mut merged = old_items
        .into_iter()
        .filter(|item| autocomplete_value_provider(&item.value) != Some(provider))
        .collect::<Vec<_>>();
    let insert_at = insert_at.unwrap_or(merged.len()).min(merged.len());
    merged.splice(insert_at..insert_at, refreshed);
    merged
}

async fn refresh_model_catalog_items(provider: &str) -> ModelCatalogRefreshResult {
    // Core's default refresh options are network-enabled and non-forcing; the explicit
    // timeout keeps this interactive refresh bounded like the startup refresh.
    let timeout = Duration::from_millis(vanora_core::MODEL_CATALOG_REFRESH_TIMEOUT_MS);
    let completed =
        vanora_core::refresh_provider_model_catalog_with_timeout(provider, None, None, timeout)
            .await;
    if !completed {
        return Err(format!("timed out after {} ms", timeout.as_millis()));
    }
    let config = ModelConfig::load_default_shared().map_err(|error| format!("{error:#}"))?;
    let records = config
        .chat_models(provider)
        .map_err(|error| format!("{error:#}"))?;
    let mut seen = HashSet::new();
    Ok(records
        .into_iter()
        .filter_map(|record| {
            let item =
                prompt_model_autocomplete_item(&record.provider, &record.id, Some(&record.name));
            seen.insert(item.value.clone()).then_some(item)
        })
        .collect())
}

impl App {
    fn new(
        provider_label: impl AsRef<str>,
        api_label: Option<String>,
        model: impl AsRef<str>,
        prompt: String,
        _session_id: Option<String>,
    ) -> Self {
        let prompt = normalize_prompt_newlines(prompt);
        let mut transcript = Transcript::default();
        let keymap = keymap::KeymapCell::default();
        let tui_preferences = preferences::current();
        transcript.image_previews_enabled =
            tui_preferences.show_images && !tui_preferences.block_images;
        transcript.image_width_cells = tui_preferences.image_width_cells as u32;
        Self {
            provider_label: sanitize_single_line(provider_label.as_ref()),
            api_label,
            model_label: sanitize_terminal_text(model.as_ref()),
            session_name: None,
            session_name_pending: false,
            session_info_pending: false,
            sandbox_command_pending: false,
            model_switch_pending: false,
            model_switch_uncertain: false,
            needs_login: false,
            pending_login_model: None,
            thinking_selection: ThinkingSelection::Unspecified,
            thinking_switch_pending: false,
            thinking_switch_uncertain: false,
            auto_compaction_enabled: true,
            auto_retry_enabled: true,
            retry_status: None,
            agent_setting_pending: None,
            agent_setting_sync_id: None,
            agent_setting_sync_owner: None,
            shared_agent_setting_pending: None,
            agent_setting_uncertain: HashSet::new(),
            manual_compaction_pending: false,
            manual_compaction_uncertain: false,
            program_outcome: ProgramOutcome::Idle,
            task_completion_notification_mode: tui_preferences.task_completion_notification_mode,
            notification_prompt: None,
            notification_assistant_text: None,
            notification_stop_reason: None,
            notification_error: None,
            pending_queue_input: None,
            uncertain_queue_drafts: Vec::new(),
            queue_input_uncertain: false,
            keymap,
            show_thinking_blocks: !tui_preferences.hide_thinking_block,
            show_cache_miss_notices: tui_preferences.show_cache_miss_notices,
            last_dropped_reasoning: None,
            editor_padding_x: tui_preferences.editor_padding_x,
            output_pad: tui_preferences.output_pad,
            autocomplete_max_visible: tui_preferences.autocomplete_max_visible,
            quiet_startup: tui_preferences.quiet_startup,
            double_escape_action: tui_preferences.double_escape_action,
            tree_filter_mode: tui_preferences.tree_filter_mode,
            enable_skill_commands: tui_preferences.enable_skill_commands,
            show_images: tui_preferences.show_images,
            image_width_cells: tui_preferences.image_width_cells,
            auto_resize_images: tui_preferences.auto_resize_images,
            block_images: tui_preferences.block_images,
            show_hardware_cursor: tui_preferences.show_hardware_cursor,
            show_terminal_progress: tui_preferences.show_terminal_progress,
            scrollbar_mode: tui_preferences.fullscreen_scrollbar,
            copy_on_select: tui_preferences.fullscreen_copy_on_select,
            wheel_scroll_lines: tui_preferences.fullscreen_wheel_scroll_lines,
            wheel_accelerator: WheelScrollAccelerator::default(),
            startup_resources: Vec::new(),
            toggled_thinking_runs: HashSet::new(),
            summary_cards_expanded: false,
            toggled_summary_cards: HashSet::new(),
            cursor: prompt.graphemes(true).count(),
            prompt_vertical_column: None,
            prompt_undo: Vec::new(),
            prompt_redo: Vec::new(),
            prompt_pastes: BTreeMap::new(),
            prompt_paste_counter: 0,
            last_prompt_edit_was_word: false,
            prompt_kill_ring: KillRing::default(),
            last_prompt_action: PromptAction::Other,
            prompt_yank_byte_range: None,
            prompt_jump: None,
            last_ctrl_c: None,
            last_escape: None,
            flash: None,
            prompt_history: VecDeque::new(),
            prompt_history_index: None,
            prompt_history_draft: None,
            prompt_autocomplete_request: None,
            prompt_autocomplete_request_id: 0,
            prompt_autocomplete_task: None,
            prompt_autocomplete_menu: None,
            pending_paste_autocomplete: false,
            model_autocomplete_items: Vec::new(),
            thinking_autocomplete_items: Vec::new(),
            model_thinking_levels: BTreeMap::new(),
            prompt_resource_items: Vec::new(),
            current_model_value: None,
            default_model_value: None,
            last_assistant_text: None,
            last_routed_model: None,
            pending_images: Vec::new(),
            pending_image_source_bytes: 0,
            prompt,
            transcript,
            status: String::new(),
            last_cache_hit_rate: None,
            context_window: None,
            context_percent: None,
            session_usage: None,
            remote_queue_steering: Vec::new(),
            remote_queue_follow_up: Vec::new(),
            subscription_credential: false,
            anthropic_extra_usage_warning: true,
            anthropic_warning_shown: false,
            spinner_frame: 0,
            streaming_tool_calls: BTreeMap::new(),
            streaming_thinking: BTreeMap::new(),
            streaming_text_content: None,
            retry_stream_start_offset: None,
            assistant_markdown_open: false,
            state: RunState::Editing,
            goal_state: GoalState::default(),
            plan_active: false,
            permission_preset: None,
            todo_state: TodoState::default(),
            show_progress_details: false,
            show_todos: false,
            todos_scroll_from_bottom: 0,
            show_goal: false,
            goal_scroll_from_bottom: 0,
            expanded_tool_details: HashSet::new(),
            all_tool_details_expanded: false,
            tool_detail_focus: None,
            reveal_focused_tool_detail: false,
            show_streaming_tool_details: false,
            scroll_from_bottom: 0,
            transcript_frozen_scroll: None,
            transcript_rows: 10,
            transcript_selection: None,
            prompt_selection: None,
            transcript_autoscroll: None,
            transcript_last_click: None,
            search: None,
            search_pending_refresh: false,
            last_transcript_text: TranscriptText::default(),
            document_rows: 0,
            last_user_prompt_rows: Vec::new(),
            last_hyperlink_hits: Vec::new(),
            transcript_scrollbar_drag: false,
            transcript_scrollbar_grab: 0,
            transcript_scroll_activity: None,
            pointer: None,
            pending_interactions: VecDeque::new(),
            pending_remote_prompt: None,
            remote_turn_uncertain: false,
            interaction_input: String::new(),
            interaction_cursor: 0,
            interaction_vertical_column: None,
            interaction_choice: 0,
            remote_access: None,
            access_panel: None,
            model_picker: None,
            model_picker_scope: ModelScope::All,
            model_catalog_refresh: None,
            next_model_catalog_refresh_id: 1,
            model_catalog_refresh_sink: None,
            theme_picker: None,
            permission_preset_picker: None,
            thinking_picker: None,
            model_thinking_picker: None,
            login: None,
            im_setup: None,
            session_picker: None,
            session_picker_request_id: 0,
            settings_picker: None,
            warnings_picker: None,
            trust_picker: None,
            scoped_models: Vec::new(),
            scoped_model_options: Vec::new(),
            scoped_models_editor: None,
            scoped_models_query: LineEditor::default(),
            durable_panel: None,
            pending_resume_session: None,
            branch_picker: None,
            tree_label_edit: None,
            tree_navigation_confirm: false,
            transcript_refresh_id: 0,
            pending_branch: None,
            rename_prefill: false,
            reload_status_pending: None,
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            preferred_transport: PreferredTransport::Auto,
            install_telemetry: true,
            http_idle_timeout_ms: DEFAULT_HTTP_IDLE_TIMEOUT_MS,
            queue_modes_initialized: false,
            workspace_root: None,
            bash_running: false,
            live_bash: None,
        }
    }

    fn model_catalog_refresh_provider(&self) -> Option<String> {
        self.current_model_value
            .as_deref()
            .and_then(autocomplete_value_provider)
            .or_else(|| {
                self.model_autocomplete_items
                    .first()
                    .and_then(|item| autocomplete_value_provider(&item.value))
            })
            .map(str::to_owned)
    }

    fn begin_model_catalog_refresh(&mut self) -> Option<ModelCatalogRefreshRequest> {
        if self.remote_access.is_some() {
            return None;
        }
        let provider = self.model_catalog_refresh_provider()?;
        if let Some(existing) = self.model_catalog_refresh.as_ref()
            && existing.provider == provider
        {
            self.status = "Refreshing model catalogs…".to_owned();
            return None;
        }
        let request = ModelCatalogRefreshRequest {
            request_id: self.next_model_catalog_refresh_id,
            provider,
        };
        self.next_model_catalog_refresh_id =
            self.next_model_catalog_refresh_id.wrapping_add(1).max(1);
        self.model_catalog_refresh = Some(request.clone());
        self.status = "Refreshing model catalogs…".to_owned();
        Some(request)
    }

    fn spawn_model_catalog_refresh(&mut self) {
        let Some(sink) = self.model_catalog_refresh_sink.clone() else {
            return;
        };
        let Some(request) = self.begin_model_catalog_refresh() else {
            return;
        };
        tokio::spawn(async move {
            let result = refresh_model_catalog_items(&request.provider).await;
            let _ = sink.event_tx.send((
                sink.tab_id,
                UiEvent::ModelCatalogRefreshed {
                    request_id: request.request_id,
                    provider: request.provider,
                    result,
                },
            ));
        });
    }

    fn cancel_model_catalog_refresh(&mut self) {
        self.model_catalog_refresh = None;
    }

    fn selected_model_picker_value(&self) -> Option<String> {
        let picker = self.model_picker.as_ref()?;
        picker
            .filtered_item(picker.selected)
            .map(|item| item.value.clone())
    }

    fn apply_model_catalog_refresh(
        &mut self,
        request_id: u64,
        provider: &str,
        result: ModelCatalogRefreshResult,
    ) {
        let matches = self.model_catalog_refresh.as_ref().is_some_and(|request| {
            request.request_id == request_id && request.provider == provider
        });
        if !matches {
            return;
        }
        self.model_catalog_refresh = None;
        if self.model_picker.is_none()
            || self.model_catalog_refresh_provider().as_deref() != Some(provider)
        {
            return;
        }
        match result {
            Ok(items) => {
                // The refresh lands while the picker may be open: keep the row the user is on by
                // its value, and keep the index (clamped) when the catalog dropped that model.
                let selected = self.selected_model_picker_value();
                let old_index = self
                    .model_picker
                    .as_ref()
                    .map_or(0, |picker| picker.selected);
                let old_items = std::mem::take(&mut self.model_autocomplete_items);
                self.model_autocomplete_items = merge_model_autocomplete_items(
                    old_items,
                    provider,
                    items,
                    self.current_model_value.as_deref(),
                );
                let picker_items = self.model_autocomplete_items.clone();
                if let Some(picker) = self.model_picker.as_mut() {
                    picker.items = picker_items;
                    picker.refilter(
                        self.model_picker_scope,
                        &self.scoped_models,
                        self.current_model_value.as_deref(),
                        self.default_model_value.as_deref(),
                    );
                    picker.selected = selected
                        .as_deref()
                        .and_then(|value| picker.filtered_position(value))
                        .unwrap_or_else(|| old_index.min(picker.filtered.len().saturating_sub(1)));
                }
                self.status = "Model catalog refreshed".to_owned();
            }
            Err(error) => {
                self.status = format!(
                    "{MODEL_CATALOG_REFRESH_FAILED}: {}",
                    sanitize_terminal_text(&error)
                );
            }
        }
    }

    fn is_view_only(&self) -> bool {
        self.remote_access
            .as_ref()
            .is_some_and(RemoteAccess::is_view_only)
    }

    fn sync_image_preview_settings(&mut self) {
        let enabled = self.show_images && !self.block_images;
        if !enabled && self.transcript.image_previews_enabled {
            self.transcript.clear_image_previews();
        }
        self.transcript.image_previews_enabled = enabled;
        self.transcript.image_width_cells = self.image_width_cells as u32;
    }

    /// Whether a modal overlay owns the transcript rows, so mouse drag selection stays off.
    fn transcript_overlay_blocks_selection(&self) -> bool {
        self.login.is_some()
            || self.im_setup.is_some()
            || self.model_picker.is_some()
            || self.theme_picker.is_some()
            || self.permission_preset_picker.is_some()
            || self.thinking_picker.is_some()
            || self.model_thinking_picker.is_some()
            || self.session_picker.is_some()
            || self.settings_picker.is_some()
            || self.warnings_picker.is_some()
            || self.trust_picker.is_some()
            || self.scoped_models_editor.is_some()
            || self.branch_picker.is_some()
    }

    /// Put a tab whose session runs on the signed-out placeholder model into the signed-out
    /// state. With a model an earlier login in this TUI selected, the main loop switches the tab
    /// to it; otherwise the login panel opens so the first thing on screen is a way to sign in.
    fn enter_signed_out(&mut self, login_model: Option<String>) {
        self.needs_login = true;
        self.model_label = SIGNED_OUT_MODEL_LABEL.to_owned();
        self.current_model_value = None;
        self.thinking_autocomplete_items = prompt_model_thinking_items(false, None);
        self.status = SIGNED_OUT_STATUS.to_owned();
        match login_model {
            Some(model) => self.pending_login_model = Some(model),
            None => login::open(self),
        }
    }

    fn update_model_info(&mut self, model_info: &serde_json::Value) {
        // The placeholder model is not a model the user can chat with, so the footer, the model
        // picker and the thinking levels keep the signed-out state until a real switch lands.
        if self.needs_login {
            return;
        }
        let provider = model_info
            .get("provider")
            .and_then(serde_json::Value::as_str);
        let model = model_info.get("id").and_then(serde_json::Value::as_str);
        let thinking_level_map = model_info.get("thinkingLevelMap").and_then(|value| {
            serde_json::from_value::<BTreeMap<String, Option<String>>>(value.clone()).ok()
        });
        self.thinking_autocomplete_items = prompt_model_thinking_items(
            model_info
                .get("reasoning")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            thinking_level_map.as_ref(),
        );
        if let (Some(provider), Some(model)) = (provider, model) {
            self.current_model_value = Some(format!("{provider}/{model}"));
            let name = model_info.get("name").and_then(serde_json::Value::as_str);
            let item = prompt_model_autocomplete_item(provider, model, name);
            if !self
                .model_autocomplete_items
                .iter()
                .any(|candidate| candidate.value == item.value)
            {
                self.model_autocomplete_items.push(item);
            }
            // The new current model leads the empty-query rows and carries the `✓`, so an open
            // picker rebuilds its filtered list without waiting for a keystroke.
            let selected = self.selected_model_picker_value();
            if let Some(picker) = self.model_picker.as_mut() {
                picker.refilter(
                    self.model_picker_scope,
                    &self.scoped_models,
                    self.current_model_value.as_deref(),
                    self.default_model_value.as_deref(),
                );
                if let Some(position) = selected
                    .as_deref()
                    .and_then(|value| picker.filtered_position(value))
                {
                    picker.selected = position;
                }
            }
        }
        if self.remote_access.is_none()
            && let Some(provider) = provider
        {
            self.provider_label = sanitize_single_line(provider);
        }
        if let Some(model) = model {
            let model_label = if self.remote_access.is_some() {
                match provider {
                    Some(provider) => format!("{provider}/{model}"),
                    None => model.to_owned(),
                }
            } else {
                model.to_owned()
            };
            self.model_label = sanitize_terminal_text(&model_label);
        }
        self.api_label = model_info
            .get("api")
            .and_then(serde_json::Value::as_str)
            .map(sanitize_single_line);
        self.subscription_credential = model_info
            .get("credentialType")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|kind| kind == "oauth");
        if provider == Some("anthropic")
            && self.subscription_credential
            && self.anthropic_extra_usage_warning
            && !self.anthropic_warning_shown
        {
            self.anthropic_warning_shown = true;
            self.transcript.push_str(&format!(
                "\n[warning] {ANTHROPIC_SUBSCRIPTION_AUTH_WARNING}\n"
            ));
            self.follow_stream_output();
        }
        self.context_window = model_info
            .get("contextWindow")
            .and_then(serde_json::Value::as_u64);
    }

    fn update_thinking_selection(&mut self, selection: ThinkingSelection) {
        self.thinking_selection = selection;
        self.thinking_switch_uncertain = false;
    }

    fn update_agent_settings(&mut self, auto_compaction_enabled: bool, auto_retry_enabled: bool) {
        self.auto_compaction_enabled = auto_compaction_enabled;
        self.auto_retry_enabled = auto_retry_enabled;
    }

    fn apply_agent_settings_info(
        &mut self,
        auto_compaction_enabled: bool,
        auto_retry_enabled: bool,
        refresh_sync_id: Option<u64>,
    ) {
        if let Some(sync_id) = refresh_sync_id {
            let matches_pending_sync = self.agent_setting_pending.is_some_and(|setting| {
                self.agent_setting_sync_id == Some(sync_id)
                    && self.agent_setting_uncertain.contains(&setting)
            }) || self
                .shared_agent_setting_pending
                .is_some_and(|pending| pending.uncertain && pending.sync_id == sync_id);
            if !matches_pending_sync {
                return;
            }
        }
        let reconciles_pending_setting = refresh_sync_id.is_some_and(|sync_id| {
            self.agent_setting_pending.is_some_and(|setting| {
                self.agent_setting_sync_id == Some(sync_id)
                    && self.agent_setting_uncertain.contains(&setting)
            })
        });
        let reconciles_shared_setting = refresh_sync_id.is_some_and(|sync_id| {
            self.shared_agent_setting_pending
                .is_some_and(|pending| pending.uncertain && pending.sync_id == sync_id)
        });
        self.update_agent_settings(auto_compaction_enabled, auto_retry_enabled);
        if reconciles_pending_setting {
            if let Some(setting) = self.agent_setting_pending {
                self.agent_setting_uncertain.remove(&setting);
            }
            self.agent_setting_pending = None;
            self.agent_setting_sync_id = None;
            self.agent_setting_sync_owner = None;
        }
        if reconciles_shared_setting {
            self.shared_agent_setting_pending = None;
        }
        if reconciles_pending_setting || reconciles_shared_setting {
            self.status = format!(
                "Remote settings refreshed · automatic compaction {} · automatic retry {}",
                if auto_compaction_enabled { "on" } else { "off" },
                if auto_retry_enabled { "on" } else { "off" }
            );
        }
    }

    fn mark_agent_settings_refresh_failed(&mut self, sync_id: u64) {
        let matches_pending_sync = self.agent_setting_pending.is_some_and(|setting| {
            self.agent_setting_sync_id == Some(sync_id)
                && self.agent_setting_uncertain.contains(&setting)
        }) || self
            .shared_agent_setting_pending
            .is_some_and(|pending| pending.uncertain && pending.sync_id == sync_id);
        if matches_pending_sync {
            self.status = "Remote settings refresh failed · reconnect to reconcile".to_owned();
        }
    }

    fn update_agent_setting(&mut self, setting: AutoAgentSetting, enabled: bool) {
        match setting {
            AutoAgentSetting::Compaction => self.auto_compaction_enabled = enabled,
            AutoAgentSetting::Retry => self.auto_retry_enabled = enabled,
        }
        self.agent_setting_uncertain.remove(&setting);
    }

    fn has_pending_session_operation(&self) -> bool {
        self.session_name_pending
            || self.model_switch_pending
            || self.thinking_switch_pending
            || self.agent_setting_pending.is_some()
            || self.manual_compaction_pending
    }

    /// What the terminal reports for this tab: a dialog that waits for the user
    /// wins, then an active run or compaction, then the last run's outcome.
    /// A connecting tab has no run yet, so it reports that outcome, and an
    /// unavailable session reports an error. Prompts and assistant output are
    /// never reported.
    fn program_status(&self) -> ProgramStatus {
        if let Some(request) = self.current_interaction() {
            return match request.kind() {
                InteractionKind::Permission { tool_name, .. } => ProgramStatus::blocked(
                    BlockedKind::Permission,
                    Some(&format!("Permission required: {tool_name}")),
                ),
                InteractionKind::Question { question, .. } => {
                    ProgramStatus::blocked(BlockedKind::Question, Some(question))
                }
                InteractionKind::PlanApproval { .. } => ProgramStatus::blocked(
                    BlockedKind::Permission,
                    Some("Approve the proposed plan"),
                ),
            };
        }
        if self.manual_compaction_pending {
            return ProgramStatus::working(Some("Compacting context"));
        }
        if matches!(
            self.state,
            RunState::Running
                | RunState::AwaitingInteraction
                | RunState::Cancelling
                | RunState::Uncertain
        ) {
            return ProgramStatus::working(self.session_name.as_deref());
        }
        if self.state == RunState::Unavailable {
            return ProgramStatus::error(self.program_outcome.error_message());
        }
        self.program_outcome.status(self.session_name.as_deref())
    }

    /// Whether a run or a manual compaction is in progress, which is when the
    /// terminal's progress indicator stays active.
    fn terminal_progress_active(&self) -> bool {
        self.manual_compaction_pending || self.state == RunState::Running
    }

    fn pending_remote_agent_setting(&self) -> Option<SharedAgentSettingPending> {
        self.shared_agent_setting_pending.or_else(|| {
            let setting = self.agent_setting_pending?;
            Some(SharedAgentSettingPending {
                sync_id: self.agent_setting_sync_id?,
                setting,
                owner_tab_id: self.agent_setting_sync_owner?,
                uncertain: self.agent_setting_uncertain.contains(&setting),
            })
        })
    }

    fn with_uncertain_session_status(&self, mut status: String) -> String {
        if self.model_switch_uncertain {
            status.push_str(" · last model switch result is uncertain");
        }
        if self.thinking_switch_uncertain {
            status.push_str(" · last thinking level change is uncertain");
        }
        for setting in &self.agent_setting_uncertain {
            status.push_str(&format!(" · last {} change is uncertain", setting.label()));
        }
        if self.manual_compaction_uncertain {
            status.push_str(" · last manual compaction result is uncertain");
        }
        if self.queue_input_uncertain {
            status.push_str(" · last queued input result is uncertain");
        }
        status
    }

    fn reset_prompt_action(&mut self) {
        self.last_prompt_action = PromptAction::Other;
        self.prompt_yank_byte_range = None;
    }

    fn set_prompt(&mut self, prompt: String) {
        self.rename_prefill = false;
        self.cancel_prompt_autocomplete();
        self.prompt_pastes.clear();
        self.prompt_paste_counter = 0;
        self.prompt = normalize_prompt_newlines(prompt);
        self.cursor = self.prompt.graphemes(true).count();
        self.prompt_vertical_column = None;
        self.prompt_undo.clear();
        self.prompt_redo.clear();
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.exit_prompt_history_browsing();
    }

    fn push_prompt_snapshot(
        stack: &mut Vec<PromptSnapshot>,
        prompt: &str,
        cursor: usize,
        prompt_pastes: &BTreeMap<u64, Arc<str>>,
        prompt_paste_counter: u64,
    ) {
        if stack.len() == MAX_PROMPT_UNDO_STEPS {
            stack.remove(0);
        }
        stack.push(PromptSnapshot {
            prompt: prompt.to_owned(),
            cursor,
            prompt_pastes: prompt_pastes.clone(),
            prompt_paste_counter,
        });
    }

    fn clear_prompt_text(&mut self) {
        self.cancel_prompt_autocomplete();
        self.prompt.clear();
        self.cursor = 0;
        self.prompt_pastes.clear();
        self.prompt_paste_counter = 0;
        self.prompt_jump = None;
        self.exit_prompt_history_browsing();
    }

    /// Pi clears the prompt editor on Ctrl+C. Text and pastes stay undoable;
    /// pending image attachments are part of the draft and are dropped too.
    fn clear_prompt_draft(&mut self) -> bool {
        self.rename_prefill = false;
        let had_text = !self.prompt.is_empty() || !self.prompt_pastes.is_empty();
        let had_draft = had_text || !self.pending_images.is_empty();
        if had_text {
            self.record_prompt_atomic_edit();
        }
        self.prompt_redo.clear();
        self.cancel_prompt_autocomplete();
        self.prompt.clear();
        self.cursor = 0;
        self.prompt_pastes.clear();
        self.prompt_paste_counter = 0;
        self.prompt_jump = None;
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.exit_prompt_history_browsing();
        self.pending_images.clear();
        self.pending_image_source_bytes = 0;
        had_draft
    }

    fn expanded_prompt(&self) -> String {
        let mut expanded = self.prompt.clone();
        for (id, contents) in &self.prompt_pastes {
            expanded = replace_paste_marker_id(&expanded, *id, contents);
        }
        expanded
    }

    fn prompt_matches(&self, value: &str) -> bool {
        self.expanded_prompt().trim() == value.trim()
    }

    fn prompt_cursor_byte(&self) -> usize {
        self.prompt
            .grapheme_indices(true)
            .nth(self.cursor)
            .map_or(self.prompt.len(), |(byte, _)| byte)
    }

    fn prompt_cursor_at_byte(&self, byte: usize) -> usize {
        self.prompt[..byte].graphemes(true).count()
    }

    fn snap_prompt_cursor_to_paste_marker(&self, cursor: usize, direction: i8) -> usize {
        let cursor = cursor.min(self.prompt.graphemes(true).count());
        let byte = self
            .prompt
            .grapheme_indices(true)
            .nth(cursor)
            .map_or(self.prompt.len(), |(byte, _)| byte);
        for marker in prompt_paste_marker_spans(&self.prompt, &self.prompt_pastes) {
            if marker.byte_start < byte && byte < marker.byte_end {
                return self.prompt_cursor_at_byte(if direction < 0 {
                    marker.byte_start
                } else {
                    marker.byte_end
                });
            }
        }
        cursor
    }

    fn record_prompt_atomic_edit(&mut self) {
        Self::push_prompt_snapshot(
            &mut self.prompt_undo,
            &self.prompt,
            self.cursor,
            &self.prompt_pastes,
            self.prompt_paste_counter,
        );
        self.prompt_redo.clear();
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.prompt_vertical_column = None;
    }

    fn cancel_prompt_autocomplete(&mut self) {
        self.prompt_autocomplete_request_id =
            self.prompt_autocomplete_request_id.wrapping_add(1).max(1);
        if let Some(task) = self.prompt_autocomplete_task.take() {
            task.abort();
        }
        self.prompt_autocomplete_request = None;
        self.prompt_autocomplete_menu = None;
    }

    fn record_prompt_character_edit(&mut self, ch: char) {
        if ch == '\n' || ch.is_whitespace() || !self.last_prompt_edit_was_word {
            Self::push_prompt_snapshot(
                &mut self.prompt_undo,
                &self.prompt,
                self.cursor,
                &self.prompt_pastes,
                self.prompt_paste_counter,
            );
        }
        self.prompt_redo.clear();
        self.last_prompt_edit_was_word = ch != '\n';
        self.reset_prompt_action();
        self.prompt_vertical_column = None;
    }

    fn undo_prompt(&mut self) {
        let Some(snapshot) = self.prompt_undo.pop() else {
            return;
        };
        self.exit_prompt_history_browsing();
        Self::push_prompt_snapshot(
            &mut self.prompt_redo,
            &self.prompt,
            self.cursor,
            &self.prompt_pastes,
            self.prompt_paste_counter,
        );
        self.prompt = snapshot.prompt;
        self.cursor = snapshot.cursor.min(self.prompt.graphemes(true).count());
        self.prompt_pastes = snapshot.prompt_pastes;
        self.prompt_paste_counter = snapshot.prompt_paste_counter;
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    fn redo_prompt(&mut self) {
        let Some(snapshot) = self.prompt_redo.pop() else {
            return;
        };
        self.exit_prompt_history_browsing();
        Self::push_prompt_snapshot(
            &mut self.prompt_undo,
            &self.prompt,
            self.cursor,
            &self.prompt_pastes,
            self.prompt_paste_counter,
        );
        self.prompt = snapshot.prompt;
        self.cursor = snapshot.cursor.min(self.prompt.graphemes(true).count());
        self.prompt_pastes = snapshot.prompt_pastes;
        self.prompt_paste_counter = snapshot.prompt_paste_counter;
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    fn reset_prompt_undo_after_submit(&mut self) {
        self.prompt_undo.clear();
        self.prompt_redo.clear();
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.prompt_vertical_column = None;
    }

    fn completed_status() -> String {
        "Completed · enter another prompt".to_owned()
    }

    fn start_retry_status(&mut self, attempt: u32, max_attempts: u32, delay_ms: u64) {
        let remaining_secs = delay_ms.div_ceil(1000);
        self.retry_status = Some(RetryStatus {
            attempt,
            max_attempts,
            deadline: Instant::now() + Duration::from_millis(delay_ms),
            remaining_secs,
        });
        self.status = retry_status_text(attempt, max_attempts, remaining_secs);
    }

    /// Refreshes the retry countdown once the remaining whole seconds change.
    ///
    /// Returns whether the status row changed, so the event loop can paint it. A
    /// countdown that reached zero is dropped here; the next agent event owns the
    /// status row from then on.
    fn refresh_retry_status(&mut self, now: Instant) -> bool {
        let Some(retry) = self.retry_status else {
            return false;
        };
        let remaining = retry.deadline.saturating_duration_since(now);
        let remaining_secs = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
        if remaining_secs == 0 {
            self.retry_status = None;
            self.status = format!("Retrying ({}/{})…", retry.attempt, retry.max_attempts);
            return true;
        }
        if remaining_secs == retry.remaining_secs {
            return false;
        }
        self.retry_status = Some(RetryStatus {
            remaining_secs,
            ..retry
        });
        self.status = retry_status_text(retry.attempt, retry.max_attempts, remaining_secs);
        true
    }

    fn clear_retry_status(&mut self) {
        self.retry_status = None;
    }

    /// Shows Pi's withheld-reasoning notice when this reply lost more than the previous one.
    fn update_dropped_reasoning(&mut self, message: &Value) {
        let dropped = dropped_reasoning_from_message(message);
        let is_new_loss = dropped.as_ref().is_some_and(|dropped| {
            self.last_dropped_reasoning.as_ref().is_none_or(|previous| {
                previous.diagnostic != dropped.diagnostic || dropped.count > previous.count
            })
        });
        if is_new_loss
            && self.show_cache_miss_notices
            && let Some(dropped) = dropped.as_ref()
        {
            self.finish_assistant_markdown();
            self.transcript.push_str("\n");
            self.transcript
                .push_theme_style("warning", None, &dropped_reasoning_notice(dropped));
            self.transcript.push_str("\n");
            self.follow_stream_output();
        }
        self.last_dropped_reasoning = dropped;
    }

    #[allow(unreachable_patterns)]
    fn handle_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::AgentStart => {
                self.clear_retry_status();
                self.streaming_tool_calls.clear();
                self.retry_stream_start_offset = None;
                self.notification_assistant_text = None;
                self.notification_stop_reason = None;
                self.notification_error = None;
                self.finish_streaming_thinking();
                self.finish_assistant_markdown();
                self.state = if self.remote_turn_uncertain {
                    RunState::Uncertain
                } else {
                    RunState::Running
                };
                self.status = if self.remote_turn_uncertain {
                    "Turn state uncertain · Ctrl+C to abort/recover".to_owned()
                } else {
                    "Starting agent…".to_owned()
                };
            }
            AgentEvent::MessageStart { message } => {
                if message.get("role").and_then(Value::as_str) == Some("assistant") {
                    self.retry_stream_start_offset = Some(self.transcript.text.len());
                }
            }
            AgentEvent::MessageEnd { message } => {
                let is_assistant = message.get("role").and_then(Value::as_str) == Some("assistant");
                if is_assistant {
                    let text = message
                        .get("content")
                        .and_then(Value::as_array)
                        .map(|content| {
                            content
                                .iter()
                                .filter(|block| {
                                    block.get("type").and_then(Value::as_str) == Some("text")
                                })
                                .filter_map(|block| block.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default();
                    if !text.trim().is_empty() {
                        self.last_assistant_text = Some(text);
                        self.notification_assistant_text = self.last_assistant_text.clone();
                    }
                    let selected_model = message.get("model").and_then(Value::as_str);
                    self.last_routed_model = message
                        .get("responseModel")
                        .and_then(Value::as_str)
                        .filter(|routed| !routed.is_empty() && selected_model != Some(*routed))
                        .map(sanitize_single_line);
                    if message
                        .get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|content| {
                            content.iter().any(|block| {
                                block.get("type").and_then(Value::as_str) == Some("image")
                            })
                        })
                    {
                        self.finish_assistant_markdown();
                    }
                }
                self.transcript.record_message_images(&message);
                self.transcript.record_tool_result_message_images(&message);
                if is_assistant {
                    self.update_dropped_reasoning(&message);
                }
            }
            AgentEvent::Warning { message } => {
                self.transcript.push_str(&format!(
                    "\n[warning] {}\n",
                    sanitize_terminal_text(&message)
                ));
                self.follow_stream_output();
            }
            AgentEvent::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                ..
            } => {
                if let Some(start_offset) = self.retry_stream_start_offset.take() {
                    self.transcript.truncate_text(start_offset);
                    self.streaming_text_content = None;
                    self.streaming_thinking.clear();
                    self.streaming_tool_calls.clear();
                    self.assistant_markdown_open = false;
                }
                self.start_retry_status(attempt, max_attempts, delay_ms);
                self.follow_stream_output();
            }
            AgentEvent::AutoRetryEnd {
                success,
                final_error,
                ..
            } => {
                self.clear_retry_status();
                self.retry_stream_start_offset = None;
                self.status = if success {
                    "Provider request recovered".to_owned()
                } else {
                    final_error
                        .map(|error| format!("Retry failed: {}", sanitize_terminal_text(&error)))
                        .unwrap_or_else(|| "Retry failed".to_owned())
                };
            }
            AgentEvent::TurnStart { turn } => self.status = format!("Turn {turn} · working…"),
            AgentEvent::TextDelta { text } => {
                self.finish_streaming_thinking();
                self.append_streaming_text(&text);
                self.follow_stream_output();
            }
            AgentEvent::AssistantStream { event } => {
                self.handle_assistant_stream_event(event);
            }
            AgentEvent::ToolCallStart {
                id, name, input, ..
            } => {
                self.streaming_tool_calls
                    .retain(|_, pending| pending.id != id);
                self.finish_assistant_markdown();
                self.transcript.record_tool_start(id, name.clone(), input);
                self.status = format!("Running tool: {}", sanitize_terminal_text(&name));
                self.follow_stream_output();
            }
            AgentEvent::ToolCallOutput {
                id,
                delta,
                truncated,
            } => {
                if self.transcript.record_tool_output(&id, &delta, truncated) {
                    self.follow_stream_output();
                }
            }
            AgentEvent::ToolCallPreview { id, details } => {
                if self.transcript.record_tool_preview(&id, details) {
                    self.follow_stream_output();
                }
            }
            AgentEvent::ToolCallEnd {
                id,
                name,
                content,
                is_error,
                duration_ms,
                details,
                ..
            } => {
                self.streaming_tool_calls
                    .retain(|_, pending| pending.id != id);
                if !self.transcript.record_tool_end(
                    &id,
                    content.clone(),
                    is_error,
                    duration_ms,
                    details,
                ) {
                    let label = if is_error {
                        "tool error"
                    } else {
                        "tool result"
                    };
                    let duration = duration_ms
                        .map(|duration| format!(" · {duration} ms"))
                        .unwrap_or_default();
                    self.transcript.push_str(&format!(
                        "\n[{label}: {}{duration}]\n{}\n",
                        sanitize_terminal_text(&name),
                        sanitize_terminal_text(&content)
                    ));
                }
                self.status = if is_error {
                    format!("Tool failed: {}", sanitize_terminal_text(&name))
                } else {
                    format!("Tool completed: {}", sanitize_terminal_text(&name))
                };
                self.follow_stream_output();
            }
            AgentEvent::GoalTodoStateChanged { goal, todos } => {
                self.goal_state = goal;
                self.todo_state = todos;
            }
            AgentEvent::TurnEnd {
                turn,
                tool_calls,
                usage,
                stop_reason,
                error_message,
                ..
            } => {
                self.notification_stop_reason = stop_reason.clone();
                self.notification_error = error_message.clone();
                self.streaming_tool_calls.clear();
                self.finish_streaming_thinking();
                self.finish_assistant_markdown();
                self.last_cache_hit_rate = usage.as_ref().and_then(|usage| {
                    let prompt_tokens =
                        usage.input_tokens + usage.cache_read_tokens + usage.cache_write_tokens;
                    (prompt_tokens > 0)
                        .then(|| usage.cache_read_tokens as f64 / prompt_tokens as f64 * 100.0)
                });
                if let Some(message) = error_message {
                    let label = if stop_reason.as_deref() == Some("aborted") {
                        "request aborted"
                    } else {
                        "provider error"
                    };
                    self.transcript.push_str(&format!(
                        "\n[{label}] {}\n",
                        sanitize_terminal_text(&message)
                    ));
                    self.status = format!("Turn {turn} failed");
                    self.follow_stream_output();
                } else {
                    let status = if tool_calls == 0 {
                        format!("Turn {turn} complete")
                    } else {
                        format!("Turn {turn} complete · {tool_calls} tool call(s)")
                    };
                    self.status = status;
                }
            }
            AgentEvent::AgentError { message } => {
                self.notification_error = Some(message);
                self.streaming_tool_calls.clear();
                self.finish_streaming_thinking();
                self.finish_assistant_markdown();
            }
            AgentEvent::AgentEnd => {
                self.streaming_tool_calls.clear();
                self.finish_streaming_thinking();
                self.finish_assistant_markdown();
                if !self.transcript.ends_with('\n') {
                    self.transcript.push('\n');
                }
                if !self.status.starts_with("Turn ") || !self.status.ends_with(" failed") {
                    self.status = "Agent pass ended".to_owned();
                }
            }
            AgentEvent::AgentCancelled => {
                self.clear_retry_status();
                self.streaming_tool_calls.clear();
                self.finish_streaming_thinking();
                self.finish_assistant_markdown();
                self.transcript.push_str("\n[interrupted]\n");
                self.status = "Interrupted · finishing current turn…".to_owned();
                self.follow_stream_output();
            }
            // Keep this frontend source-compatible as the headless core adds
            // richer structured lifecycle, usage, and reasoning events.
            _ => {}
        }
    }

    fn handle_assistant_stream_event(&mut self, event: AssistantStreamEvent) {
        match event {
            AssistantStreamEvent::Start => {
                self.streaming_tool_calls.clear();
                self.finish_streaming_thinking();
                self.finish_assistant_markdown();
            }
            AssistantStreamEvent::ThinkingStart { content_index } => {
                self.finish_assistant_markdown();
                self.start_streaming_thinking(content_index);
            }
            AssistantStreamEvent::ThinkingDelta {
                content_index,
                delta,
            } => {
                self.append_streaming_thinking(content_index, &delta);
            }
            AssistantStreamEvent::ThinkingEnd {
                content_index,
                content,
            } => {
                self.end_streaming_thinking(content_index, Some(&content));
            }
            AssistantStreamEvent::TextStart { content_index } => {
                self.finish_streaming_thinking();
                self.start_streaming_text_content(content_index);
            }
            AssistantStreamEvent::TextEnd {
                content_index,
                content,
            } => self.finish_streaming_text_content(content_index, &content),
            AssistantStreamEvent::ToolCallStart {
                content_index,
                id,
                name,
                arguments,
            } => {
                self.finish_streaming_thinking();
                self.finish_assistant_markdown();
                self.status = format!("Preparing tool: {}", sanitize_single_line(&name));
                self.streaming_tool_calls.insert(
                    content_index,
                    StreamingToolCall {
                        id,
                        name,
                        arguments,
                    },
                );
            }
            AssistantStreamEvent::ToolCallDelta {
                content_index,
                delta,
            } => {
                if let Some(call) = self.streaming_tool_calls.get_mut(&content_index) {
                    call.arguments.push_str(&delta);
                }
            }
            AssistantStreamEvent::ToolCallEnd {
                content_index,
                id,
                name,
                arguments,
                ..
            } => {
                if let Some(call) = self.streaming_tool_calls.get_mut(&content_index) {
                    call.id = id;
                    call.name = name;
                    call.arguments =
                        serde_json::to_string(&arguments).unwrap_or_else(|_| "{}".to_owned());
                }
            }
            AssistantStreamEvent::Error { .. } => {
                self.streaming_tool_calls.clear();
                self.finish_streaming_thinking();
                self.finish_assistant_markdown();
            }
            _ => {}
        }
        self.follow_stream_output();
    }

    fn start_streaming_thinking(&mut self, content_index: usize) {
        self.streaming_thinking.entry(content_index).or_default();
    }

    fn start_assistant_markdown(&mut self) {
        if !self.assistant_markdown_open {
            self.transcript.begin_markdown();
            self.assistant_markdown_open = true;
        }
    }

    fn finish_assistant_markdown(&mut self) {
        self.streaming_text_content = None;
        if self.assistant_markdown_open {
            self.transcript.end_markdown();
            self.assistant_markdown_open = false;
        }
    }

    fn start_streaming_text_content(&mut self, content_index: usize) {
        if let Some(streaming) = self.streaming_text_content.as_mut() {
            if streaming.content_index.is_none() {
                streaming.content_index = Some(content_index);
                return;
            }
            if streaming.content_index == Some(content_index) {
                return;
            }
        }
        self.finish_assistant_markdown();
        self.start_assistant_markdown();
        self.streaming_text_content = Some(StreamingTextContent {
            content_index: Some(content_index),
            start_offset: self.transcript.text.len(),
            streamed: String::new(),
        });
    }

    fn append_streaming_text(&mut self, text: &str) {
        self.start_assistant_markdown();
        if self.streaming_text_content.is_none() {
            self.streaming_text_content = Some(StreamingTextContent {
                content_index: None,
                start_offset: self.transcript.text.len(),
                streamed: String::new(),
            });
        }
        let sanitized = sanitize_terminal_text(text);
        let escaped = Transcript::escape_reserved_markers(&sanitized);
        if let Some(streaming) = self.streaming_text_content.as_mut() {
            streaming.streamed.push_str(&escaped);
        }
        self.transcript.push_escaped_str(&escaped);
    }

    fn finish_streaming_text_content(&mut self, content_index: usize, final_content: &str) {
        let matches_current = self
            .streaming_text_content
            .as_ref()
            .is_some_and(|streaming| {
                streaming
                    .content_index
                    .is_none_or(|current| current == content_index)
            });
        if !matches_current {
            self.finish_assistant_markdown();
            if !final_content.is_empty() {
                self.start_assistant_markdown();
                self.transcript
                    .push_str(&sanitize_terminal_text(final_content));
            }
            self.finish_assistant_markdown();
            return;
        }

        let streaming = self
            .streaming_text_content
            .take()
            .expect("matching streamed text block exists");
        let final_content = sanitize_terminal_text(final_content);
        if !final_content.is_empty() {
            let escaped_final = Transcript::escape_reserved_markers(&final_content);
            if escaped_final.starts_with(&streaming.streamed) {
                self.transcript
                    .push_escaped_str(&escaped_final[streaming.streamed.len()..]);
            } else if escaped_final != streaming.streamed {
                self.transcript.truncate_text(streaming.start_offset);
                self.transcript.push_escaped_str(&escaped_final);
            }
        }
        self.finish_assistant_markdown();
    }

    fn open_streaming_thinking(&mut self) {
        self.finish_assistant_markdown();
        if !self.transcript.is_empty() && !self.transcript.ends_with('\n') {
            self.transcript.push('\n');
        }
        self.transcript.begin_theme_style("thinkingText", None);
        self.transcript.begin_thinking();
    }

    fn append_streaming_thinking(&mut self, content_index: usize, delta: &str) {
        self.start_streaming_thinking(content_index);
        if delta.is_empty() {
            return;
        }
        if self
            .streaming_thinking
            .get(&content_index)
            .is_some_and(String::is_empty)
        {
            self.open_streaming_thinking();
        }
        if let Some(content) = self.streaming_thinking.get_mut(&content_index) {
            content.push_str(delta);
        }
        self.transcript.push_str(&sanitize_terminal_text(delta));
    }

    fn end_streaming_thinking(&mut self, content_index: usize, content: Option<&str>) {
        let streamed = self.streaming_thinking.remove(&content_index);
        let streamed = match streamed {
            Some(streamed) if !streamed.is_empty() => streamed,
            Some(_) | None => {
                let Some(content) = content.filter(|content| !content.is_empty()) else {
                    return;
                };
                self.open_streaming_thinking();
                self.transcript.push_str(&sanitize_terminal_text(content));
                String::new()
            }
        };
        if !streamed.is_empty()
            && let Some(content) = content
            && let Some(suffix) = content.strip_prefix(&streamed)
        {
            self.transcript.push_str(&sanitize_terminal_text(suffix));
        }
        if !self.transcript.ends_with('\n') {
            self.transcript.push('\n');
        }
        self.transcript.push('\n');
        self.transcript.end_thinking();
        self.transcript.end_theme_style();
        self.finish_assistant_markdown();
    }

    fn finish_streaming_thinking(&mut self) {
        let open_blocks = self.streaming_thinking.keys().copied().collect::<Vec<_>>();
        for content_index in open_blocks {
            self.end_streaming_thinking(content_index, None);
        }
    }

    /// Claims the next post-navigation transcript re-read, dropping older replies.
    fn begin_transcript_refresh(&mut self) -> u64 {
        self.transcript_refresh_id = self.transcript_refresh_id.wrapping_add(1).max(1);
        self.transcript_refresh_id
    }

    fn handle_worker_event(&mut self, event: UiEvent) {
        match event {
            // The event loop turns a loaded session into a tab; a single tab has nowhere to put it.
            UiEvent::TabResumed { .. } => {}
            UiEvent::BranchedTabReady { .. } => {}
            UiEvent::PromptAutocompleteResults {
                request_id,
                key,
                items,
                explicit_tab,
            } => {
                if self.prompt_autocomplete_request_id == request_id
                    && self.prompt_autocomplete_request.as_ref() == Some(&key)
                {
                    self.prompt_autocomplete_task = None;
                    if explicit_tab && items.len() == 1 {
                        if let Some(item) = items.first() {
                            apply_prompt_autocomplete(self, &key, item);
                        }
                        self.cancel_prompt_autocomplete();
                    } else {
                        self.prompt_autocomplete_menu = (!items.is_empty())
                            .then_some(PromptAutocompleteMenu { items, selected: 0 });
                    }
                }
            }
            UiEvent::PromptCommandsLoaded { items, reload } => {
                let count = items.len();
                self.prompt_resource_items = items;
                if reload {
                    self.status = format!("Remote slash commands refreshed · {count} command(s)");
                }
            }
            UiEvent::SessionsLoaded {
                request_id,
                current_dir,
                current_session,
                result,
            } => {
                if request_id != self.session_picker_request_id || self.session_picker.is_some() {
                    return;
                }
                match result {
                    Ok(items) => open_session_picker(self, items, current_dir, current_session),
                    Err(error) => self.status = format!("Could not list sessions: {error}"),
                }
            }
            UiEvent::CommandRefreshFailed(message) => {
                self.status = sanitize_terminal_text(&message);
            }
            UiEvent::ModelCatalogRefreshed {
                request_id,
                provider,
                result,
            } => {
                self.apply_model_catalog_refresh(request_id, &provider, result);
            }
            UiEvent::QueueModesInfo {
                steering,
                follow_up,
                error,
                announce,
            } => {
                if let Some(steering) = steering {
                    self.steering_mode = steering;
                }
                if let Some(follow_up) = follow_up {
                    self.follow_up_mode = follow_up;
                }
                if let Some(error) = error {
                    self.status = format!(
                        "Queue mode change failed: {}",
                        sanitize_terminal_text(&error)
                    );
                } else if announce && self.queue_modes_initialized {
                    self.status = format!(
                        "Queue modes · steering {} · follow-up {}",
                        queue_mode_label(self.steering_mode),
                        queue_mode_label(self.follow_up_mode)
                    );
                }
                self.queue_modes_initialized = true;
            }
            UiEvent::Agent(event) => self.handle_agent_event(event),
            UiEvent::AgentState {
                goal,
                todos,
                plan_active,
                permission_preset,
            } => {
                self.goal_state = goal;
                self.todo_state = todos;
                self.plan_active = plan_active;
                if permission_preset.is_some() {
                    self.permission_preset = permission_preset;
                }
            }
            UiEvent::GoalChanged { goal, message } => {
                let resume_hint = goal.current().is_some_and(|goal| goal.status.resumable());
                self.goal_state = goal;
                let mut status = sanitize_single_line(&message);
                if resume_hint {
                    status.push_str(" · /goal resume");
                }
                self.status = status;
            }
            UiEvent::GoalChangeFailed { message } => {
                self.status = sanitize_single_line(&message);
            }
            UiEvent::PlanChanged { active, message } => {
                self.plan_active = active;
                self.status = sanitize_single_line(&message);
            }
            UiEvent::PlanChangeFailed { message } => {
                self.status = sanitize_single_line(&message);
            }
            UiEvent::PermissionPresetChanged { preset, message } => {
                self.permission_preset = Some(preset);
                self.status = sanitize_single_line(&message);
            }
            UiEvent::PermissionPresetChangeFailed { message } => {
                self.status = sanitize_single_line(&message);
            }
            UiEvent::SessionNameInfo(name) => {
                self.session_name = name;
            }
            UiEvent::SandboxCommandProgress(message) => {
                if self.sandbox_command_pending {
                    self.status = sanitize_single_line(&message);
                }
            }
            UiEvent::SandboxCommandFinished { markdown, status } => {
                self.sandbox_command_pending = false;
                if let Some(markdown) = markdown {
                    self.finish_assistant_markdown();
                    self.transcript.push('\n');
                    self.transcript.begin_markdown();
                    // Provisioner output on Windows ends its lines with CRLF.
                    self.transcript
                        .push_str(&sanitize_terminal_text(&markdown.replace('\r', "")));
                    self.transcript.end_markdown();
                    self.transcript.push('\n');
                    self.follow_stream_output();
                }
                self.status = sanitize_single_line(&status);
            }
            UiEvent::SessionInfoFinished {
                session_name,
                session_file,
                stats,
                error,
                uncertain,
            } => {
                self.session_info_pending = false;
                if let Some(error) = error {
                    self.status = format!(
                        "{}: {}",
                        if uncertain {
                            "Session information result is uncertain"
                        } else {
                            "Could not read session information"
                        },
                        sanitize_terminal_text(&error)
                    );
                } else if let Some(stats) = stats {
                    self.apply_context_usage(&stats);
                    self.session_usage = Some(session_usage_totals(&stats));
                    append_session_info(
                        &mut self.transcript,
                        session_name.as_deref(),
                        session_file.as_deref(),
                        &stats,
                    );
                    self.status = "Session information".to_owned();
                    self.follow_stream_output();
                } else {
                    self.status =
                        "Could not read session information: server returned no statistics"
                            .to_owned();
                }
            }
            UiEvent::ExportFinished { result } => {
                match result {
                    Ok(path) => {
                        self.status = format!("Exported session to {}", path.display());
                        self.transcript
                            .push_str(&format!("\n[session exported: {}]\n", path.display()));
                    }
                    Err(error) => {
                        self.status = format!(
                            "Could not export session: {}",
                            sanitize_terminal_text(&error)
                        );
                    }
                }
                self.follow_stream_output();
            }
            UiEvent::SessionNameFinished {
                command,
                name,
                error,
                uncertain,
                changed,
            } => {
                self.session_name_pending = false;
                if let Some(name) = name {
                    self.session_name = Some(name.clone());
                    let safe_name = sanitize_terminal_text(&name);
                    let mut status = if changed {
                        format!("Session name set: {safe_name}")
                    } else {
                        format!("Session name: {safe_name}")
                    };
                    if changed
                        && parse_tui_session_name_command(&command)
                            .is_some_and(|request| request.normalized)
                    {
                        status.push_str(" · embedded newlines replaced with spaces");
                    }
                    self.status = status;
                    if self.prompt_matches(&command) {
                        self.clear_prompt_text();
                        self.cursor = 0;
                        self.exit_prompt_history_browsing();
                        self.reset_prompt_undo_after_submit();
                    }
                } else if error.is_none() {
                    self.session_name = None;
                    self.status = "Usage: /name <name>".to_owned();
                    if self.prompt_matches(&command) {
                        self.clear_prompt_text();
                        self.cursor = 0;
                        self.exit_prompt_history_browsing();
                        self.reset_prompt_undo_after_submit();
                    }
                } else {
                    self.status = format!(
                        "{}: {}",
                        if uncertain {
                            "Session name result is uncertain"
                        } else if changed {
                            "Session name change failed"
                        } else {
                            "Could not read session name"
                        },
                        sanitize_terminal_text(
                            error.as_deref().unwrap_or("unknown session name error")
                        )
                    );
                }
            }
            UiEvent::EntryLabelFinished {
                target,
                label,
                label_timestamp,
                error,
            } => {
                if let Some(error) = error {
                    self.status = format!(
                        "Could not save tree label: {}",
                        sanitize_terminal_text(&error)
                    );
                } else {
                    if let Some(picker) = self.branch_picker.as_mut()
                        && let Some(tree) = picker.tree.as_mut()
                        && let Some(node) = tree.nodes.get_mut(&target)
                    {
                        node.label = label.clone();
                        node.label_timestamp = label_timestamp;
                        refresh_branch_picker_tree(picker);
                    }
                    self.status = if let Some(label) = label {
                        format!("Tree label set: {}", sanitize_single_line(&label))
                    } else {
                        "Tree label cleared".to_owned()
                    };
                }
            }
            UiEvent::TreeNavigationFinished { editor_text, error } => {
                if let Some(error) = error {
                    self.status = format!(
                        "Could not navigate the session tree: {}",
                        sanitize_terminal_text(&error)
                    );
                } else {
                    let mut status = "Navigated to selected point".to_owned();
                    if let Some(editor_text) = editor_text {
                        if self.prompt.trim().is_empty() {
                            self.set_prompt(editor_text);
                            status.push_str(" · message loaded into the editor");
                        } else {
                            status.push_str(" · editor already has content");
                        }
                    }
                    self.status = status;
                    self.follow_stream_output();
                }
            }
            UiEvent::LocalTreeLoaded {
                session_id,
                snapshot,
            } => install_branch_tree(self, session_id, snapshot),
            UiEvent::ForkTargetsLoaded {
                session_id,
                snapshot,
            } => install_fork_targets(self, session_id, snapshot),
            UiEvent::TranscriptRefreshed { id, result } => {
                if id != self.transcript_refresh_id {
                    return;
                }
                match result {
                    Ok(history) => self.transcript.replace_history_after_header(history),
                    Err(error) => {
                        self.status = format!(
                            "Navigated to selected point · transcript refresh failed: {}",
                            sanitize_terminal_text(&error)
                        );
                    }
                }
            }
            UiEvent::RemoteTreeLoaded {
                tree,
                leaf_id,
                error,
            } => {
                if let Some(error) = error {
                    self.status = format!(
                        "Could not load remote session tree: {}",
                        sanitize_terminal_text(&error)
                    );
                } else {
                    match session_tree_state_from_values(&tree, leaf_id.as_deref()) {
                        Ok(tree) => {
                            let items = flatten_session_tree(&tree);
                            if items.is_empty() {
                                self.status = "No session entries to show".to_owned();
                            } else {
                                let selected = crate::commands::tree_nearest_visible_index(
                                    &tree, &items, tree.leaf,
                                )
                                .unwrap_or(items.len().saturating_sub(1));
                                let last_selected =
                                    items.get(selected).and_then(|item| item.entry_id);
                                self.branch_picker = Some(BranchPicker {
                                    session_id: SessionId::new(),
                                    kind: BranchPickerKind::Tree,
                                    items,
                                    selected,
                                    last_selected,
                                    tree: Some(tree),
                                });
                                self.status = "Session tree (remote, read-only)".to_owned();
                            }
                        }
                        Err(error) => {
                            self.status = format!(
                                "Could not read remote session tree: {}",
                                sanitize_terminal_text(&error)
                            );
                        }
                    }
                }
            }
            UiEvent::ContextReloadFinished { changed, error } => {
                let prefix = self.reload_status_pending.take().unwrap_or_default();
                let context = match error {
                    Some(error) => format!(
                        "context/instruction files were not reloaded: {}",
                        sanitize_terminal_text(&error)
                    ),
                    None if changed => {
                        "context/instruction files reloaded (next turn uses the new prompt)"
                            .to_owned()
                    }
                    None => "context/instruction files unchanged".to_owned(),
                };
                self.status = if prefix.is_empty() {
                    context
                } else {
                    format!("{prefix} · {context}")
                };
            }
            UiEvent::ModelInfo(model_info) => {
                self.update_model_info(&model_info);
                if self.model_switch_uncertain {
                    self.model_switch_uncertain = false;
                    self.status =
                        format!("Connection restored · current model: {}", self.model_label);
                }
            }
            UiEvent::ModelSwitchFinished {
                command,
                model_info,
                error,
                uncertain,
            } => {
                self.model_switch_pending = false;
                if let Some(model_info) = model_info {
                    self.model_switch_uncertain = false;
                    // The session only accepts a switch to a model it found a credential for.
                    let was_signed_out = std::mem::take(&mut self.needs_login);
                    self.update_model_info(&model_info);
                    let model = model_info
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("selected model");
                    self.status = if self.remote_access.is_some() {
                        format!(
                            "Selected {} · other tabs on this remote session share the model",
                            sanitize_terminal_text(model)
                        )
                    } else if was_signed_out {
                        format!(
                            "Signed in · selected {} · ready for your prompt",
                            sanitize_terminal_text(model)
                        )
                    } else {
                        format!("Selected {}", sanitize_terminal_text(model))
                    };
                    if self.prompt_matches(&command) {
                        self.clear_prompt_text();
                        self.cursor = 0;
                        self.exit_prompt_history_browsing();
                        self.reset_prompt_undo_after_submit();
                    }
                } else {
                    self.model_switch_uncertain = uncertain;
                    let message = format!(
                        "{}: {}",
                        if uncertain {
                            "Model switch result is uncertain"
                        } else {
                            "Model switch failed"
                        },
                        sanitize_terminal_text(
                            error.as_deref().unwrap_or("unknown model selection error")
                        )
                    );
                    self.status = message;
                }
            }
            UiEvent::ThinkingInfo(selection) => {
                let was_uncertain = self.thinking_switch_uncertain;
                self.update_thinking_selection(selection);
                if was_uncertain {
                    self.status = format!(
                        "Connection restored · thinking level: {}",
                        thinking_selection_label(selection)
                    );
                }
            }
            UiEvent::ThinkingLevelFinished {
                command,
                selection,
                error,
                uncertain,
            } => {
                self.thinking_switch_pending = false;
                if let Some(selection) = selection {
                    self.update_thinking_selection(selection);
                    self.status = if self.remote_access.is_some() {
                        format!(
                            "Thinking level set to {} · other tabs on this remote session share it",
                            thinking_selection_label(selection)
                        )
                    } else {
                        format!(
                            "Thinking level set to {}",
                            thinking_selection_label(selection)
                        )
                    };
                    if self.prompt_matches(&command) {
                        self.clear_prompt_text();
                        self.cursor = 0;
                        self.exit_prompt_history_browsing();
                        self.reset_prompt_undo_after_submit();
                    }
                } else {
                    self.thinking_switch_uncertain = uncertain;
                    self.status = format!(
                        "{}: {}",
                        if uncertain {
                            "Thinking level change is uncertain"
                        } else {
                            "Thinking level change failed"
                        },
                        sanitize_terminal_text(
                            error.as_deref().unwrap_or("unknown thinking level error")
                        )
                    );
                }
            }
            UiEvent::ModelCycleFinished {
                model_info,
                thinking_level,
                error,
                uncertain,
            } => {
                self.model_switch_pending = false;
                if let Some(model_info) = model_info {
                    self.model_switch_uncertain = false;
                    // Cycling only visits authenticated models.
                    self.needs_login = false;
                    self.update_model_info(&model_info);
                    if let Some(selection) = thinking_level
                        .as_deref()
                        .and_then(parse_thinking_level_name)
                    {
                        self.update_thinking_selection(selection);
                    }
                    let model = model_info
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| model_info.get("id").and_then(serde_json::Value::as_str))
                        .unwrap_or("selected model");
                    let reasoning = model_info
                        .get("reasoning")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    let thinking = thinking_level
                        .as_deref()
                        .filter(|level| reasoning && *level != "off")
                        .map(|level| format!(" (thinking: {level})"))
                        .unwrap_or_default();
                    self.status =
                        format!("Switched to {}{thinking}", sanitize_terminal_text(model));
                } else if let Some(error) = error {
                    self.model_switch_uncertain = uncertain;
                    self.status = format!(
                        "{}: {}",
                        if uncertain {
                            "Model cycle result is uncertain"
                        } else {
                            "Model cycle failed"
                        },
                        sanitize_terminal_text(&error)
                    );
                } else {
                    self.status = "Only one model available".to_owned();
                }
            }
            UiEvent::ThinkingCycleFinished {
                level,
                error,
                uncertain,
            } => {
                self.thinking_switch_pending = false;
                if let Some(level) = level {
                    self.thinking_switch_uncertain = false;
                    if let Some(selection) = parse_thinking_level_name(&level) {
                        self.update_thinking_selection(selection);
                    }
                    self.status = format!("Thinking level: {}", sanitize_terminal_text(&level));
                } else if let Some(error) = error {
                    self.thinking_switch_uncertain = uncertain;
                    self.status = format!(
                        "{}: {}",
                        if uncertain {
                            "Thinking level cycle result is uncertain"
                        } else {
                            "Thinking level cycle failed"
                        },
                        sanitize_terminal_text(&error)
                    );
                } else {
                    self.status = "Current model does not support thinking".to_owned();
                }
            }
            UiEvent::BashStarted {
                command,
                exclude_from_context,
            } => {
                self.live_bash = Some(LiveBash {
                    command,
                    output: String::new(),
                    exclude_from_context,
                });
                self.follow_stream_output();
            }
            UiEvent::BashOutput { chunk } => {
                if let Some(bash) = self.live_bash.as_mut() {
                    bash.output.push_str(&chunk);
                    while bash.output.len() > MAX_LIVE_BASH_BYTES {
                        let drain = bash.output.len() - MAX_LIVE_BASH_BYTES;
                        let boundary = bash
                            .output
                            .char_indices()
                            .map(|(index, _)| index)
                            .find(|index| *index >= drain)
                            .unwrap_or(bash.output.len());
                        bash.output.drain(..boundary);
                    }
                    let newlines = bash.output.bytes().filter(|byte| *byte == b'\n').count();
                    if newlines > MAX_LIVE_BASH_LINES {
                        let skip = newlines - MAX_LIVE_BASH_LINES;
                        let mut seen = 0;
                        let mut start = 0;
                        for (index, character) in bash.output.char_indices() {
                            if character == '\n' {
                                seen += 1;
                                if seen == skip {
                                    start = index + 1;
                                    break;
                                }
                            }
                        }
                        bash.output.drain(..start);
                    }
                }
                self.follow_stream_output();
            }
            UiEvent::BashFinished {
                command,
                result,
                error,
            } => {
                self.bash_running = false;
                let exclude_from_context = self
                    .live_bash
                    .take()
                    .is_some_and(|bash| bash.exclude_from_context);
                if let Some(result) = result {
                    self.finish_assistant_markdown();
                    self.transcript.record_bash_block(BashBlock {
                        command: command.clone(),
                        output: result.output,
                        is_error: result.exit_code.is_some_and(|code| code != 0)
                            && !result.cancelled,
                        cancelled: result.cancelled,
                        exit_code: result.exit_code,
                        full_output_path: result.full_output_path,
                        exclude_from_context,
                        truncated: result.truncated,
                    });
                    self.status = if result.cancelled {
                        "Command aborted".to_owned()
                    } else if let Some(code) = result.exit_code.filter(|code| *code != 0) {
                        format!("Command failed (exit code {code})")
                    } else {
                        "Command finished".to_owned()
                    };
                } else {
                    self.status = format!(
                        "Command failed: {}",
                        sanitize_terminal_text(error.as_deref().unwrap_or("unknown error"))
                    );
                }
                self.follow_stream_output();
            }
            UiEvent::AgentSettingsInfo {
                auto_compaction_enabled,
                auto_retry_enabled,
                refresh_sync_id,
            } => {
                self.apply_agent_settings_info(
                    auto_compaction_enabled,
                    auto_retry_enabled,
                    refresh_sync_id,
                );
            }
            UiEvent::AgentSettingsRefreshFailed { sync_id } => {
                self.mark_agent_settings_refresh_failed(sync_id);
            }
            UiEvent::AgentSettingFinished {
                command,
                sync_id,
                setting,
                enabled,
                error,
                uncertain,
            } => {
                if self.agent_setting_sync_id == Some(sync_id) {
                    if uncertain {
                        self.agent_setting_pending = Some(setting);
                        self.agent_setting_uncertain.insert(setting);
                    } else {
                        self.agent_setting_pending = None;
                        self.agent_setting_sync_id = None;
                        self.agent_setting_sync_owner = None;
                        if let Some(enabled) = enabled {
                            self.update_agent_setting(setting, enabled);
                        } else {
                            self.agent_setting_uncertain.remove(&setting);
                        }
                    }
                    if let Some(enabled) = enabled {
                        self.status = format!(
                            "{} set to {}",
                            setting.label(),
                            if enabled { "on" } else { "off" }
                        );
                        if self.remote_access.is_some() {
                            self.status
                                .push_str(" · shared with other tabs on this remote session");
                        }
                        if self.prompt_matches(&command) {
                            self.clear_prompt_text();
                            self.cursor = 0;
                            self.exit_prompt_history_browsing();
                            self.reset_prompt_undo_after_submit();
                        }
                    } else {
                        self.status = format!(
                            "{}: {}",
                            if uncertain {
                                "Setting result is uncertain"
                            } else {
                                "Setting failed"
                            },
                            sanitize_terminal_text(
                                error.as_deref().unwrap_or("unknown session setting error")
                            )
                        );
                    }
                }
            }
            UiEvent::ImageAutoResizeFinished { enabled, error } => {
                if let Some(enabled) = enabled {
                    self.auto_resize_images = enabled;
                    self.status = format!("Auto-resize images: {}", bool_value(enabled));
                } else {
                    self.status = format!(
                        "Auto-resize images: {}",
                        sanitize_terminal_text(
                            error.as_deref().unwrap_or("unknown session setting error")
                        )
                    );
                }
            }
            UiEvent::TransportFinished { transport } => {
                self.preferred_transport = transport;
                self.status = format!("Transport: {}", transport.as_str());
            }
            UiEvent::InstallTelemetryFinished { enabled } => {
                self.install_telemetry = enabled;
                self.status = format!("Install telemetry: {}", bool_value(enabled));
            }
            UiEvent::ManualCompactionFinished {
                command,
                result,
                error,
                uncertain,
            } => {
                self.manual_compaction_pending = false;
                self.manual_compaction_uncertain = uncertain;
                self.program_outcome = if uncertain {
                    // An aborted or unconfirmed compaction has no outcome to report.
                    ProgramOutcome::Idle
                } else {
                    match &error {
                        Some(message) => ProgramOutcome::error(message),
                        None => ProgramOutcome::Done,
                    }
                };
                if let Some(result) = result {
                    self.state = RunState::Editing;
                    self.manual_compaction_uncertain = false;
                    self.status = format!(
                        "Context compacted · ~{} → ~{} tokens estimated · {} messages retained",
                        format_token_count(result.tokens_before),
                        format_token_count(result.estimated_tokens_after),
                        result.retained_messages
                    );
                    if let Some(summary) = result.summary.filter(|summary| !summary.is_empty()) {
                        self.finish_assistant_markdown();
                        self.transcript.push_str("\n[manual compaction summary]\n");
                        self.transcript.begin_markdown();
                        self.transcript.push_str(&summary);
                        self.transcript.end_markdown();
                        self.transcript.push('\n');
                        self.follow_stream_output();
                    }
                    if self.prompt_matches(&command) {
                        self.clear_prompt_text();
                        self.cursor = 0;
                        self.exit_prompt_history_browsing();
                        self.reset_prompt_undo_after_submit();
                    }
                } else {
                    self.state = if uncertain {
                        RunState::Uncertain
                    } else {
                        RunState::Editing
                    };
                    let label = if uncertain {
                        "Compaction result is uncertain"
                    } else {
                        "Manual compaction failed"
                    };
                    let message = sanitize_terminal_text(
                        error.as_deref().unwrap_or("unknown compaction error"),
                    );
                    self.status = format!("{label} · {message}");
                    let transcript_label = if uncertain {
                        "manual compaction result uncertain"
                    } else {
                        "manual compaction failed"
                    };
                    self.transcript
                        .push_str(&format!("\n[{transcript_label}] {message}\n"));
                    self.follow_stream_output();
                }
            }
            UiEvent::QueueInputFinished {
                request,
                error,
                uncertain,
            } => {
                self.pending_queue_input = None;
                if uncertain {
                    self.queue_input_uncertain = true;
                }
                if let Some(error) = error {
                    let prompt_restored = self.prompt.is_empty()
                        && (!uncertain || self.state != RunState::Cancelling);
                    if prompt_restored {
                        self.prompt = request.command.clone();
                        self.cursor = self.prompt.graphemes(true).count();
                        if self.pending_images.is_empty() {
                            self.pending_images = request.images.clone();
                            self.pending_image_source_bytes = request.image_source_bytes;
                        }
                        if uncertain {
                            self.uncertain_queue_drafts.push(request.clone());
                        }
                    }
                    self.status = format!(
                        "{}: {} · {}",
                        if uncertain {
                            "Queued input result is uncertain"
                        } else {
                            "Queue request failed"
                        },
                        sanitize_terminal_text(&error),
                        if prompt_restored {
                            "review before resending"
                        } else {
                            "draft kept; original command remains in prompt history"
                        }
                    );
                    self.status = self.with_uncertain_session_status(self.status.clone());
                } else {
                    let status = match request.mode {
                        QueueInputMode::Steer => {
                            "Steering queued · delivered before the next model request".to_owned()
                        }
                        QueueInputMode::FollowUp => {
                            "Follow-up queued · runs after current work and steering".to_owned()
                        }
                    };
                    self.status = self.with_uncertain_session_status(status);
                }
            }
            UiEvent::QueueDraftRestored(restore) => {
                let queued_text = restore.messages.join("\n\n");
                let mut current_text = std::mem::take(&mut self.prompt);
                for request in &restore.matched_requests {
                    let Some(index) = self.uncertain_queue_drafts.iter().position(|uncertain| {
                        uncertain.mode == request.mode
                            && uncertain.message == request.message
                            && uncertain.images == request.images
                    }) else {
                        continue;
                    };
                    let uncertain = self.uncertain_queue_drafts.remove(index);
                    if current_text == uncertain.command {
                        current_text.clear();
                    } else if let Some(rest) = current_text
                        .strip_prefix(&uncertain.command)
                        .and_then(|rest| rest.strip_prefix("\n\n"))
                    {
                        current_text = rest.to_owned();
                    }
                    if self.pending_images.starts_with(&uncertain.images) {
                        self.pending_images.drain(..uncertain.images.len());
                        self.pending_image_source_bytes = self
                            .pending_image_source_bytes
                            .saturating_sub(uncertain.image_source_bytes);
                    }
                }
                self.prompt = [queued_text, current_text]
                    .into_iter()
                    .filter(|text| !text.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                self.cursor = self.prompt.graphemes(true).count();
                let mut images = restore.images;
                images.append(&mut self.pending_images);
                self.pending_images = images;
                self.pending_image_source_bytes = self
                    .pending_image_source_bytes
                    .saturating_add(restore.image_source_bytes);
                self.pending_queue_input = None;
                let queued_count = restore.messages.len();
                self.status = match (restore.reason, restore.unmatched_messages, queued_count) {
                    (QueueRestoreReason::Dequeue, _, 0) => {
                        "No queued messages to restore".to_owned()
                    }
                    (QueueRestoreReason::Dequeue, 0, count) => {
                        format!(
                            "Restored {count} queued message{} to prompt",
                            if count == 1 { "" } else { "s" }
                        )
                    }
                    (QueueRestoreReason::Dequeue, unmatched, _) => format!(
                        "Restored queued text to prompt; attachments for {unmatched} unmatched item(s) may be unavailable"
                    ),
                    (QueueRestoreReason::Interrupted, 0, _) => {
                        "Interrupted · queued input restored to prompt".to_owned()
                    }
                    (QueueRestoreReason::Interrupted, unmatched, _) => format!(
                        "Interrupted · queued text restored; attachments for {unmatched} unmatched item(s) may be unavailable"
                    ),
                };
                self.reset_prompt_undo_after_submit();
            }
            UiEvent::RemoteQueueTexts {
                steering,
                follow_up,
            } => {
                self.remote_queue_steering = steering;
                self.remote_queue_follow_up = follow_up;
            }
            UiEvent::QueueClearUncertain => {
                self.status = "Interrupted · queue clear is unconfirmed; check the remote queue before resubmitting".to_owned();
            }
            UiEvent::SessionStats(stats) => {
                if let Some(stats) = stats.as_ref() {
                    self.apply_context_usage(stats);
                }
                self.session_usage = stats.as_ref().map(session_usage_totals);
            }
            UiEvent::Interaction(request) => {
                if self.is_view_only() && request.remote_id().is_some() {
                    self.status =
                        "View-only guest · answer this interaction from an owner/full-access client"
                            .to_owned();
                    return;
                }
                if request.remote_id().is_some_and(|id| {
                    self.pending_interactions
                        .iter()
                        .any(|pending| pending.remote_id() == Some(id))
                }) {
                    return;
                }
                if matches!(
                    self.state,
                    RunState::Running | RunState::AwaitingInteraction
                ) || (request.remote_id().is_some() && self.state != RunState::Unavailable)
                {
                    let was_empty = self.pending_interactions.is_empty();
                    self.tool_detail_focus = None;
                    self.reveal_focused_tool_detail = false;
                    self.pending_interactions.push_back(request);
                    if was_empty {
                        self.reset_interaction_input();
                        self.update_interaction_status();
                    }
                } else {
                    deny_or_drop_interaction(request);
                }
            }
            UiEvent::PromptFinished { error } => {
                self.abandon_interactions();
                self.clear_prompt_text();
                self.cursor = 0;
                self.state = RunState::Editing;
                self.program_outcome = match &error {
                    Some(message) => ProgramOutcome::error(message),
                    None => ProgramOutcome::Done,
                };
                if error.is_some() {
                    let turn_failure_already_rendered =
                        self.status.starts_with("Turn ") && self.status.ends_with(" failed");
                    if !turn_failure_already_rendered && let Some(message) = &error {
                        self.transcript.push_str(&format!(
                            "\n[request failed] {}\n",
                            sanitize_terminal_text(message)
                        ));
                    }
                }
                self.status = match error {
                    Some(_) => "Request failed · enter another prompt".to_owned(),
                    None => Self::completed_status(),
                };
            }
            UiEvent::Interrupted => {
                self.abandon_interactions();
                self.state = RunState::Editing;
                // An interrupted run has no outcome worth reporting.
                self.program_outcome = ProgramOutcome::Idle;
                if !self.status.starts_with("Interrupted · queued") && !self.queue_input_uncertain
                {
                    self.status = "Interrupted · enter another prompt".to_owned();
                }
            }
            UiEvent::RemoteInteractionResolved(id) => self.resolve_remote_interaction(id),
            UiEvent::InteractionWithdrawn(id) => self.resolve_local_interaction(id),
            UiEvent::LastAssistantText(text) => {
                self.last_assistant_text = Some(text);
                self.notification_assistant_text = self.last_assistant_text.clone();
            }
            UiEvent::ClipboardPasteFinished { target, payload } => {
                apply_clipboard_paste(self, target, payload);
            }
            UiEvent::AssistantCopyUnavailable { error } => {
                self.status = match error {
                    Some(error) => format!(
                        "Could not read the last message: {}",
                        sanitize_terminal_text(&error)
                    ),
                    None => "No assistant message to copy".to_owned(),
                };
            }
            UiEvent::ClipboardCopyFinished {
                text,
                truncated,
                system_error,
                source,
            } => {
                let subject = match source {
                    ClipboardCopySource::AssistantMessage => "last assistant message",
                    ClipboardCopySource::PromptInput => "whole prompt input",
                    ClipboardCopySource::TranscriptSelection => "transcript selection",
                    ClipboardCopySource::ImSetup(label) => label,
                };
                let truncation = |clipped: bool| {
                    if truncated || clipped {
                        " (truncated to 100 KB)"
                    } else {
                        ""
                    }
                };
                let (status, copied) = match system_error {
                    None => (
                        format!(
                            "Copied {subject} to the system clipboard{}",
                            truncation(false)
                        ),
                        true,
                    ),
                    Some(system_error) => match write_osc52_clipboard(&text) {
                        Ok(osc_truncated) => (
                            format!(
                                "Copied {subject} to the terminal clipboard (OSC 52){}",
                                truncation(osc_truncated)
                            ),
                            true,
                        ),
                        Err(osc_error) => (
                            format!(
                                "Could not copy the {subject}: system clipboard unavailable ({system_error}); {osc_error}"
                            ),
                            false,
                        ),
                    },
                };
                self.report_clipboard_copy(status, copied);
            }
            UiEvent::RemoteHistoryLoaded(history) => {
                self.transcript.merge_history_after_header(history);
                if self.pending_interactions.is_empty() && self.state == RunState::Connecting {
                    self.state = RunState::Editing;
                    self.status = String::new();
                }
                self.follow_stream_output();
            }
            UiEvent::RemoteHistoryReloaded(history) => {
                let session_header = self
                    .transcript
                    .find("\n\n")
                    .map(|index| self.transcript[..index + 2].to_owned())
                    .unwrap_or_default();
                self.transcript.replace_history(session_header, history);
                self.expanded_tool_details.clear();
                self.toggled_thinking_runs.clear();
                self.toggled_summary_cards.clear();
                self.tool_detail_focus = None;
                self.reveal_focused_tool_detail = false;
                if let Some(prompt) = self.pending_remote_prompt.as_ref() {
                    let prompt_text = sanitize_terminal_text(&prompt.text);
                    let image_marker = if prompt.image_count == 0 {
                        String::new()
                    } else {
                        format!(" [{} image(s) attached]", prompt.image_count)
                    };
                    let persisted_prompt_line = if prompt.image_count == 0 {
                        format!(" {prompt_text}\n\n")
                    } else {
                        format!(" {prompt_text} [image]\n\n")
                    };
                    if !self.transcript.contains(&persisted_prompt_line) {
                        if self.remote_turn_uncertain {
                            self.transcript.push_str(
                                "[prompt delivery was uncertain; it was not found in persisted history]\n",
                            );
                        }
                        append_user_transcript_message(
                            &mut self.transcript,
                            &prompt_text,
                            &image_marker,
                            self.output_pad.min(1),
                        );
                    }
                }
                if matches!(
                    self.state,
                    RunState::Running
                        | RunState::AwaitingInteraction
                        | RunState::Cancelling
                        | RunState::Uncertain
                ) {
                    self.status = if self.manual_compaction_uncertain {
                        "Compaction result uncertain · Ctrl+C to abort/reconcile the session"
                            .to_owned()
                    } else if self.remote_turn_uncertain {
                        "Turn state uncertain · Ctrl+C to abort/recover · transient output may be missing"
                            .to_owned()
                    } else {
                        "History refreshed · output produced during disconnection may be missing"
                            .to_owned()
                    };
                } else if self.status.starts_with("Interrupted") {
                    self.status = "Interrupted · session history refreshed".to_owned();
                } else {
                    self.status = "Session history refreshed".to_owned();
                }
                self.follow_stream_output();
            }
            UiEvent::RemoteHistoryFailed(message) => {
                self.transcript.push_str(&format!(
                    "\n[remote history unavailable] {}\n",
                    sanitize_terminal_text(&message)
                ));
                if self.pending_interactions.is_empty() && self.state == RunState::Connecting {
                    self.state = RunState::Editing;
                    self.status = "Remote history unavailable · enter a new prompt".to_owned();
                }
                self.follow_stream_output();
            }
            UiEvent::RemotePassEnded => {
                // `agent_end` closes one pass, but queued work may start another.
                self.state = if self.remote_turn_uncertain {
                    RunState::Uncertain
                } else {
                    RunState::Running
                };
                self.status = if self.remote_turn_uncertain {
                    "Turn state uncertain · Ctrl+C to abort/recover".to_owned()
                } else {
                    "Pass ended · awaiting session settlement".to_owned()
                };
            }
            UiEvent::RemoteObservedSettlement { success } => {
                if self.pending_remote_prompt.is_none() {
                    self.remote_turn_uncertain = false;
                    if self.pending_interactions.is_empty() {
                        self.state = RunState::Editing;
                        let status = if success {
                            "Shared session idle · another client completed a prompt".to_owned()
                        } else {
                            "Shared session idle · another client prompt failed".to_owned()
                        };
                        self.status = self.with_uncertain_session_status(status);
                    } else {
                        self.update_interaction_status();
                    }
                }
            }
            UiEvent::RemotePromptSucceeded => {
                self.abandon_interactions();
                self.pending_remote_prompt = None;
                self.remote_turn_uncertain = false;
                self.clear_prompt_text();
                self.cursor = 0;
                self.state = RunState::Editing;
                self.program_outcome = ProgramOutcome::Done;
                self.status = self.with_uncertain_session_status(Self::completed_status());
            }
            UiEvent::RemotePromptRecovered => {
                self.pending_remote_prompt = None;
                self.remote_turn_uncertain = false;
                self.manual_compaction_uncertain = false;
                if self.pending_interactions.is_empty() {
                    self.state = RunState::Editing;
                    self.status =
                        "Connection restored · previous turn outcome is unknown; inspect history before retrying"
                            .to_owned();
                } else {
                    self.update_interaction_status();
                }
            }
            UiEvent::RemoteTurnInterrupted => {
                self.abandon_interactions();
                self.pending_remote_prompt = None;
                self.remote_turn_uncertain = false;
                self.manual_compaction_uncertain = false;
                self.state = RunState::Editing;
                self.program_outcome = ProgramOutcome::Idle;
                if !self.status.starts_with("Interrupted · queued") && !self.queue_input_uncertain
                {
                    self.status = "Interrupted · enter another prompt".to_owned();
                }
            }
            UiEvent::RemotePromptFailed(message) => {
                self.abandon_interactions();
                self.pending_remote_prompt = None;
                self.remote_turn_uncertain = false;
                self.program_outcome = ProgramOutcome::error(&message);
                let turn_failure_already_rendered =
                    self.status.starts_with("Turn ") && self.status.ends_with(" failed");
                if !turn_failure_already_rendered {
                    self.transcript.push_str(&format!(
                        "\n[remote command failed] {}\n",
                        sanitize_terminal_text(&message)
                    ));
                    self.follow_stream_output();
                }
                self.state = RunState::Editing;
                self.status = "Remote request failed · enter another prompt".to_owned();
            }
            UiEvent::RemoteProtocolError(message) => {
                self.transcript.push_str(&format!(
                    "\n[unsupported remote protocol item] {}\n",
                    sanitize_terminal_text(&message)
                ));
                self.follow_stream_output();
                self.status = "Unsupported remote protocol item".to_owned();
            }
            UiEvent::RemoteReconnecting(message) => {
                let status = if self.remote_turn_uncertain && self.is_view_only() {
                    "Turn state uncertain · view-only access cannot abort · close and reattach or ask an owner to check the session"
                        .to_owned()
                } else if self.remote_turn_uncertain {
                    format!("{message} · Ctrl+C to abort/recover")
                } else {
                    message
                };
                self.status = self.with_uncertain_session_status(status);
            }
            UiEvent::RemoteReconnected {
                status,
                active_prompt,
            } => {
                self.pending_interactions.clear();
                self.reset_interaction_input();
                self.remote_turn_uncertain = active_prompt;
                if active_prompt {
                    self.state = RunState::Uncertain;
                } else if self.state == RunState::AwaitingInteraction {
                    self.state = RunState::Running;
                }
                let status = if active_prompt && self.is_view_only() {
                    "Turn state uncertain · view-only access cannot abort · close and reattach or ask an owner to check the session"
                        .to_owned()
                } else {
                    status
                };
                self.status = self.with_uncertain_session_status(status);
            }
            UiEvent::RemoteEventsResyncing { active_prompt } => {
                self.pending_interactions.clear();
                self.reset_interaction_input();
                self.remote_turn_uncertain = active_prompt;
                if active_prompt {
                    self.state = RunState::Uncertain;
                }
                let status = if active_prompt && self.is_view_only() {
                    "Server event gap · refreshing state; view-only access cannot abort · ask an owner to check the session"
                        .to_owned()
                } else if active_prompt {
                    "Server event gap · refreshing transcript and run state · Ctrl+C to abort/recover"
                        .to_owned()
                } else {
                    "Server event gap · refreshing transcript and run state…".to_owned()
                };
                self.status = self.with_uncertain_session_status(status);
            }
            UiEvent::RemoteAuthorizationFailed(message) => {
                self.model_switch_pending = false;
                self.thinking_switch_pending = false;
                self.agent_setting_pending = None;
                self.manual_compaction_pending = false;
                self.state = RunState::Unavailable;
                self.status = self.with_uncertain_session_status(format!(
                    "Remote access rejected · refresh the grant/token, then close this tab · {}",
                    sanitize_terminal_text(&message)
                ));
            }
            UiEvent::RemoteProtocolMismatch(message) => {
                self.model_switch_pending = false;
                self.thinking_switch_pending = false;
                self.agent_setting_pending = None;
                self.manual_compaction_pending = false;
                self.state = RunState::Unavailable;
                self.status = self.with_uncertain_session_status(format!(
                    "Incompatible server protocol · update the Vanora client or server · {}",
                    sanitize_terminal_text(&message)
                ));
            }
            UiEvent::DurableTasksLoaded { result } => {
                let Some(panel) = self.durable_panel.as_mut() else {
                    return;
                };
                panel.loading = false;
                match result {
                    Ok(tasks) => {
                        panel.tasks = tasks;
                        panel.selected = panel.selected.min(panel.tasks.len().saturating_sub(1));
                        if panel.detail.is_none() {
                            self.status = format!("Durable tasks · {} task(s)", panel.tasks.len());
                        }
                    }
                    Err(error) => {
                        self.status = format!(
                            "Could not load Durable tasks: {}",
                            sanitize_terminal_text(&error)
                        );
                    }
                }
            }
            UiEvent::DurableTaskDetailLoaded { task_id, result } => {
                let Some(panel) = self.durable_panel.as_mut() else {
                    return;
                };
                if panel.detail.as_ref().map(|detail| detail.task.id) != Some(task_id) {
                    return;
                }
                match result {
                    Ok((task, page)) => {
                        if let Some(detail) = panel.detail.as_mut() {
                            detail.task = task;
                            detail.entries.clear();
                            detail.next_after = page.next_after;
                            detail.loading = false;
                            for entry in page.entries {
                                if !detail
                                    .entries
                                    .iter()
                                    .any(|existing| existing.id == entry.id)
                                {
                                    detail.entries.push(entry);
                                }
                            }
                            self.scroll_from_bottom = 0;
                            self.transcript_frozen_scroll = None;
                            self.status = if detail.next_after.is_some() {
                                format!(
                                    "Durable task #{} · {} · {} transcript entr(y/ies)",
                                    detail.task.id,
                                    durable_task_status(&detail.task),
                                    detail.entries.len()
                                )
                            } else {
                                format!(
                                    "Durable task #{} · {} · {} transcript entr(y/ies) · end of transcript",
                                    detail.task.id,
                                    durable_task_status(&detail.task),
                                    detail.entries.len()
                                )
                            };
                        }
                    }
                    Err(error) => {
                        if let Some(detail) = panel.detail.as_mut() {
                            detail.loading = false;
                        }
                        self.status = format!(
                            "Could not load Durable task #{task_id}: {}",
                            sanitize_terminal_text(&error)
                        );
                    }
                }
            }
            UiEvent::DurableEntriesPageLoaded { task_id, result } => {
                let Some(panel) = self.durable_panel.as_mut() else {
                    return;
                };
                if panel.detail.as_ref().map(|detail| detail.task.id) != Some(task_id) {
                    return;
                }
                let Some(detail) = panel.detail.as_mut() else {
                    return;
                };
                match result {
                    Ok(page) => {
                        let more = page.next_after.is_some();
                        durable_detail_append_page(detail, page);
                        self.status = if more {
                            format!("Durable transcript · {} entr(y/ies)", detail.entries.len())
                        } else {
                            format!(
                                "Durable transcript · {} entr(y/ies) · end of transcript",
                                detail.entries.len()
                            )
                        };
                    }
                    Err(error) => {
                        detail.loading = false;
                        self.status = format!(
                            "Could not load the next Durable transcript page: {}",
                            sanitize_terminal_text(&error)
                        );
                    }
                }
            }
        }
    }

    fn reset_interaction_input(&mut self) {
        self.interaction_input.clear();
        self.interaction_cursor = 0;
        self.interaction_vertical_column = None;
        self.interaction_choice = 0;
    }

    fn current_interaction(&self) -> Option<&UiInteractionRequest> {
        self.pending_interactions.front()
    }

    fn tool_detail_ids(&self) -> Vec<u64> {
        self.transcript.tool_detail_ids_in_order().to_vec()
    }

    fn focused_tool_detail_id(&self) -> Option<u64> {
        self.tool_detail_focus
            .and_then(|index| self.tool_detail_ids().get(index).copied())
    }

    /// Flips every tool card and summary card at once; F4 still browses and flips one tool card
    /// at a time.
    fn toggle_all_tool_details(&mut self) {
        self.all_tool_details_expanded = !self.all_tool_details_expanded;
        self.expanded_tool_details.clear();
        self.summary_cards_expanded = self.all_tool_details_expanded;
        self.toggled_summary_cards.clear();
        self.show_streaming_tool_details = self.all_tool_details_expanded;
        let key = self.keymap.current().display_keys(keymap::TOOLS_EXPAND);
        self.status = if self.all_tool_details_expanded {
            format!("Tool output: expanded · {key} to collapse · F4 browse calls")
        } else {
            format!("Tool output: collapsed · {key} to expand · F4 browse calls")
        };
    }

    fn focus_tool_details(&mut self) {
        let len = self.tool_detail_ids().len();
        if len == 0 {
            self.status = if self.streaming_tool_calls.is_empty() {
                "No tool calls to browse".to_owned()
            } else {
                format!(
                    "Tool call is still streaming · {} toggles its preview",
                    self.keymap.current().display_keys(keymap::TOOLS_EXPAND)
                )
            };
            return;
        }
        self.tool_detail_focus = Some(len - 1);
        self.reveal_focused_tool_detail = true;
        self.follow_output();
        self.status =
            "Tool call focus · ↑/↓ or j/k move · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return".to_owned();
    }

    fn move_tool_detail_focus(&mut self, direction: isize) {
        let len = self.tool_detail_ids().len();
        if len == 0 {
            self.tool_detail_focus = None;
            self.reveal_focused_tool_detail = false;
            return;
        }
        let index = self.tool_detail_focus.unwrap_or(len - 1);
        let next = if direction < 0 {
            index.saturating_sub(direction.unsigned_abs())
        } else {
            index.saturating_add(direction as usize).min(len - 1)
        };
        self.tool_detail_focus = Some(next);
        self.reveal_focused_tool_detail = true;
        self.follow_output();
        self.status = format!(
            "Tool call {}/{} · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return",
            next + 1,
            len
        );
    }

    fn toggle_focused_tool_detail(&mut self) {
        let Some(id) = self.focused_tool_detail_id() else {
            return;
        };
        if !self.expanded_tool_details.remove(&id) {
            self.expanded_tool_details.insert(id);
        }
        self.reveal_focused_tool_detail = true;
        self.follow_output();
        self.status =
            "Tool call focus · ↑/↓ or j/k move · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return".to_owned();
    }

    fn toggle_tool_detail_by_id(&mut self, id: u64) {
        let ids = self.tool_detail_ids();
        let Some(index) = ids.iter().position(|candidate| *candidate == id) else {
            return;
        };
        self.tool_detail_focus = Some(index);
        self.reveal_focused_tool_detail = true;
        if !self.expanded_tool_details.remove(&id) {
            self.expanded_tool_details.insert(id);
            self.status = "Tool details shown · Click or Enter to hide".to_owned();
        } else {
            self.status = "Tool details hidden · Click or Enter to show".to_owned();
        }
    }

    /// Flips one thinking run against the global `show_thinking_blocks` default.
    fn toggle_thinking_run(&mut self, run: usize) {
        let flipped = !self.toggled_thinking_runs.remove(&run);
        if flipped {
            self.toggled_thinking_runs.insert(run);
        }
        self.status = if flipped != self.show_thinking_blocks {
            "Thinking shown · Click to hide".to_owned()
        } else {
            "Thinking hidden · Click to show".to_owned()
        };
    }

    /// Scrolls the visible transcript panel by one wheel event. `fast` is alt+wheel's five-times
    /// multiplier. The wheel never drops a live text selection.
    fn scroll_with_wheel(&mut self, direction: i8, fast: bool) {
        let target = if self.show_todos {
            TranscriptScroll::Todos
        } else if self.show_goal {
            TranscriptScroll::Goal
        } else {
            TranscriptScroll::Transcript
        };
        let lines = match self.wheel_scroll_lines {
            Some(lines) => lines.max(1),
            None => self.wheel_accelerator.next(direction, Instant::now()),
        };
        let lines = lines.saturating_mul(if fast { 5 } else { 1 });
        let offset = target.offset(self);
        let next = if direction < 0 {
            offset.saturating_add(lines)
        } else {
            offset.saturating_sub(lines)
        };
        target.set_offset(self, next);
        // A wheel that left the transcript away from the end holds the window still while the
        // model keeps writing below it; one that reached the end follows the output again.
        if matches!(target, TranscriptScroll::Transcript) {
            self.freeze_while_away_from_bottom();
        }
    }

    /// Flips one summary card against the global `summary_cards_expanded` default.
    fn toggle_summary_card(&mut self, card: EntryId) {
        if !self.toggled_summary_cards.remove(&card) {
            self.toggled_summary_cards.insert(card);
        }
    }

    fn set_focused_tool_detail_expanded(&mut self, expanded: bool) {
        let Some(id) = self.focused_tool_detail_id() else {
            return;
        };
        if expanded {
            self.expanded_tool_details.insert(id);
        } else {
            self.expanded_tool_details.remove(&id);
        }
        self.reveal_focused_tool_detail = true;
        self.follow_output();
        self.status =
            "Tool call focus · ↑/↓ or j/k move · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return".to_owned();
    }

    fn exit_tool_detail_focus(&mut self) {
        self.tool_detail_focus = None;
        self.reveal_focused_tool_detail = false;
        self.status = "Tool call focus closed · F4 to browse calls".to_owned();
    }

    fn update_interaction_status(&mut self) {
        self.state = RunState::AwaitingInteraction;
        self.status = match self.current_interaction().map(UiInteractionRequest::kind) {
            Some(InteractionKind::Question { .. }) => "Answer the agent's question".to_owned(),
            Some(InteractionKind::Permission { tool_name, .. }) => {
                format!("Permission required: {}", sanitize_single_line(tool_name))
            }
            Some(InteractionKind::PlanApproval { .. }) => "Approve the proposed plan".to_owned(),
            None => "Interaction required".to_owned(),
        };
    }

    fn respond_to_interaction(
        &mut self,
        response: InteractionResponse,
    ) -> Option<RemoteInteractionReply> {
        let mut remote_reply = None;
        if let Some(request) = self.pending_interactions.pop_front() {
            match request.respond(response) {
                Ok(reply) => remote_reply = reply,
                Err(error) => {
                    self.transcript.push_str(&format!(
                        "\n[interaction error] {}\n",
                        sanitize_terminal_text(&format!("{error:#}"))
                    ));
                }
            }
        }
        self.reset_interaction_input();
        if self.pending_interactions.is_empty() {
            self.state = if self.remote_turn_uncertain {
                RunState::Uncertain
            } else {
                RunState::Running
            };
            self.status = if self.remote_turn_uncertain {
                "Turn state uncertain · Ctrl+C to abort/recover".to_owned()
            } else {
                "Continuing agent…".to_owned()
            };
        } else {
            self.update_interaction_status();
        }
        remote_reply
    }

    fn abandon_interactions(&mut self) {
        while let Some(request) = self.pending_interactions.pop_front() {
            deny_or_drop_interaction(request);
        }
        self.reset_interaction_input();
    }

    fn follow_output(&mut self) {
        self.scroll_from_bottom = 0;
        self.transcript_frozen_scroll = None;
    }

    /// Follow streamed model output only while the reader is already at the bottom and is not
    /// selecting text. An explicit scroll-up or drag must not be pulled back by a delta.
    fn follow_stream_output(&mut self) {
        if self.scroll_from_bottom == 0 && self.transcript_selection.is_none() {
            self.follow_output();
        }
    }

    /// Moves the reader away from the end and holds that place while output arrives below it.
    fn freeze_transcript_scroll(&mut self) {
        self.transcript_frozen_scroll = Some(self.scroll_from_bottom);
    }

    /// Freezes the window when the reader stepped away from the end, and follows the output again
    /// once they stepped back to it.
    fn freeze_while_away_from_bottom(&mut self) {
        if self.scroll_from_bottom == 0 {
            self.transcript_frozen_scroll = None;
        } else {
            self.freeze_transcript_scroll();
        }
    }

    /// Holds a frozen window still when the transcript above it changed length.
    ///
    /// `now` is the document length the frame is about to paint. A window parked `frozen` rows
    /// from the end kept its place only as long as the document ended where it did, so the rows
    /// that arrived below it are added back; rows that left above it (an expanded detail
    /// collapsing) are given back again with a smaller offset. The reader never moves: the same
    /// document rows stay under the window.
    fn hold_frozen_transcript_scroll(&mut self, painted: usize) {
        let Some(frozen) = self.transcript_frozen_scroll else {
            return;
        };
        // `document_rows` still holds the length the previous frame painted, which is the length
        // the frozen offset was measured against. A document that grew below the window adds those
        // rows to the offset; one that shrank above it gives them back, so the same document rows
        // stay under the window either way.
        let offset = if painted >= self.document_rows {
            frozen.saturating_add(painted - self.document_rows)
        } else {
            frozen.saturating_sub(self.document_rows - painted)
        };
        if offset != frozen {
            self.scroll_from_bottom = offset;
            self.transcript_frozen_scroll = Some(offset);
        }
        self.document_rows = painted;
    }

    /// Keeps the `Auto` scrollbar on screen for [`widgets::scrollbar::AUTO_HIDE_DELAY`] after a
    /// scroll.
    fn mark_transcript_scroll(&mut self, now: Instant) {
        self.transcript_scroll_activity = Some(now);
    }

    /// Drops an expired scroll activity and reports it, so the frame that hid the `Auto` scrollbar
    /// is painted once the delay ran out.
    fn expire_transcript_scroll_activity(&mut self, now: Instant) -> bool {
        let Some(activity) = self.transcript_scroll_activity else {
            return false;
        };
        if now.saturating_duration_since(activity) < widgets::scrollbar::AUTO_HIDE_DELAY {
            return false;
        }
        self.transcript_scroll_activity = None;
        true
    }

    /// Shows `message` over the top-right corner of the frame for `duration`, replacing the flash
    /// still on screen the way pi's container stacks the newest message.
    fn set_flash(&mut self, message: impl Into<String>, duration: Duration) {
        self.flash = Some(Flash {
            message: message.into(),
            until: Instant::now() + duration,
        });
    }

    /// Drops a flash whose deadline passed and reports it, so the frame that cleared the message is
    /// painted once the copy confirmation ran out.
    fn expire_flash(&mut self, now: Instant) -> bool {
        if self.flash.as_ref().is_none_or(|flash| now < flash.until) {
            return false;
        }
        self.flash = None;
        true
    }

    /// Records the outcome of a finished clipboard copy: the status row keeps the detailed reason,
    /// and the flash gives the two-word confirmation pi shows over the fullscreen transcript.
    fn report_clipboard_copy(&mut self, status: String, copied: bool) {
        self.status = status;
        self.set_flash(
            if copied {
                CLIPBOARD_COPIED_FLASH
            } else {
                CLIPBOARD_COPY_FAILED_FLASH
            },
            CLIPBOARD_FLASH_DURATION,
        );
    }

    fn apply_context_usage(&mut self, stats: &vanora_core::SessionStatsSnapshot) {
        let Some(usage) = stats.context_usage.as_ref() else {
            return;
        };
        if let Some(window) = usage.get("contextWindow").and_then(Value::as_u64) {
            self.context_window = Some(window);
        }
        self.context_percent = usage.get("percent").and_then(Value::as_f64);
    }

    fn resolve_remote_interaction(&mut self, id: u64) {
        let Some(index) = self
            .pending_interactions
            .iter()
            .position(|request| request.remote_id() == Some(id))
        else {
            return;
        };
        self.remove_pending_interaction(index);
    }

    fn resolve_local_interaction(&mut self, id: u64) {
        let Some(index) = self
            .pending_interactions
            .iter()
            .position(|request| request.local_id() == Some(id))
        else {
            return;
        };
        self.remove_pending_interaction(index);
    }

    fn remove_pending_interaction(&mut self, index: usize) {
        self.pending_interactions.remove(index);
        if self.pending_interactions.is_empty() {
            if self.state == RunState::AwaitingInteraction {
                self.state = if self.remote_turn_uncertain {
                    RunState::Uncertain
                } else {
                    RunState::Running
                };
                self.status = if self.remote_turn_uncertain {
                    "Turn state uncertain · Ctrl+C to abort/recover".to_owned()
                } else {
                    "Continuing agent…".to_owned()
                };
            }
            self.reset_interaction_input();
        } else if index == 0 {
            self.reset_interaction_input();
            self.update_interaction_status();
        }
    }

    fn add_prompt_history(&mut self, prompt: &str) {
        let prompt = prompt.trim();
        self.exit_prompt_history_browsing();
        if prompt.is_empty()
            || self
                .prompt_history
                .front()
                .is_some_and(|entry| entry == prompt)
        {
            return;
        }
        self.prompt_history.push_front(prompt.to_owned());
        self.prompt_history.truncate(100);
    }

    fn navigate_prompt_history(&mut self, direction: i8) {
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.prompt_redo.clear();
        if self.prompt_history.is_empty() {
            return;
        }

        let next_index = match (direction, self.prompt_history_index) {
            (-1, Some(index)) if index + 1 < self.prompt_history.len() => Some(index + 1),
            (-1, Some(_)) => return,
            (-1, None) => {
                self.record_prompt_atomic_edit();
                self.prompt_history_draft = Some(PromptHistoryDraft {
                    prompt: self.prompt.clone(),
                    cursor: self.cursor,
                    prompt_pastes: self.prompt_pastes.clone(),
                    prompt_paste_counter: self.prompt_paste_counter,
                });
                Some(0)
            }
            (1, Some(0)) => {
                self.prompt_history_index = None;
                if let Some(draft) = self.prompt_history_draft.take() {
                    self.prompt = draft.prompt;
                    self.cursor = draft.cursor.min(self.prompt.graphemes(true).count());
                    self.prompt_pastes = draft.prompt_pastes;
                    self.prompt_paste_counter = draft.prompt_paste_counter;
                } else {
                    self.clear_prompt_text();
                }
                self.prompt_vertical_column = None;
                return;
            }
            (1, Some(index)) => Some(index - 1),
            _ => return,
        };

        self.prompt_history_index = next_index;
        if let Some(index) = next_index
            && let Some(prompt) = self.prompt_history.get(index)
        {
            self.prompt.clone_from(prompt);
            self.prompt_pastes.clear();
            self.prompt_paste_counter = 0;
            self.cursor = if direction < 0 {
                0
            } else {
                self.prompt.graphemes(true).count()
            };
        }
        self.prompt_vertical_column = None;
    }

    fn exit_prompt_history_browsing(&mut self) {
        self.prompt_history_index = None;
        self.prompt_history_draft = None;
    }

    fn move_prompt_cursor_to_visual_row(&mut self, layout: &PromptLayout, direction: i8) {
        self.reset_prompt_action();
        let target_row = if direction < 0 {
            layout.cursor_row.saturating_sub(1)
        } else {
            layout.cursor_row + 1
        };
        let target_column = self.prompt_vertical_column.unwrap_or(layout.cursor_column);
        let target_cursor = layout
            .cursor_positions
            .iter()
            .enumerate()
            .filter_map(|(index, (row, column))| (*row == target_row).then_some((index, *column)))
            .min_by_key(|(_, column)| column.abs_diff(target_column))
            .map(|(index, _)| index);
        if let Some(index) = target_cursor {
            self.cursor = self.snap_prompt_cursor_to_paste_marker(index, direction);
            self.prompt_vertical_column = Some(target_column);
            self.last_prompt_edit_was_word = false;
            self.reset_prompt_action();
        }
    }

    /// Places the prompt cursor at the grapheme boundary nearest the clicked input cell.
    fn place_prompt_cursor(&mut self, hit: EditorInputHit, mouse: MouseEvent) {
        if !hit.contains(mouse) {
            return;
        }
        let layout = layout_prompt_input(&self.prompt, self.cursor, hit.width);
        self.cursor = prompt_grapheme_at(&layout, hit, mouse);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.exit_prompt_history_browsing();
    }

    /// Places the prompt cursor at the clicked cell and starts a screen selection anchored there,
    /// so a drag extends it and a release without motion stays the plain click it was.
    fn begin_prompt_selection(&mut self, hit: EditorInputHit, mouse: MouseEvent) {
        self.place_prompt_cursor(hit, mouse);
        let anchor = self.cursor;
        self.prompt_selection = Some(PromptSelection {
            anchor,
            cursor: anchor,
            dragged: false,
        });
    }

    /// Extends the open prompt selection to the grapheme nearest the dragged input cell and reports
    /// whether the highlighted range changed.
    fn apply_prompt_selection_drag(&mut self, hit: EditorInputHit, mouse: MouseEvent) -> bool {
        if self.prompt_selection.is_none() {
            return false;
        }
        let layout = layout_prompt_input(&self.prompt, self.cursor, hit.width);
        let index = prompt_grapheme_at(&layout, hit, mouse);
        let selection = self
            .prompt_selection
            .as_mut()
            .expect("the prompt selection was checked above");
        let changed = selection.cursor != index;
        selection.cursor = index;
        selection.dragged = true;
        changed
    }

    /// Ends the prompt selection on a left release and returns the text copy-on-select copies.
    ///
    /// A release without a drag is the click that placed the cursor, so it drops the selection. A
    /// drag keeps its highlight after the copy, the way pi leaves a copied screen selection up, so
    /// Ctrl+X can copy it again when copy-on-select is off.
    fn apply_prompt_selection_release(&mut self) -> Option<String> {
        let selection = self.prompt_selection?;
        if !selection.dragged {
            self.prompt_selection = None;
            return None;
        }
        if !self.copy_on_select {
            return None;
        }
        self.selected_prompt_text()
            .filter(|text| !text.trim().is_empty())
    }

    /// The text between the prompt selection's ends, or `None` when they cover no grapheme.
    fn selected_prompt_text(&self) -> Option<String> {
        let selection = self.prompt_selection?;
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let (first, last) = selection.ordered();
        let first = first.min(graphemes.len());
        let last = last.min(graphemes.len());
        (first < last).then(|| graphemes[first..last].concat())
    }

    fn move_prompt_cursor_to_line_start(&mut self) {
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        self.cursor = graphemes[..cursor]
            .iter()
            .rposition(|grapheme| *grapheme == "\n")
            .map_or(0, |index| index + 1);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    fn move_prompt_cursor_to_line_end(&mut self) {
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        self.cursor = graphemes[cursor..]
            .iter()
            .position(|grapheme| *grapheme == "\n")
            .map_or(graphemes.len(), |offset| cursor + offset);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    fn move_prompt_cursor_word_left(&mut self) {
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        let target = prompt_word_cursor_left(&graphemes, cursor);
        self.cursor = self.snap_prompt_cursor_to_paste_marker(target, -1);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    fn move_prompt_cursor_word_right(&mut self) {
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        let target = prompt_word_cursor_right(&graphemes, cursor);
        self.cursor = self.snap_prompt_cursor_to_paste_marker(target, 1);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    fn move_prompt_cursor_left(&mut self) {
        let target = self.cursor.saturating_sub(1);
        self.cursor = self.snap_prompt_cursor_to_paste_marker(target, -1);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    fn move_prompt_cursor_right(&mut self) {
        let target = (self.cursor + 1).min(self.prompt.graphemes(true).count());
        self.cursor = self.snap_prompt_cursor_to_paste_marker(target, 1);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    fn jump_prompt_to_char(&mut self, target: &str, direction: PromptJumpDirection) {
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
        self.prompt_vertical_column = None;

        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        let mut line_starts = vec![0];
        for (index, grapheme) in graphemes.iter().enumerate() {
            if *grapheme == "\n" {
                line_starts.push(index + 1);
            }
        }
        let current_line = line_starts
            .partition_point(|start| *start <= cursor)
            .saturating_sub(1);

        let mut found = None;
        match direction {
            PromptJumpDirection::Forward => {
                for line_index in current_line..line_starts.len() {
                    let start = line_starts[line_index];
                    let end = line_starts
                        .get(line_index + 1)
                        .map_or(graphemes.len(), |next_start| next_start - 1);
                    let search_start = if line_index == current_line {
                        cursor.saturating_add(1).max(start)
                    } else {
                        start
                    };
                    if let Some(index) =
                        (search_start.min(end)..end).find(|index| graphemes[*index] == target)
                    {
                        found = Some(index);
                        break;
                    }
                }
            }
            PromptJumpDirection::Backward => {
                for line_index in (0..=current_line).rev() {
                    let start = line_starts[line_index];
                    let end = line_starts
                        .get(line_index + 1)
                        .map_or(graphemes.len(), |next_start| next_start - 1);
                    let search_end = if line_index == current_line {
                        cursor.min(end)
                    } else {
                        end
                    };
                    if let Some(index) = (start..search_end)
                        .rev()
                        .find(|index| graphemes[*index] == target)
                    {
                        found = Some(index);
                        break;
                    }
                }
            }
        }

        if let Some(index) = found {
            let snap_direction = match direction {
                PromptJumpDirection::Forward => 1,
                PromptJumpDirection::Backward => -1,
            };
            self.cursor = self.snap_prompt_cursor_to_paste_marker(index, snap_direction);
        }
    }

    fn delete_prompt_word_before_cursor(&mut self) {
        self.exit_prompt_history_browsing();
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.snap_prompt_cursor_to_paste_marker(self.cursor, -1);
        self.cursor = cursor;
        let start = prompt_word_cursor_left(&graphemes, cursor);
        self.kill_prompt_range(start, cursor, true);
    }

    fn delete_prompt_word_after_cursor(&mut self) {
        self.exit_prompt_history_browsing();
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.snap_prompt_cursor_to_paste_marker(self.cursor, 1);
        self.cursor = cursor;
        let end = prompt_word_cursor_right(&graphemes, cursor);
        self.kill_prompt_range(cursor, end, false);
    }

    fn delete_prompt_to_line_start(&mut self) {
        self.exit_prompt_history_browsing();
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        let (line_start, _) = prompt_line_bounds(&graphemes, cursor);
        if cursor > line_start {
            self.kill_prompt_range(line_start, cursor, true);
        } else if cursor > 0 {
            self.kill_prompt_range(cursor - 1, cursor, true);
        }
    }

    fn delete_prompt_to_line_end(&mut self) {
        self.exit_prompt_history_browsing();
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        let (_, line_end) = prompt_line_bounds(&graphemes, cursor);
        if cursor < line_end {
            self.kill_prompt_range(cursor, line_end, false);
        } else if line_end < graphemes.len() {
            self.kill_prompt_range(cursor, cursor + 1, false);
        }
    }

    fn kill_prompt_range(&mut self, start: usize, end: usize, prepend: bool) {
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let start = start.min(graphemes.len());
        let end = end.min(graphemes.len());
        if start >= end {
            return;
        }
        let mut byte_start = self
            .prompt
            .grapheme_indices(true)
            .nth(start)
            .map_or(self.prompt.len(), |(byte, _)| byte);
        let mut byte_end = self
            .prompt
            .grapheme_indices(true)
            .nth(end)
            .map_or(self.prompt.len(), |(byte, _)| byte);
        for marker in prompt_paste_marker_spans(&self.prompt, &self.prompt_pastes) {
            if marker.byte_start < byte_end && marker.byte_end > byte_start {
                byte_start = byte_start.min(marker.byte_start);
                byte_end = byte_end.max(marker.byte_end);
            }
        }
        if byte_start >= byte_end {
            return;
        }

        self.exit_prompt_history_browsing();
        let killed = self.prompt[byte_start..byte_end].to_owned();
        let accumulate = self.last_prompt_action == PromptAction::Kill;
        self.record_prompt_atomic_edit();
        self.prompt_kill_ring.kill(&killed, prepend, accumulate);
        let cursor = self.prompt[..byte_start].graphemes(true).count();
        self.prompt.replace_range(byte_start..byte_end, "");
        self.cursor = cursor;
        self.last_prompt_action = PromptAction::Kill;
    }

    fn yank_prompt_kill(&mut self) {
        let Some(killed) = self.prompt_kill_ring.newest().map(str::to_owned) else {
            return;
        };
        self.exit_prompt_history_browsing();
        self.record_prompt_atomic_edit();
        let byte = self
            .prompt
            .grapheme_indices(true)
            .nth(self.cursor)
            .map_or(self.prompt.len(), |(byte, _)| byte);
        let byte_end = byte + killed.len();
        self.prompt.insert_str(byte, &killed);
        self.cursor = self.prompt[..byte_end].graphemes(true).count();
        self.last_prompt_action = PromptAction::Yank;
        self.prompt_yank_byte_range = Some((byte, byte_end));
    }

    fn yank_pop_prompt_kill(&mut self) {
        if self.last_prompt_action != PromptAction::Yank || self.prompt_kill_ring.len() <= 1 {
            return;
        }
        let Some(previous) = self.prompt_kill_ring.newest().map(str::to_owned) else {
            return;
        };
        let Some((byte_start, byte_end)) = self.prompt_yank_byte_range else {
            return;
        };
        if self.prompt.get(byte_start..byte_end) != Some(previous.as_str()) {
            return;
        }

        self.record_prompt_atomic_edit();
        self.prompt.replace_range(byte_start..byte_end, "");
        self.prompt_kill_ring.rotate();
        let Some(next) = self.prompt_kill_ring.newest().map(str::to_owned) else {
            return;
        };
        self.prompt.insert_str(byte_start, &next);
        let byte_end = byte_start + next.len();
        self.cursor = self.prompt[..byte_end].graphemes(true).count();
        self.last_prompt_action = PromptAction::Yank;
        self.prompt_yank_byte_range = Some((byte_start, byte_end));
    }

    fn insert_char(&mut self, ch: char) {
        self.record_prompt_character_edit(ch);
        self.exit_prompt_history_browsing();
        let byte = self
            .prompt
            .grapheme_indices(true)
            .nth(self.cursor)
            .map(|(byte, _)| byte)
            .unwrap_or(self.prompt.len());
        self.prompt.insert(byte, ch);
        self.cursor = self.prompt[..byte + ch.len_utf8()].graphemes(true).count();
    }

    fn delete_before_cursor(&mut self) {
        self.exit_prompt_history_browsing();
        self.reset_prompt_action();
        if self.cursor == 0 {
            return;
        }
        let byte_cursor = self.prompt_cursor_byte();
        if let Some(marker) = prompt_paste_marker_spans(&self.prompt, &self.prompt_pastes)
            .into_iter()
            .find(|marker| marker.byte_start < byte_cursor && byte_cursor <= marker.byte_end)
        {
            self.delete_prompt_paste_marker_backward(marker);
            return;
        }
        let grapheme_starts = self
            .prompt
            .grapheme_indices(true)
            .map(|(byte, _)| byte)
            .collect::<Vec<_>>();
        let cursor = self.cursor.min(grapheme_starts.len());
        let Some(&start) = cursor
            .checked_sub(1)
            .and_then(|index| grapheme_starts.get(index))
        else {
            return;
        };
        self.record_prompt_atomic_edit();
        let end = grapheme_starts
            .get(cursor)
            .copied()
            .unwrap_or(self.prompt.len());
        self.prompt.replace_range(start..end, "");
        self.cursor = self.prompt[..start].graphemes(true).count();
    }

    fn delete_at_cursor(&mut self) {
        self.exit_prompt_history_browsing();
        self.reset_prompt_action();
        let byte_cursor = self.prompt_cursor_byte();
        if let Some(marker) = prompt_paste_marker_spans(&self.prompt, &self.prompt_pastes)
            .into_iter()
            .find(|marker| marker.byte_start <= byte_cursor && byte_cursor < marker.byte_end)
        {
            self.record_prompt_atomic_edit();
            self.prompt
                .replace_range(marker.byte_start..marker.byte_end, "");
            self.cursor = self.prompt_cursor_at_byte(marker.byte_start);
            return;
        }
        let grapheme_starts = self
            .prompt
            .grapheme_indices(true)
            .map(|(byte, _)| byte)
            .collect::<Vec<_>>();
        let Some(&start) = grapheme_starts.get(self.cursor) else {
            return;
        };
        self.record_prompt_atomic_edit();
        let end = grapheme_starts
            .get(self.cursor + 1)
            .copied()
            .unwrap_or(self.prompt.len());
        self.prompt.replace_range(start..end, "");
    }

    fn delete_prompt_paste_marker_backward(&mut self, marker: PromptPasteMarker) {
        self.record_prompt_atomic_edit();
        let prefix = self.prompt[..marker.byte_start].to_owned();
        let suffix = self.prompt[marker.byte_end..].to_owned();

        self.prompt_pastes.remove(&marker.id);
        let mut renumbered_pastes = BTreeMap::new();
        for (id, contents) in std::mem::take(&mut self.prompt_pastes) {
            let shifted_id = if id > marker.id { id - 1 } else { id };
            renumbered_pastes.insert(shifted_id, contents);
        }
        self.prompt_pastes = renumbered_pastes;
        self.prompt_paste_counter = self.prompt_paste_counter.saturating_sub(1);

        let prefix = renumber_prompt_paste_markers(&prefix, marker.id);
        let suffix = renumber_prompt_paste_markers(&suffix, marker.id);
        self.prompt = format!("{prefix}{suffix}");
        self.cursor = prefix.graphemes(true).count();
    }

    fn insert_interaction_char(&mut self, ch: char) {
        let byte = self
            .interaction_input
            .grapheme_indices(true)
            .nth(self.interaction_cursor)
            .map(|(byte, _)| byte)
            .unwrap_or(self.interaction_input.len());
        self.interaction_input.insert(byte, ch);
        self.interaction_cursor = self.interaction_input[..byte + ch.len_utf8()]
            .graphemes(true)
            .count();
        self.interaction_vertical_column = None;
    }

    fn move_interaction_cursor_to_visual_row(&mut self, layout: &PromptLayout, direction: i8) {
        let target_row = if direction < 0 {
            layout.cursor_row.saturating_sub(1)
        } else {
            layout.cursor_row + 1
        };
        let target_column = self
            .interaction_vertical_column
            .unwrap_or(layout.cursor_column);
        let target_cursor = layout
            .cursor_positions
            .iter()
            .enumerate()
            .filter_map(|(index, (row, column))| (*row == target_row).then_some((index, *column)))
            .min_by_key(|(_, column)| column.abs_diff(target_column))
            .map(|(index, _)| index);
        if let Some(index) = target_cursor {
            self.interaction_cursor = index;
            self.interaction_vertical_column = Some(target_column);
        }
    }

    fn move_interaction_cursor_to_line_boundary(&mut self, to_start: bool) {
        let graphemes = self.interaction_input.graphemes(true).collect::<Vec<_>>();
        let cursor = self.interaction_cursor.min(graphemes.len());
        self.interaction_cursor = if to_start {
            graphemes[..cursor]
                .iter()
                .rposition(|grapheme| *grapheme == "\n")
                .map_or(0, |index| index + 1)
        } else {
            graphemes[cursor..]
                .iter()
                .position(|grapheme| *grapheme == "\n")
                .map_or(graphemes.len(), |offset| cursor + offset)
        };
        self.interaction_vertical_column = None;
    }

    fn insert_prompt_paste(&mut self, raw_text: &str) {
        self.exit_prompt_history_browsing();
        self.record_prompt_atomic_edit();
        let mut pasted = normalize_bracketed_paste(raw_text);
        if pasted.is_empty() {
            return;
        }

        let byte = self
            .prompt
            .grapheme_indices(true)
            .nth(self.cursor)
            .map_or(self.prompt.len(), |(byte, _)| byte);
        let previous_char_is_word = self.prompt[..byte]
            .rsplit('\n')
            .next()
            .and_then(|line| line.chars().next_back())
            .is_some_and(is_ascii_word_character);
        if (pasted.starts_with('/') || pasted.starts_with('~') || pasted.starts_with('.'))
            && previous_char_is_word
        {
            pasted.insert(0, ' ');
        }

        let line_count = pasted.split('\n').count();
        let char_count = pasted.encode_utf16().count();
        if line_count > 10 || char_count > 1000 {
            let id = self.prompt_paste_counter.saturating_add(1);
            self.prompt_paste_counter = id;
            self.prompt_pastes.insert(id, Arc::from(pasted));
            pasted = if line_count > 10 {
                format!("[paste #{id} +{line_count} lines]")
            } else {
                format!("[paste #{id} {char_count} chars]")
            };
        }

        self.prompt.insert_str(byte, &pasted);
        self.cursor = self.prompt[..byte + pasted.len()].graphemes(true).count();
    }

    fn delete_interaction_before_cursor(&mut self) {
        if self.interaction_cursor == 0 {
            return;
        }
        let graphemes = self
            .interaction_input
            .grapheme_indices(true)
            .collect::<Vec<_>>();
        let cursor = self.interaction_cursor.min(graphemes.len());
        let Some(&(start, _)) = cursor.checked_sub(1).and_then(|index| graphemes.get(index)) else {
            return;
        };
        let end = graphemes
            .get(cursor)
            .map_or(self.interaction_input.len(), |(byte, _)| *byte);
        self.interaction_input.replace_range(start..end, "");
        self.interaction_cursor = self.interaction_input[..start].graphemes(true).count();
        self.interaction_vertical_column = None;
    }

    fn delete_interaction_at_cursor(&mut self) {
        let start = self
            .interaction_input
            .grapheme_indices(true)
            .nth(self.interaction_cursor)
            .map(|(i, _)| i);
        let end = self
            .interaction_input
            .grapheme_indices(true)
            .nth(self.interaction_cursor + 1)
            .map(|(i, _)| i)
            .unwrap_or(self.interaction_input.len());
        if let Some(start) = start {
            self.interaction_input.replace_range(start..end, "");
            self.interaction_vertical_column = None;
        }
    }
}

struct TerminalSession {
    terminal_io: TerminalIo,
}

#[derive(Clone)]
struct TerminalIo(Arc<Mutex<TerminalState>>);

#[derive(Default)]
struct TerminalState {
    restored: bool,
    tui_mode: preferences::TuiMode,
    /// Row history for `tuiMode=regular`; unused in fullscreen mode.
    main_screen: main_screen::MainScreenRenderer,
    terminal_focused: bool,
    keyboard_enhancement_pushed: bool,
    modify_other_keys_active: bool,
    // Bumped whenever the alternate screen is entered or left, so the frame
    // loop knows the terminal no longer shows the previous frame.
    generation: u64,
    // The OSC 7501 status, window title, and OSC 9;4 progress the terminal was
    // told last. They outlive the alternate screen, so the session clears and
    // re-reports them.
    program_status: ProgramStatusReporter,
}

impl TerminalIo {
    fn lock(&self) -> MutexGuard<'_, TerminalState> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn generation(&self) -> u64 {
        self.lock().generation
    }

    fn tui_mode(&self) -> preferences::TuiMode {
        self.lock().tui_mode
    }

    fn is_terminal_focused(&self) -> bool {
        self.lock().terminal_focused
    }

    fn set_terminal_focused(&self, focused: bool) {
        self.lock().terminal_focused = focused;
    }

    fn restore(&self) {
        let mut state = self.lock();
        if !state.restored {
            state.restored = true;
            let program_status = state.program_status.clear();
            if state.tui_mode == preferences::TuiMode::Regular {
                // Leave the shell prompt below the last main-screen frame. The
                // frame itself stays on screen and in scrollback.
                let finish = state.main_screen.finish();
                if !finish.is_empty() {
                    let mut stdout = io::stdout();
                    let _ = stdout.write_all(finish.as_bytes());
                    let _ = stdout.flush();
                }
            }
            restore_terminal(
                state.tui_mode,
                state.keyboard_enhancement_pushed,
                state.modify_other_keys_active,
                &program_status,
            );
            state.generation = state.generation.wrapping_add(1);
        }
    }
}

/// The mouse tracking modes fullscreen leaves on after crossterm's `EnableMouseCapture` outside a
/// terminal multiplexer: all-motion tracking (1003) reports every pointer move, which the hover
/// needs, while button-event tracking (1002) still reports drags and the wheel.
#[cfg(any(unix, test))]
const MOUSE_TRACKING_ALL_MOTION: &str = "\x1b[?1003h\x1b[?1002h";

/// The modes inside a terminal multiplexer, which forwards pointer reports to its own panes: button
/// drags and the wheel stay, and all-motion tracking stays off so pointing the mouse reports
/// nothing.
#[cfg(any(unix, test))]
const MOUSE_TRACKING_BUTTON_MOTION: &str = "\x1b[?1003l\x1b[?1002h";

/// The exit sequence that turns all-motion tracking off again before `DisableMouseCapture` drops
/// the remaining mouse modes.
#[cfg(any(unix, test))]
const MOUSE_TRACKING_OFF: &str = "\x1b[?1003l";

/// The mouse tracking sequence fullscreen writes after crossterm's `EnableMouseCapture`.
///
/// A bare terminal reports every pointer move (1003), which the scrollbar hover follows. Pi keeps
/// 1002 only under `tmux`, `zellij`, and `screen`, where every report is forwarded through the
/// multiplexer; this mirrors that choice.
#[cfg(any(unix, test))]
fn mouse_tracking_sequence(tmux: bool, zellij: bool, sty: bool, term: &str) -> &'static str {
    let multiplexed =
        tmux || zellij || sty || term.starts_with("tmux") || term.starts_with("screen");
    if multiplexed {
        MOUSE_TRACKING_BUTTON_MOTION
    } else {
        MOUSE_TRACKING_ALL_MOTION
    }
}

#[cfg(unix)]
fn terminal_mouse_tracking_sequence() -> &'static str {
    mouse_tracking_sequence(
        env::var_os("TMUX").is_some(),
        env::var_os("ZELLIJ").is_some(),
        env::var_os("STY").is_some(),
        &env::var("TERM").unwrap_or_default().to_ascii_lowercase(),
    )
}

impl TerminalSession {
    fn enter(tui_mode: preferences::TuiMode) -> Result<Self> {
        terminal::enable_raw_mode().context("enable terminal raw mode")?;
        let session = Self {
            terminal_io: TerminalIo(Arc::new(Mutex::new(TerminalState {
                tui_mode,
                ..TerminalState::default()
            }))),
        };
        if let Err(error) = session.enter_modes() {
            session.terminal_io.restore();
            return Err(error);
        }
        Ok(session)
    }

    fn reenter(&self) -> Result<()> {
        terminal::enable_raw_mode().context("enable terminal raw mode")?;
        if let Err(error) = self.enter_modes() {
            self.terminal_io.restore();
            return Err(error);
        }
        Ok(())
    }

    fn enter_modes(&self) -> Result<()> {
        let mut stdout = io::stdout();
        #[cfg(unix)]
        let mut keyboard_enhancement_pushed = false;
        #[cfg(not(unix))]
        let keyboard_enhancement_pushed = false;
        #[cfg(unix)]
        let mut modify_other_keys_active = false;
        #[cfg(not(unix))]
        let modify_other_keys_active = false;
        // Crossterm only emits Event::Paste after bracketed paste mode is enabled.
        // Without it, a multi-line clipboard paste can arrive as ordinary keys,
        // where Enter would submit the prompt one line at a time.
        let tui_mode = self.terminal_io.tui_mode();
        let show_hardware_cursor = preferences::current().show_hardware_cursor;
        // The main screen keeps scrollback, so regular mode never enters the
        // alternate screen and never captures the mouse; the terminal's own
        // wheel scrolling moves the scrollback instead. It always hides the
        // hardware cursor because `draw` paints the fake cursor into the frame.
        let enter_result = if tui_mode == preferences::TuiMode::Regular {
            execute!(stdout, Hide, EnableBracketedPaste, Print("\x1b[?1004h"))
        } else {
            match show_hardware_cursor {
                true => {
                    execute!(
                        stdout,
                        EnterAlternateScreen,
                        EnableBracketedPaste,
                        EnableMouseCapture,
                        Print("\x1b[?1004h")
                    )
                }
                false => {
                    execute!(
                        stdout,
                        EnterAlternateScreen,
                        Hide,
                        EnableBracketedPaste,
                        EnableMouseCapture,
                        Print("\x1b[?1004h")
                    )
                }
            }
        };
        if let Err(error) = enter_result {
            restore_terminal(
                tui_mode,
                keyboard_enhancement_pushed,
                modify_other_keys_active,
                &[],
            );
            return Err(error).context("enter alternate screen");
        }
        #[cfg(unix)]
        {
            // Keep Shift modifiers intact for existing TUI key bindings while
            // requesting unambiguous keys and press/repeat/release event kinds.
            // Kitty terminals ignore unsupported progressive-enhancement flags.
            if let Err(error) = execute!(
                stdout,
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                )
            ) {
                restore_terminal(tui_mode, false, modify_other_keys_active, &[]);
                return Err(error).context("enable enhanced terminal keyboard input");
            }
            keyboard_enhancement_pushed = true;
            // Crossterm's query uses the same Kitty flags reply + DA sentinel as
            // Pi, while retaining unrelated input events in its event reader.
            // Query after pushing so a supported terminal reports the active
            // flags. Fall back to xterm modifyOtherKeys only when the query
            // confirms Kitty is unsupported; a timeout leaves input mode alone.
            if matches!(terminal::supports_keyboard_enhancement(), Ok(false)) {
                if let Err(error) = execute!(stdout, Print("\x1b[>4;2m")) {
                    restore_terminal(tui_mode, keyboard_enhancement_pushed, false, &[]);
                    return Err(error).context("enable modifyOtherKeys fallback");
                }
                modify_other_keys_active = true;
            }
        }
        #[cfg(unix)]
        // EnableMouseCapture turns on normal tracking (1000), button-event tracking (1002) and
        // all-motion tracking (1003). Fullscreen keeps drag and wheel reports and adds every
        // pointer move outside a multiplexer, which is what the scrollbar hover reads; inside one
        // the tracking stops at button drags, because a multiplexer forwards each report to its
        // own panes. Main-screen mode leaves the mouse to the terminal so its wheel and selection
        // operate on the scrollback.
        if tui_mode == preferences::TuiMode::Fullscreen
            && let Err(error) = execute!(stdout, Print(terminal_mouse_tracking_sequence()))
        {
            restore_terminal(
                tui_mode,
                keyboard_enhancement_pushed,
                modify_other_keys_active,
                &[],
            );
            return Err(error).context("enable pointer-motion tracking for the scrollbar hover");
        }
        let mut state = self.terminal_io.lock();
        state.restored = false;
        state.terminal_focused = true;
        state.keyboard_enhancement_pushed = keyboard_enhancement_pushed;
        state.modify_other_keys_active = modify_other_keys_active;
        state.generation = state.generation.wrapping_add(1);
        // Suspend and the external editor release the terminal, which clears the
        // status and title; report them again now that the screen is ours.
        for sequence in state.program_status.replay() {
            write!(stdout, "{sequence}").context("report terminal program status")?;
        }
        stdout.flush().context("flush terminal program status")?;
        Ok(())
    }

    fn terminal_io(&self) -> TerminalIo {
        self.terminal_io.clone()
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.terminal_io.restore();
    }
}

fn restore_terminal(
    tui_mode: preferences::TuiMode,
    _keyboard_enhancement_pushed: bool,
    modify_other_keys_active: bool,
    program_status: &[String],
) {
    let mut stdout = io::stdout();
    // Restore each terminal mode independently so one failed escape write does
    // not prevent the remaining best-effort cleanup actions.
    // The program status and title are terminal state rather than screen content,
    // so they are cleared here: leaving them behind would keep a stale "working"
    // marker in the tab and tmux titles after the TUI is gone.
    for sequence in program_status {
        let _ = write!(stdout, "{sequence}");
    }
    let _ = write!(stdout, "\x1b[?1004l");
    let _ = execute!(stdout, DisableBracketedPaste);
    if tui_mode == preferences::TuiMode::Fullscreen {
        // `DisableMouseCapture` already turns 1003 off; writing it first keeps the terminal from
        // reporting every pointer move even if the remaining mouse modes outlive a failed restore.
        #[cfg(unix)]
        let _ = execute!(stdout, Print(MOUSE_TRACKING_OFF));
        let _ = execute!(stdout, DisableMouseCapture);
    }
    #[cfg(unix)]
    if _keyboard_enhancement_pushed {
        // Pop before leaving the alternate screen; Kitty stores these flags
        // per screen and this preserves the terminal's previous state.
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
    }
    if modify_other_keys_active {
        let _ = execute!(stdout, Print("\x1b[>4;0m"));
    }
    let _ = execute!(stdout, ResetColor);
    let _ = execute!(stdout, Show);
    if tui_mode == preferences::TuiMode::Fullscreen {
        let _ = execute!(stdout, LeaveAlternateScreen);
    }
    let _ = stdout.flush();
    let _ = terminal::disable_raw_mode();
}

/// The text a fullscreen exit prints after leaving the alternate screen.
fn fullscreen_exit_output_text(
    output: preferences::FullscreenExitOutput,
    transcript: Option<&str>,
    session_id: Option<&str>,
) -> String {
    match output {
        preferences::FullscreenExitOutput::Transcript => transcript.unwrap_or_default().to_owned(),
        preferences::FullscreenExitOutput::ResumeHint => match session_id {
            Some(session_id) => format!("To resume this session: vanora --resume {session_id}"),
            None => "To resume a session: vanora --resume <session-id>".to_owned(),
        },
    }
}

/// The most document rows a fullscreen exit prints. A conversation can be thousands of rows, and
/// the exit dump only has to leave the tail in the terminal's scrollback.
const FULLSCREEN_EXIT_MAX_ROWS: usize = 200;

/// Render the active tab's transcript as ANSI rows for the fullscreen exit dump.
///
/// At most `FULLSCREEN_EXIT_MAX_ROWS` document rows are rendered: the dump keeps the end of the
/// conversation, where the work that just finished is, and a one-row notice says how many rows
/// before it were left out. A transcript that fits is rendered whole, notice-free.
fn fullscreen_transcript_ansi(app: &App, width: u16) -> Vec<String> {
    const CHUNK_ROWS: usize = 512;
    let width = width.max(1);
    let output_padding = app.output_pad.min(1);
    let output_width = usize::from(width).saturating_sub(output_padding * 2).max(1);
    let tool_details_key = app.keymap.current().display_keys(keymap::TOOLS_EXPAND);
    let request = TranscriptRenderRequest {
        expanded: &app.expanded_tool_details,
        all_tool_details_expanded: app.all_tool_details_expanded,
        focused: app.focused_tool_detail_id(),
        width: output_width,
        workspace_root: app.workspace_root.as_deref(),
        hide_thinking: !app.show_thinking_blocks,
        toggled_thinking: &app.toggled_thinking_runs,
        summary_cards_expanded: app.summary_cards_expanded,
        toggled_summary_cards: &app.toggled_summary_cards,
        tool_details_key: &tool_details_key,
    };
    let mut document_prefix = widgets::header::header(app);
    document_prefix.push(widgets::progress::progress_summary(app));
    // The rows printed on exit stay in the scrollback, so they are laid out at the width asked
    // for even when the frame loop was holding a layout through a resize.
    app.transcript.hold_layout_width(false);
    app.transcript.with_rendered(&request, |rendered| {
        let lines = TranscriptLines::with_cached(document_prefix, rendered, Vec::new());
        let total = lines.line_count();
        let omitted = total.saturating_sub(FULLSCREEN_EXIT_MAX_ROWS);
        let mut rows = Vec::with_capacity(total.min(FULLSCREEN_EXIT_MAX_ROWS) + 1);
        if omitted > 0 {
            rows.push(format!("[{omitted} earlier rows omitted]"));
        }
        let mut offset = omitted;
        while offset < total {
            let chunk_rows = (total - offset).min(CHUNK_ROWS);
            let height = u16::try_from(chunk_rows).unwrap_or(u16::MAX).max(1);
            let backend = ratatui::backend::TestBackend::new(width, height);
            let Some(mut terminal) = Terminal::new(backend).ok() else {
                return Vec::new();
            };
            if terminal
                .draw(|frame| {
                    for row in 0..chunk_rows {
                        let document_line = offset + row;
                        let pad = lines.row_pad(document_line, output_padding);
                        let mut line = lines.line(document_line).clone();
                        if pad > 0 {
                            line.spans
                                .insert(0, text::span(Style::default(), " ".repeat(pad)));
                        }
                        paint_line(frame, row, line);
                    }
                })
                .is_err()
            {
                return Vec::new();
            }
            rows.extend(main_screen::buffer_to_lines(terminal.backend().buffer()));
            offset += chunk_rows;
        }
        while rows.last().is_some_and(|row| row.is_empty()) {
            rows.pop();
        }
        rows
    })
}

/// pi's shutdown line: the exact local command that resumes the active session.
fn exit_resume_hint(session_id: Option<&str>) -> Option<String> {
    session_id.map(|session_id| format!("To resume this session: vanora --resume {session_id}"))
}

fn print_resume_hint(session_id: Option<&str>) {
    let Some(hint) = exit_resume_hint(session_id) else {
        return;
    };
    let mut stdout = io::stdout();
    let _ = stdout.write_all(hint.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

/// Print the configured fullscreen exit output. The caller must already have
/// left the alternate screen.
fn print_fullscreen_exit_output(app: &App, session_id: Option<&str>, width: u16) {
    let output = preferences::current().fullscreen_exit_output;
    let transcript = (output == preferences::FullscreenExitOutput::Transcript)
        .then(|| fullscreen_transcript_ansi(app, width).join("\n"));
    let text = fullscreen_exit_output_text(output, transcript.as_deref(), session_id);
    if text.is_empty() {
        return;
    }
    let mut stdout = io::stdout();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

fn external_editor_command() -> String {
    env::var("VISUAL")
        .ok()
        .filter(|command| !command.trim().is_empty())
        .or_else(|| {
            env::var("EDITOR")
                .ok()
                .filter(|command| !command.trim().is_empty())
        })
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "notepad".to_owned()
            } else {
                "nano".to_owned()
            }
        })
}

fn external_editor_status(command: &str, path: &Path) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        // `cmd` does not read the C runtime's escapes: with `/s /c` it drops
        // the first and last quote of the rest of its command line and runs
        // what is between them verbatim. Rust's quoting would have turned the
        // path's quotes into `\"`, which reached the editor as part of the
        // file name and split a path with a space in two.
        let shell = env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        std::process::Command::new(shell)
            .raw_arg(format!("/d /s /c \"{command} \"{}\"\"", path.display()))
            .status()
    }
    #[cfg(not(windows))]
    {
        let mut parts = command.split_whitespace();
        let program = parts.next().unwrap_or(command);
        std::process::Command::new(program)
            .args(parts)
            .arg(path)
            .status()
    }
}

fn run_external_editor(app: &mut App, terminal: &TerminalSession) -> bool {
    if !prompt_editor_active(app) {
        app.status = "External editor is available while editing the prompt".to_owned();
        return false;
    }
    let command = external_editor_command();
    let directory = env::temp_dir().join(format!(
        "vanora-editor-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    ));
    let path = directory.join("prompt.md");
    let original = app.expanded_prompt();
    if let Err(error) =
        std::fs::create_dir_all(&directory).and_then(|()| std::fs::write(&path, &original))
    {
        app.status = format!("Could not prepare the external editor: {error}");
        return false;
    }

    terminal.terminal_io().restore();
    let mut stdout = io::stdout();
    let _ = writeln!(
        stdout,
        "Launching external editor: {command}\nVanora will resume when the editor exits."
    );
    let _ = stdout.flush();
    let status = external_editor_status(&command, &path);
    let reenter = terminal.reenter();
    let result = if let Err(error) = reenter {
        Err(format!(
            "Could not restore the terminal after the editor: {error:#}"
        ))
    } else {
        match status {
            Ok(status) if status.success() => match std::fs::read_to_string(&path) {
                Ok(content) => Ok(Some(content)),
                Err(error) => Err(format!("Could not read the edited prompt: {error}")),
            },
            Ok(status) => Err(format!(
                "External editor exited with {status}; prompt unchanged"
            )),
            Err(error) => Err(format!(
                "Could not launch external editor {command:?}: {error}"
            )),
        }
    };
    let _ = std::fs::remove_dir_all(&directory);

    match result {
        Ok(Some(content)) => {
            let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
            let content = content.strip_suffix('\n').unwrap_or(content);
            if content == original {
                app.status = "No prompt changes from external editor".to_owned();
                false
            } else {
                app.set_prompt(content.to_owned());
                app.status = "Updated prompt from external editor".to_owned();
                true
            }
        }
        Ok(None) => false,
        Err(message) => {
            app.status = message;
            false
        }
    }
}

struct TerminationSignal {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    hangup: tokio::signal::unix::Signal,
    #[cfg(unix)]
    quit: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    ctrl_close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    ctrl_logoff: tokio::signal::windows::CtrlLogoff,
    #[cfg(windows)]
    ctrl_shutdown: tokio::signal::windows::CtrlShutdown,
}

impl TerminationSignal {
    fn new() -> Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self {
                interrupt:
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                        .context("listen for SIGINT")?,
                terminate:
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .context("listen for SIGTERM")?,
                hangup: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
                    .context("listen for SIGHUP")?,
                quit: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::quit())
                    .context("listen for SIGQUIT")?,
            })
        }
        #[cfg(not(unix))]
        {
            #[cfg(windows)]
            {
                Ok(Self {
                    ctrl_c: tokio::signal::windows::ctrl_c().context("listen for Ctrl+C")?,
                    ctrl_break: tokio::signal::windows::ctrl_break()
                        .context("listen for Ctrl+Break")?,
                    ctrl_close: tokio::signal::windows::ctrl_close()
                        .context("listen for console close")?,
                    ctrl_logoff: tokio::signal::windows::ctrl_logoff()
                        .context("listen for logoff")?,
                    ctrl_shutdown: tokio::signal::windows::ctrl_shutdown()
                        .context("listen for system shutdown")?,
                })
            }
            #[cfg(not(windows))]
            {
                Ok(Self {})
            }
        }
    }

    async fn wait(mut self) -> Result<i32> {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.interrupt.recv() => Ok(130),
                _ = self.terminate.recv() => Ok(143),
                _ = self.hangup.recv() => Ok(129),
                _ = self.quit.recv() => Ok(131),
            }
        }
        #[cfg(windows)]
        {
            tokio::select! {
                _ = self.ctrl_c.recv() => Ok(130),
                _ = self.ctrl_break.recv() => Ok(131),
                _ = self.ctrl_close.recv() => Ok(1),
                _ = self.ctrl_logoff.recv() => Ok(1),
                _ = self.ctrl_shutdown.recv() => Ok(1),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            tokio::signal::ctrl_c()
                .await
                .context("listen for Ctrl+C")
                .map(|()| 130)
        }
    }
}

/// The terminal events one loop iteration applies.
///
/// The startup palette bytes come first, then whatever a handler put back, then the events the
/// terminal already delivered. A key burst is drained as one batch so the loop applies the keys
/// that arrived before it paints once: pi reads a block of stdin and renders the result, and a
/// slow paint must not leave keys waiting in the tty after the user released the key. A pointer
/// drag is folded into its newest sample because the handlers place the pointer by position, and
/// a run of resizes into the last size for the same reason.
fn drain_terminal_events(
    deferred: &mut VecDeque<Event>,
    pending_input: &mut VecDeque<u8>,
    terminal_rx: &std::sync::mpsc::Receiver<Event>,
) -> Result<Vec<Event>> {
    let mut events = Vec::new();
    while let Some(event) = pending_input_event(pending_input) {
        let key = is_key_press(&event);
        events.push(event);
        if !key || events.len() >= MAX_DRAINED_KEY_EVENTS {
            return Ok(events);
        }
    }
    while let Some(event) = deferred.pop_front() {
        let key = is_key_press(&event);
        events.push(event);
        if !key || events.len() >= MAX_DRAINED_KEY_EVENTS {
            return Ok(events);
        }
    }
    while events.len() < MAX_DRAINED_KEY_EVENTS {
        let Ok(event) = terminal_rx.try_recv() else {
            break;
        };
        // A pointer that reports every cell would otherwise queue one frame per sample: a drag
        // would trail the pointer and keep moving after the button is released. The handlers
        // place the pointer by position, so only the newest sample is worth painting. A window
        // being resized reports every size it passes through, and each one lays the whole
        // transcript out again at its width, so only the size the terminal ends on is applied.
        if is_pointer_motion(&event) || matches!(event, Event::Resize(..)) {
            let mut latest = event;
            for _ in 0..MAX_COALESCED_EVENTS {
                let Ok(pending) = terminal_rx.try_recv() else {
                    break;
                };
                match coalesce_repeated_event(&latest, pending) {
                    Ok(newest) => latest = newest,
                    Err(queued_event) => {
                        deferred.push_front(queued_event);
                        break;
                    }
                }
            }
            events.push(latest);
            break;
        }
        let key = is_key_press(&event);
        events.push(event);
        if !key {
            break;
        }
    }
    Ok(events)
}

/// The most key presses one loop iteration applies before it paints.
const MAX_DRAINED_KEY_EVENTS: usize = 64;

/// Whether `event` is a key the prompt or a picker applies.
fn is_key_press(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(key) if matches!(key.kind, crossterm::event::KeyEventKind::Press | crossterm::event::KeyEventKind::Repeat)
    )
}

/// The most motion samples or resizes one loop iteration folds into a single paint.
const MAX_COALESCED_EVENTS: usize = 256;

/// Whether `event` moves the pointer without changing the buttons or the wheel.
fn is_pointer_motion(event: &Event) -> bool {
    matches!(
        event,
        Event::Mouse(mouse)
            if matches!(
                mouse.kind,
                MouseEventKind::Moved | MouseEventKind::Drag(MouseButton::Left)
            )
    )
}

/// Folds one waiting event into a batch of pointer motion or of resizes.
///
/// The newest motion sample replaces the one the batch kept, so a drag that reported ten cells
/// ends on the tenth, and the newest size replaces an older one. Any other event ends the batch and
/// goes back to the caller, which queues it for the next iteration: a press, a release, a key, or a
/// wheel step all change something the dropped samples could not.
fn coalesce_repeated_event(latest: &Event, pending: Event) -> std::result::Result<Event, Event> {
    let same_kind = if is_pointer_motion(latest) {
        is_pointer_motion(&pending)
    } else {
        matches!(latest, Event::Resize(..)) && matches!(pending, Event::Resize(..))
    };
    if same_kind { Ok(pending) } else { Err(pending) }
}

/// Turn bytes cached by the startup palette query back into the keys they
/// encode, so a key pressed while the terminal answered is not swallowed.
fn pending_input_event(pending: &mut VecDeque<u8>) -> Option<Event> {
    let first = *pending.front()?;
    let key = match first {
        b'\r' | b'\n' => {
            pending.pop_front();
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
        }
        b'\t' => {
            pending.pop_front();
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)
        }
        0x7f => {
            pending.pop_front();
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
        }
        0x1b => {
            pending.pop_front();
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
        }
        0x00 => {
            pending.pop_front();
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL)
        }
        0x01..=0x1a => {
            pending.pop_front();
            KeyEvent::new(
                KeyCode::Char(char::from(b'a' + first - 1)),
                KeyModifiers::CONTROL,
            )
        }
        0x1c..=0x1f => {
            pending.pop_front();
            KeyEvent::new(
                KeyCode::Char(char::from(b'4' + first - 0x1c)),
                KeyModifiers::CONTROL,
            )
        }
        _ => {
            let width = utf8_char_width(first);
            if pending.len() < width {
                pending.clear();
                return Some(Event::Key(KeyEvent::new(
                    KeyCode::Char('\u{FFFD}'),
                    KeyModifiers::NONE,
                )));
            }
            let bytes = pending.iter().copied().take(width).collect::<Vec<_>>();
            let decoded = std::str::from_utf8(&bytes).ok();
            for _ in 0..width {
                pending.pop_front();
            }
            let character = decoded
                .and_then(|text| text.chars().next())
                .unwrap_or('\u{FFFD}');
            let modifiers = if character.is_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            KeyEvent::new(KeyCode::Char(character), modifiers)
        }
    };
    Some(Event::Key(key))
}

fn utf8_char_width(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if (0xc0..=0xdf).contains(&first) {
        2
    } else if (0xe0..=0xef).contains(&first) {
        3
    } else if (0xf0..=0xf7).contains(&first) {
        4
    } else {
        1
    }
}

/// Run the interactive terminal frontend with the process arguments.
fn split_model_patterns(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .map(str::to_owned)
        .collect()
}

/// What startup does about project plugin trust before any tab loads plugins.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProjectTrustDecision {
    Prompt,
    Trust,
    Skip,
}

/// Decide the startup trust action. The CLI flags and a non-interactive
/// terminal take precedence over `defaultProjectTrust`.
fn project_trust_decision(
    mode: preferences::ProjectTrustMode,
    interactive: bool,
    trust_project: bool,
    no_plugins: bool,
) -> ProjectTrustDecision {
    if no_plugins {
        return ProjectTrustDecision::Skip;
    }
    if trust_project {
        return ProjectTrustDecision::Trust;
    }
    if !interactive {
        return ProjectTrustDecision::Skip;
    }
    match mode {
        preferences::ProjectTrustMode::Ask => ProjectTrustDecision::Prompt,
        preferences::ProjectTrustMode::Always => ProjectTrustDecision::Trust,
        preferences::ProjectTrustMode::Never => ProjectTrustDecision::Skip,
    }
}

pub use run::run;
async fn choose_remote_session(
    client: &RemoteServerClient,
    access: &RemoteAccess,
    selected_session: Option<&str>,
    create_new: bool,
) -> Result<String> {
    if selected_session.is_some() && create_new {
        bail!("choose either --session or --new-session");
    }
    if let RemoteAccess::Grant { session_id, .. } = access {
        if create_new {
            bail!("session grants cannot create new sessions");
        }
        if let Some(selected_session) = selected_session
            && selected_session != session_id
        {
            bail!("this bearer token only grants access to session {session_id}");
        }
        return Ok(session_id.clone());
    }
    if let Some(session_id) = selected_session {
        if session_id.trim().is_empty() {
            bail!("--session must not be empty");
        }
        return Ok(session_id.to_owned());
    }
    if create_new {
        return client.create_session().await;
    }

    let sessions = client.list_sessions().await?;
    match sessions.as_slice() {
        [] => {
            println!("No remote sessions found; creating one.");
            client.create_session().await
        }
        [session_id] => {
            println!("Attaching to remote session {session_id}");
            Ok(session_id.clone())
        }
        _ if !io::stdin().is_terminal() => {
            bail!("the server has multiple sessions; pass --session <ID> or --new-session")
        }
        _ => {
            println!("Remote sessions:");
            for (index, session_id) in sessions.iter().enumerate() {
                println!("  {}  {}", index + 1, session_id);
            }
            println!("Enter a number or session ID, or n to create a new session.");
            loop {
                print!("Session> ");
                io::stdout()
                    .flush()
                    .context("flush remote session prompt")?;
                let mut choice = String::new();
                if io::stdin()
                    .read_line(&mut choice)
                    .context("read remote session choice")?
                    == 0
                {
                    bail!("no remote session was selected");
                }
                let choice = choice.trim();
                if choice.eq_ignore_ascii_case("n") || choice.eq_ignore_ascii_case("new") {
                    return client.create_session().await;
                }
                if let Some(session_id) = sessions.iter().find(|id| id.as_str() == choice) {
                    return Ok(session_id.clone());
                }
                if let Ok(index) = choice.parse::<usize>()
                    && let Some(session_id) = index.checked_sub(1).and_then(|i| sessions.get(i))
                {
                    return Ok(session_id.clone());
                }
                println!("Choose one of the listed numbers or IDs, or enter n.");
            }
        }
    }
}

async fn open_access_panel(
    client: &RemoteServerClient,
    identity: RemoteAccess,
    session_id: String,
) -> AccessPanel {
    let mut panel = AccessPanel {
        identity,
        session_id,
        grants: Vec::new(),
        selected: 0,
        created_token: None,
        revoke_confirmation: None,
        status: String::new(),
    };
    match &panel.identity {
        RemoteAccess::Owner => match client.list_session_grants(&panel.session_id).await {
            Ok(grants) => {
                panel.grants = grants;
                panel.status = format!("Loaded {} active grant(s)", panel.grants.len());
            }
            Err(error) => {
                panel.status = format!("Could not load grants: {error:#}");
            }
        },
        RemoteAccess::Grant { permission, .. } => {
            panel.status = format!("Guest access · {} permission", permission);
        }
    }
    panel
}

async fn handle_access_action(
    panel: &mut AccessPanel,
    action: AccessAction,
    client: &RemoteServerClient,
) {
    match action {
        AccessAction::Close => {}
        AccessAction::Refresh => {
            if !matches!(&panel.identity, RemoteAccess::Owner) {
                return;
            }
            match client.list_session_grants(&panel.session_id).await {
                Ok(grants) => {
                    panel.grants = grants;
                    panel.selected = panel.selected.min(panel.grants.len().saturating_sub(1));
                    panel.status = format!("Loaded {} active grant(s)", panel.grants.len());
                }
                Err(error) => panel.status = format!("Could not load grants: {error:#}"),
            }
        }
        AccessAction::Create(permission) => {
            if !matches!(&panel.identity, RemoteAccess::Owner) {
                return;
            }
            if panel.created_token.is_some() {
                panel.status =
                    "Copy or record the visible token, then press c before creating another"
                        .to_owned();
                return;
            }
            match client
                .create_session_grant(&panel.session_id, permission)
                .await
            {
                Ok(created) => {
                    panel.grants.push(created.grant.clone());
                    panel.selected = panel.grants.len().saturating_sub(1);
                    panel.status = format!(
                        "Created {} grant · bearer token shown below once",
                        permission
                    );
                    panel.created_token = Some(created);
                }
                Err(error) => panel.status = format!("Could not create grant: {error:#}"),
            }
        }
        AccessAction::MoveUp => {
            panel.selected = panel.selected.saturating_sub(1);
        }
        AccessAction::MoveDown => {
            panel.selected = (panel.selected + 1).min(panel.grants.len().saturating_sub(1));
        }
        AccessAction::BeginRevoke => {
            if !matches!(&panel.identity, RemoteAccess::Owner) {
                return;
            }
            if let Some(grant) = panel.grants.get(panel.selected) {
                panel.revoke_confirmation = Some(grant.grant_id.clone());
                panel.status = format!(
                    "Revoke grant {}? Press y to confirm or n to cancel",
                    grant.grant_id
                );
            } else {
                panel.status = "Select an active grant to revoke".to_owned();
            }
        }
        AccessAction::ConfirmRevoke => {
            let Some(grant_id) = panel.revoke_confirmation.clone() else {
                return;
            };
            match client.revoke_session_grant(&grant_id).await {
                Ok(()) => {
                    panel.grants.retain(|grant| grant.grant_id != grant_id);
                    panel.selected = panel.selected.min(panel.grants.len().saturating_sub(1));
                    panel.revoke_confirmation = None;
                    panel.status = format!("Revoked grant {grant_id}");
                }
                Err(error) => {
                    panel.revoke_confirmation = None;
                    panel.status = format!("Could not revoke grant {grant_id}: {error:#}");
                }
            }
        }
        AccessAction::CancelRevoke => {
            panel.revoke_confirmation = None;
            panel.status = "Grant revocation cancelled".to_owned();
        }
        AccessAction::AcknowledgeToken => {
            panel.created_token = None;
            panel.status = "Token dismissed · create another share grant when ready".to_owned();
        }
    }
}

fn read_git_branch(dir: &Path) -> Option<String> {
    let git = dir.join(".git");
    let head = if git.is_dir() {
        git.join("HEAD")
    } else {
        let contents = std::fs::read_to_string(&git).ok()?;
        let gitdir = contents.strip_prefix("gitdir:")?.trim();
        let gitdir = Path::new(gitdir);
        let gitdir = if gitdir.is_absolute() {
            gitdir.to_path_buf()
        } else {
            dir.join(gitdir)
        };
        gitdir.join("HEAD")
    };
    let head = std::fs::read_to_string(head).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_owned)
}

fn tab_title(prompt: &str, id: usize) -> String {
    let prompt = sanitize_single_line(prompt);
    let title = prompt.chars().take(18).collect::<String>();
    if title.is_empty() {
        format!("Session {id}")
    } else if prompt.graphemes(true).count() > 18 {
        format!("{title}…")
    } else {
        title
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabActivity {
    Running,
    Waiting,
    Error,
    Idle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TabHit {
    index: usize,
    start: u16,
    end: u16,
    close_start: u16,
    close_end: u16,
}

pub(crate) use session_transcript::*;
fn user_config_dir() -> Result<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .map(|home| home.join(".vanora"))
        .context("cannot locate the home directory for Vanora configuration")
}

fn user_agent_dir() -> Result<PathBuf> {
    user_config_dir().map(|directory| directory.join("agents"))
}

/// How long a closing tab waits for its workers before detaching them.
const SHUTDOWN_WORKER_GRACE: Duration = Duration::from_millis(300);

/// The closed tab's id and the worker handles its caller may still choose to wait for.
type TabWorkers = (
    usize,
    Option<JoinHandle<Result<()>>>,
    Option<JoinHandle<()>>,
);

/// Tells the tab's session to shut down and takes its worker handles, so the caller decides
/// whether to wait for them.
fn begin_tab_shutdown(tab: Tab) -> TabWorkers {
    let Tab {
        id,
        mut app,
        prompt_tx,
        queue_tx,
        setting_tx,
        cancel_tx,
        worker,
        interaction_worker,
        ..
    } = tab;
    app.abandon_interactions();
    cancel_tx.send_replace(CancelCommand::Shutdown);
    drop(prompt_tx);
    drop(queue_tx);
    drop(setting_tx);
    drop(cancel_tx);
    (id, worker, interaction_worker)
}

/// Hands a closed tab's workers to a task that waits for them with a grace window. The event
/// loop does not wait: a worker parked in a long tool call must not hold a frame back.
fn detach_tab(
    tab: Tab,
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    deferred_events: &mut VecDeque<(usize, UiEvent)>,
) {
    let (tab_id, worker, interaction_worker) = begin_tab_shutdown(tab);
    tokio::spawn(async move {
        if let Some(worker) = worker {
            let _ = time::timeout(SHUTDOWN_WORKER_GRACE, worker).await;
        }
        if let Some(interaction_worker) = interaction_worker {
            let _ = time::timeout(SHUTDOWN_WORKER_GRACE, interaction_worker).await;
        }
    });
    drain_tab_events(tab_id, event_rx, deferred_events);
}

async fn shutdown_tab(
    tab: Tab,
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    deferred_events: &mut VecDeque<(usize, UiEvent)>,
) {
    let (tab_id, worker, interaction_worker) = begin_tab_shutdown(tab);
    // Exit must never wait on a worker that is parked in a long tool call.
    if let Some(worker) = worker {
        let _ = time::timeout(SHUTDOWN_WORKER_GRACE, worker).await;
    }
    if let Some(interaction_worker) = interaction_worker {
        let _ = time::timeout(SHUTDOWN_WORKER_GRACE, interaction_worker).await;
    }
    drain_tab_events(tab_id, event_rx, deferred_events);
}

/// Drops the queued events that name a tab that no longer exists.
fn drain_tab_events(
    tab_id: usize,
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    deferred_events: &mut VecDeque<(usize, UiEvent)>,
) {
    let mut deferred = VecDeque::new();
    while let Some((event_tab_id, event)) = deferred_events.pop_front() {
        if event_tab_id == tab_id {
            reject_shutdown_event(event);
        } else {
            deferred.push_back((event_tab_id, event));
        }
    }
    *deferred_events = deferred;

    while let Ok((event_tab_id, event)) = event_rx.try_recv() {
        if event_tab_id == tab_id {
            reject_shutdown_event(event);
        } else {
            deferred_events.push_back((event_tab_id, event));
        }
    }
}

fn reject_shutdown_event(event: UiEvent) {
    if let UiEvent::Interaction(request) = event {
        deny_or_drop_interaction(request);
    }
}

fn deny_or_drop_interaction(request: UiInteractionRequest) {
    // Remote interactions are left unresolved when this tab detaches.
    let UiInteractionRequest::Local(request) = request else {
        return;
    };
    let denial = match request.kind() {
        InteractionKind::Permission { .. } => {
            Some(InteractionResponse::Permission(PermissionDecision::Deny))
        }
        InteractionKind::PlanApproval { .. } => Some(InteractionResponse::Plan(PlanDecision::Deny)),
        InteractionKind::Question { .. } => None,
    };
    if let Some(denial) = denial {
        let _ = request.respond(denial);
    }
}

async fn forward_interactions(
    tab_id: usize,
    mut receiver: InteractionReceiver,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    while let Some(event) = receiver.recv().await {
        let event = match event {
            InteractionEvent::Request(request) => {
                UiEvent::Interaction(UiInteractionRequest::Local(request))
            }
            InteractionEvent::Withdrawn(id) => UiEvent::InteractionWithdrawn(id),
        };
        if event_tx.send((tab_id, event)).is_err() {
            break;
        }
    }
}

struct RemoteSessionWorkerParams {
    tab_id: usize,
    session_id: String,
    client: RemoteServerClient,
    writer: RemoteSessionWriter,
    reader: RemoteSessionReader,
    prompt_rx: mpsc::UnboundedReceiver<TuiPrompt>,
    queue_rx: mpsc::UnboundedReceiver<QueuedInputRequest>,
    dequeue_rx: mpsc::UnboundedReceiver<()>,
    setting_rx: mpsc::UnboundedReceiver<SessionSettingRequest>,
    interaction_rx: mpsc::UnboundedReceiver<RemoteInteractionReply>,
    cancel_rx: tokio::sync::watch::Receiver<CancelCommand>,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
}

pub(crate) use workers::*;
struct RemoteConnectionParams<'a> {
    tab_id: usize,
    session_id: &'a str,
    client: &'a RemoteServerClient,
    writer: RemoteSessionWriter,
    reader: RemoteSessionReader,
    prompt_rx: &'a mut mpsc::UnboundedReceiver<TuiPrompt>,
    setting_rx: &'a mut mpsc::UnboundedReceiver<SessionSettingRequest>,
    interaction_rx: &'a mut mpsc::UnboundedReceiver<RemoteInteractionReply>,
    cancel_rx: &'a mut tokio::sync::watch::Receiver<CancelCommand>,
    event_tx: &'a mpsc::UnboundedSender<(usize, UiEvent)>,
    active_prompt: &'a mut ActiveRemotePrompt,
    next_command_id: &'a mut u64,
    interactions_open: &'a mut bool,
    history_loaded_once: &'a mut bool,
    abort_pending: &'a mut bool,
    pending_abort_id: &'a mut Option<String>,
    clear_queue_pending: &'a mut bool,
    pending_queue_clear_id: &'a mut Option<String>,
    queue_clear_reason: &'a mut QueueRestoreReason,
    queue_clear_uncertain: &'a mut bool,
    cancel_event_reported: &'a mut bool,
    ignored_prompt_settlements: &'a mut HashSet<String>,
    pending_settlements: &'a mut HashMap<String, PendingRemoteSettlement>,
    event_cursors: &'a mut HashMap<String, u64>,
    pending_settings: &'a mut HashMap<String, SessionSettingRequest>,
    tracked_queue_inputs: &'a mut Vec<QueuedInputRequest>,
    pending_agent_settings_refreshes: &'a mut HashSet<u64>,
    prompt_commands_refresh: &'a mut bool,
    queue_rx: &'a mut mpsc::UnboundedReceiver<QueuedInputRequest>,
    dequeue_rx: &'a mut mpsc::UnboundedReceiver<()>,
    queue_channel_open: &'a mut bool,
    dequeue_channel_open: &'a mut bool,
    setting_channel_open: &'a mut bool,
    prompt_id_namespace: &'a str,
}

struct SessionWorkerParams {
    tab_id: usize,
    session: AgentSession,
    prompt_rx: mpsc::UnboundedReceiver<TuiPrompt>,
    queue_rx: mpsc::UnboundedReceiver<QueuedInputRequest>,
    dequeue_rx: mpsc::UnboundedReceiver<()>,
    setting_rx: mpsc::UnboundedReceiver<SessionSettingRequest>,
    cancel_rx: tokio::sync::watch::Receiver<CancelCommand>,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
}

enum PromptOutcome {
    Finished(Result<()>),
    Interrupted,
}

enum Action {
    None,
    Submit(String),
    SubmitBash {
        command: String,
        exclude_from_context: bool,
    },
    Cancel,
    Respond(InteractionResponse),
    NewTab,
    ResumeTab(SessionId),
    OpenTree,
    OpenFork,
    OpenResume,
    RenameSession {
        session_id: SessionId,
        name: String,
    },
    DeleteSession(SessionId),
    CopyLastMessage,
    CopyTranscriptSelection,
    CopyPromptSelection,
    CopyPromptInput,
    SetTreeLabel {
        target: EntryId,
        label: Option<String>,
    },
    NavigateTree {
        target: EntryId,
        summarize: bool,
        custom_instructions: Option<String>,
    },
    Suspend,
    CloseTab,
    NextTab,
    PreviousTab,
    CycleModel(ModelCycleDirection),
    CycleThinkingLevel,
    OpenModelPicker,
    Settings(SettingsRow),
    SelectModel(String),
    PasteClipboard,
    ToggleProgressDetails,
    ToggleToolDetails,
    ToggleThinkingBlocks,
    SetThinking(ThinkingSelection),
    SaveThinkingLevel,
    QueueSteer,
    QueueFollowUp,
    Dequeue,
    ExternalEditor,
    FocusToolDetails,
    ExitToolDetailFocus,
    MoveToolDetailFocus(isize),
    ToggleFocusedToolDetail,
    ExpandFocusedToolDetail,
    CollapseFocusedToolDetail,
    ToggleAccess,
    Access(AccessAction),
    ApplyScopedModels(Vec<ScopedModel>),
    SaveScopedModels(ScopedModelsSave),
    Durable(DurableAction),
    Quit,
}

enum DurableAction {
    Refresh,
    OpenDetail(i64),
    LoadNextPage {
        task_id: i64,
        conversation_id: i64,
        after: i64,
    },
}

enum AccessAction {
    Close,
    Refresh,
    Create(RemoteGrantPermission),
    MoveUp,
    MoveDown,
    BeginRevoke,
    ConfirmRevoke,
    CancelRevoke,
    AcknowledgeToken,
}

fn prompt_segment_is_whitespace(segment: &str) -> bool {
    segment
        .chars()
        .all(|character| character.is_whitespace() || character == '\u{feff}')
}

fn prompt_segment_is_word_like(segment: &str) -> bool {
    segment.unicode_words().next().is_some()
}

fn prompt_grapheme_is_pi_punctuation(grapheme: &str) -> bool {
    grapheme
        .chars()
        .any(|character| "(){}[]<>.,;:'\"!?+-=*/\\|&%^$#@~`".contains(character))
}

fn prompt_line_bounds(graphemes: &[&str], cursor: usize) -> (usize, usize) {
    let cursor = cursor.min(graphemes.len());
    let line_start = graphemes[..cursor]
        .iter()
        .rposition(|grapheme| *grapheme == "\n")
        .map_or(0, |newline| newline + 1);
    let line_end = graphemes[cursor..]
        .iter()
        .position(|grapheme| *grapheme == "\n")
        .map_or(graphemes.len(), |offset| cursor + offset);
    (line_start, line_end)
}

/// One word back from `cursor` in the whole prompt: the newline after a line start counts as
/// whitespace, so a single step skips it and the word before it, like Pi's editor.
fn prompt_word_cursor_left(graphemes: &[&str], cursor: usize) -> usize {
    let cursor = cursor.min(graphemes.len());
    let text_before_cursor = graphemes[..cursor].concat();
    let mut segments = text_before_cursor.split_word_bounds().collect::<Vec<_>>();
    let mut consumed = 0;

    while segments
        .last()
        .is_some_and(|segment| prompt_segment_is_whitespace(segment))
    {
        consumed += segments
            .pop()
            .map_or(0, |segment| segment.graphemes(true).count());
    }

    if let Some(segment) = segments.pop() {
        let segment_graphemes = segment.graphemes(true).collect::<Vec<_>>();
        if prompt_segment_is_word_like(segment) {
            let trailing = segment_graphemes
                .iter()
                .rposition(|grapheme| prompt_grapheme_is_pi_punctuation(grapheme))
                .map_or(segment_graphemes.len(), |punctuation| {
                    segment_graphemes.len() - punctuation - 1
                });
            consumed += trailing;
        } else {
            consumed += segment_graphemes.len();
            while segments.last().is_some_and(|segment| {
                !prompt_segment_is_word_like(segment) && !prompt_segment_is_whitespace(segment)
            }) {
                consumed += segments
                    .pop()
                    .map_or(0, |segment| segment.graphemes(true).count());
            }
        }
    }

    cursor.saturating_sub(consumed)
}

/// One word forward from `cursor` in the whole prompt: the newline ending a line counts as
/// whitespace, so a single step skips it and stops at the word on the next line.
fn prompt_word_cursor_right(graphemes: &[&str], cursor: usize) -> usize {
    let cursor = cursor.min(graphemes.len());
    let text_after_cursor = graphemes[cursor..].concat();
    let mut segments = text_after_cursor.split_word_bounds().peekable();
    let mut consumed = 0;

    while segments
        .peek()
        .is_some_and(|segment| prompt_segment_is_whitespace(segment))
    {
        consumed += segments
            .next()
            .map_or(0, |segment| segment.graphemes(true).count());
    }

    if let Some(segment) = segments.next() {
        let segment_graphemes = segment.graphemes(true).collect::<Vec<_>>();
        if prompt_segment_is_word_like(segment) {
            consumed += segment_graphemes
                .iter()
                .position(|grapheme| prompt_grapheme_is_pi_punctuation(grapheme))
                .unwrap_or(segment_graphemes.len());
        } else {
            consumed += segment_graphemes.len();
            while segments.peek().is_some_and(|segment| {
                !prompt_segment_is_word_like(segment) && !prompt_segment_is_whitespace(segment)
            }) {
                consumed += segments
                    .next()
                    .map_or(0, |segment| segment.graphemes(true).count());
            }
        }
    }

    cursor + consumed
}

#[derive(Clone, Copy, Default)]
struct SessionUsageTotals {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cost: f64,
}

fn session_usage_totals(stats: &vanora_core::SessionStatsSnapshot) -> SessionUsageTotals {
    SessionUsageTotals {
        input: stats.tokens.input,
        output: stats.tokens.output,
        cache_read: stats.tokens.cache_read,
        cache_write: stats.tokens.cache_write,
        cost: if stats.cost.is_finite() && stats.cost > 0.0 {
            stats.cost
        } else {
            0.0
        },
    }
}

fn append_session_info(
    transcript: &mut Transcript,
    session_name: Option<&str>,
    session_file: Option<&Path>,
    stats: &vanora_core::SessionStatsSnapshot,
) {
    fn line(transcript: &mut Transcript, label: &str, value: &str) {
        transcript.begin_theme_style("dim", None);
        transcript.push_str(label);
        transcript.end_theme_style();
        transcript.push(' ');
        transcript.push_str(value);
        transcript.push('\n');
    }

    if !transcript.is_empty() && !transcript.ends_with('\n') {
        transcript.push('\n');
    }
    transcript.push('\n');
    transcript.begin_theme_style("accent", None);
    transcript.push_str("Session Info");
    transcript.end_theme_style();
    transcript.push_str("\n\n");
    if let Some(name) = session_name.filter(|name| !name.is_empty()) {
        line(transcript, "Name:", &sanitize_single_line(name));
    }
    if let Some(path) = session_file {
        line(
            transcript,
            "File:",
            &sanitize_single_line(&path.display().to_string()),
        );
    } else if let Some(path) = stats.session_file.as_deref() {
        line(transcript, "File:", &sanitize_single_line(path));
    } else {
        line(transcript, "File:", "In-memory");
    }
    if let Some(id) = stats.session_id.as_deref() {
        line(transcript, "ID:", &sanitize_single_line(id));
    }

    transcript.push('\n');
    transcript.begin_theme_style("accent", None);
    transcript.push_str("Messages");
    transcript.end_theme_style();
    transcript.push('\n');
    line(
        transcript,
        "Total:",
        &format_session_integer(stats.total_messages as u64),
    );
    line(
        transcript,
        "User:",
        &format_session_integer(stats.user_messages as u64),
    );
    line(
        transcript,
        "Assistant:",
        &format_session_integer(stats.assistant_messages as u64),
    );
    line(
        transcript,
        "Tools:",
        &format!(
            "{} calls, {} results",
            format_session_integer(stats.tool_calls as u64),
            format_session_integer(stats.tool_results as u64)
        ),
    );

    let prompt_tokens = stats
        .tokens
        .input
        .saturating_add(stats.tokens.cache_read)
        .saturating_add(stats.tokens.cache_write);
    transcript.push('\n');
    transcript.begin_theme_style("accent", None);
    transcript.push_str("Tokens");
    transcript.end_theme_style();
    transcript.push('\n');
    line(transcript, "Input:", &format_session_integer(prompt_tokens));
    if prompt_tokens > 0 && (stats.tokens.cache_read > 0 || stats.tokens.cache_write > 0) {
        let cache_rate = (stats.tokens.cache_read as f64 / prompt_tokens as f64) * 100.0;
        line(
            transcript,
            "  Cached:",
            &format!(
                "{} ({cache_rate:.1}%)",
                format_session_integer(stats.tokens.cache_read)
            ),
        );
        let uncached = stats.tokens.input.saturating_add(stats.tokens.cache_write);
        let written = if stats.tokens.cache_write > 0 {
            format!(
                " ({} written to cache)",
                format_session_integer(stats.tokens.cache_write)
            )
        } else {
            String::new()
        };
        line(
            transcript,
            "  Uncached:",
            &format!("{}{written}", format_session_integer(uncached)),
        );
    }
    line(
        transcript,
        "Output:",
        &format_session_integer(stats.tokens.output),
    );
    line(
        transcript,
        "Total:",
        &format_session_integer(stats.tokens.total),
    );
    if stats.cost.is_finite() && stats.cost > 0.0 {
        transcript.push('\n');
        transcript.begin_theme_style("accent", None);
        transcript.push_str("Cost");
        transcript.end_theme_style();
        transcript.push('\n');
        line(transcript, "Total:", &format!("${:.3}", stats.cost));
        // Ascending `provider/model` order keeps the breakdown stable across runs.
        for (model, cost) in &stats.cost_by_model {
            line(
                transcript,
                &format!("  {}:", sanitize_single_line(model)),
                &format!("${cost:.3}"),
            );
        }
        if stats.cache_rebilled.is_finite() && stats.cache_rebilled > 0.0 {
            line(
                transcript,
                "Cache Re-billed:",
                &format!("${:.3}", stats.cache_rebilled),
            );
        }
    }
    transcript.push('\n');
}

fn format_session_integer(value: u64) -> String {
    let digits = value.to_string();
    let mut groups = digits
        .as_bytes()
        .rchunks(3)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect::<Vec<_>>();
    groups.reverse();
    groups.join(",")
}

fn format_token_count(count: u64) -> String {
    if count < 1_000 {
        count.to_string()
    } else if count < 10_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else if count < 1_000_000 {
        format!("{}k", count.saturating_add(500) / 1_000)
    } else if count < 10_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else {
        format!("{}M", count.saturating_add(500_000) / 1_000_000)
    }
}

/// The string value of one field in a JSON object whose text is still streaming, once its closing
/// quote has arrived. Anything after an incomplete string is left out.
fn partial_json_string_field(arguments: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = arguments.find(&needle)? + needle.len();
    let mut rest = arguments[start..].trim_start();
    rest = rest.strip_prefix(':')?.trim_start();
    rest = rest.strip_prefix('"')?;
    let mut value = String::new();
    let mut chars = rest.chars();
    while let Some(character) = chars.next() {
        match character {
            '"' => return Some(value),
            '\\' => {
                let escaped = chars.next()?;
                value.push(match escaped {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    '"' => '"',
                    '\\' => '\\',
                    '/' => '/',
                    other => other,
                });
            }
            character => value.push(character),
        }
    }
    None
}

fn partial_json_number_field(arguments: &str, key: &str) -> Option<f64> {
    let needle = format!("\"{key}\"");
    let start = arguments.find(&needle)? + needle.len();
    let rest = arguments[start..]
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    let digits = rest
        .chars()
        .take_while(|character| {
            character.is_ascii_digit() || matches!(character, '-' | '.' | 'e' | 'E' | '+')
        })
        .collect::<String>();
    digits.parse().ok()
}

/// The arguments a streaming tool call has completed so far. The full JSON is used once it
/// parses; before that, every closed scalar field lets the card paint the call instead of waiting
/// for the whole assistant message.
fn partial_tool_input(arguments: &str) -> Value {
    if let Ok(value) = serde_json::from_str::<Value>(arguments) {
        return value;
    }
    let mut input = serde_json::Map::new();
    for key in [
        "command",
        "path",
        "file_path",
        "pattern",
        "action",
        "sessionId",
        "content",
        "description",
    ] {
        if let Some(value) = partial_json_string_field(arguments, key) {
            input.insert(key.to_owned(), Value::String(value));
        }
    }
    for key in ["offset", "limit", "timeout", "yieldMs"] {
        if let Some(value) = partial_json_number_field(arguments, key) {
            input.insert(key.to_owned(), json!(value));
        }
    }
    Value::Object(input)
}

fn streaming_arguments_preview(arguments: &str) -> String {
    const MAX_PREVIEW_GRAPHEMES: usize = 2_000;
    let mut graphemes = arguments.graphemes(true);
    let preview = graphemes
        .by_ref()
        .take(MAX_PREVIEW_GRAPHEMES)
        .collect::<String>();
    if graphemes.next().is_some() {
        format!("{preview}… [preview truncated]")
    } else {
        preview
    }
}

/// The ANSI predecessor of [`widgets::progress::plan_step_line`]; only the frozen oracle copies
/// still build plan rows as strings.
#[cfg(test)]
fn plan_step_line(first: bool, item: &TodoItem) -> String {
    let prefix = if first {
        theme::foreground("dim", "  └ ")
    } else {
        "    ".to_owned()
    };
    let (marker, marker_token, text_token) = match item.status {
        TodoStatus::Completed => ("✔", "success", "dim"),
        TodoStatus::InProgress => ("□", "accent", "text"),
        TodoStatus::Pending => ("□", "dim", "dim"),
        TodoStatus::Blocked => ("!", "error", "text"),
    };
    let mut line = format!(
        "{prefix}{} {}",
        theme::foreground(marker_token, marker),
        theme::foreground(text_token, &sanitize_single_line(&item.title))
    );
    if let Some(details) = item
        .details
        .as_deref()
        .filter(|details| !details.is_empty())
    {
        line.push_str(&format!(
            " · {}",
            theme::foreground("dim", &sanitize_single_line(details))
        ));
    }
    line
}

/// The ANSI predecessor of [`widgets::progress::goal_lines`]; only the frozen oracle copies still
/// build goal rows as strings.
#[cfg(test)]
fn goal_panel_lines(app: &App) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(goal) = app.goal_state.current() {
        let status = match goal.status {
            GoalStatus::Active => theme::foreground("accent", goal.status.label()),
            GoalStatus::Paused | GoalStatus::Blocked => {
                theme::foreground("warning", goal.status.label())
            }
            GoalStatus::Completed => theme::foreground("success", goal.status.label()),
            GoalStatus::UsageLimited | GoalStatus::BudgetLimited => {
                theme::foreground("error", goal.status.label())
            }
        };
        lines.push(format!(
            "{} {}  {status}",
            theme::foreground("dim", "•"),
            theme::foreground("text", "Goal")
        ));
        lines.push(format!(
            "  {} {}: {}",
            theme::foreground("dim", "└"),
            theme::foreground("dim", "Objective"),
            theme::foreground("text", &sanitize_single_line(&goal.title))
        ));
        let mut parts = vec![format!("{}s elapsed", goal.time_used_seconds)];
        parts.push(match goal.token_budget {
            Some(budget) => format!("{}/{} tokens", goal.tokens_used, budget),
            None => format!("{} tokens", goal.tokens_used),
        });
        if let Some(limit) = goal.automatic_turn_limit {
            parts.push(format!(
                "{}/{} automatic turns",
                goal.automatic_turns, limit
            ));
        }
        let usage = parts.join(", ");
        lines.push(format!(
            "    {}: {}",
            theme::foreground("dim", "Usage"),
            theme::foreground("text", &usage)
        ));
        for (label, value) in [
            ("Description", goal.description.as_deref()),
            ("Progress", goal.progress.as_deref()),
            ("Success", goal.success_criteria.as_deref()),
            ("Verification", goal.verification.as_deref()),
            ("Constraints", goal.constraints.as_deref()),
            ("Evidence", goal.completion_evidence.as_deref()),
            ("Summary", goal.summary.as_deref()),
        ] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                lines.push(format!(
                    "    {}: {}",
                    theme::foreground("dim", label),
                    theme::foreground("text", &sanitize_single_line(value))
                ));
            }
        }
        // Codex lists the commands that apply to the current lifecycle state.
        let commands = match goal.status {
            GoalStatus::Active => "/goal edit, /goal pause, /goal clear",
            GoalStatus::Paused | GoalStatus::Blocked | GoalStatus::UsageLimited => {
                "/goal edit, /goal resume, /goal clear"
            }
            GoalStatus::BudgetLimited => "/goal edit, /goal resume (drops the budget), /goal clear",
            GoalStatus::Completed => "/goal edit, /goal clear",
        };
        lines.push(format!(
            "    {} {commands}",
            theme::foreground("dim", "Commands:")
        ));
    } else {
        lines.push(format!(
            "{} {}",
            theme::foreground("dim", "•"),
            theme::foreground("text", "Goal")
        ));
        lines.push(format!(
            "  {} {}",
            theme::foreground("dim", "└"),
            theme::foreground("text", "No goal is currently set.")
        ));
        lines.push(format!(
            "    {} /goal <objective>",
            theme::foreground("dim", "Set one with")
        ));
    }
    lines
}

fn render_goal_panel(app: &App) -> Vec<Line<'static>> {
    widgets::progress::goal_lines(app)
}

fn render_todos_panel(app: &App) -> Vec<Line<'static>> {
    let items = app.todo_state.items();
    let completed = items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let mut lines = vec![text::line(vec![
        text::span(theme::fg("dim"), "•"),
        text::plain(" "),
        text::span(theme::fg("text"), "Plan"),
        text::plain(format!("  {completed}/{} completed", items.len())),
    ])];
    if items.is_empty() {
        lines.push(text::line(vec![
            text::plain("  "),
            text::span(theme::fg("dim"), "└"),
            text::plain(" (no steps provided)"),
        ]));
    } else {
        for (index, item) in items.iter().enumerate() {
            lines.push(widgets::progress::plan_step_line(index == 0, item));
        }
    }
    lines
}

/// The access panel rows: a plain-text body, one line per row the builder's newlines split into.
fn render_access_panel(panel: &AccessPanel) -> Vec<Line<'static>> {
    let mut lines = vec![
        plain_row("── Server access and sharing ──"),
        plain_row(format!(
            "Session: {}",
            sanitize_terminal_text(&panel.session_id)
        )),
        text::line(Vec::new()),
    ];
    match &panel.identity {
        RemoteAccess::Owner => {
            lines.push(plain_row("Identity: server owner"));
            lines.push(text::line(Vec::new()));
            lines.push(plain_row("Active sharing grants:"));
            if panel.grants.is_empty() {
                lines.push(plain_row("  (none)"));
            } else {
                for (index, grant) in panel.grants.iter().enumerate() {
                    let marker = if index == panel.selected { "›" } else { " " };
                    let expires_at = grant.expires_at_ms.map_or_else(
                        || "never".to_owned(),
                        |expires| format!("{expires} ms since Unix epoch"),
                    );
                    lines.push(plain_row(format!(
                        "{marker} {} · grant {} · created {} ms · expires {expires_at}",
                        grant.permission,
                        sanitize_terminal_text(&grant.grant_id),
                        grant.created_at_ms
                    )));
                }
            }
            lines.push(text::line(Vec::new()));
            lines.push(plain_row(
                "View grants can read this session. Full grants can send prompts and control it.",
            ));
        }
        RemoteAccess::Grant {
            grant_id,
            session_id,
            permission,
            expires_at_ms,
        } => {
            lines.push(plain_row("Identity: guest bearer grant"));
            lines.push(plain_row(format!("Permission: {permission}")));
            lines.push(plain_row(format!(
                "Grant ID: {}",
                sanitize_terminal_text(grant_id)
            )));
            lines.push(plain_row(format!(
                "Session: {}",
                sanitize_terminal_text(session_id)
            )));
            lines.push(match expires_at_ms {
                Some(expires_at_ms) => {
                    plain_row(format!("Expires at: {expires_at_ms} ms since Unix epoch"))
                }
                None => plain_row("Expires: never"),
            });
            lines.push(plain_row("This token applies to this session only."));
        }
    }
    if let Some(created) = &panel.created_token {
        lines.push(text::line(Vec::new()));
        lines.push(plain_row(format!(
            "── New {} bearer token · shown once ──",
            created.grant.permission
        )));
        lines.push(plain_row(sanitize_terminal_text(&created.bearer_token)));
        lines.push(text::line(Vec::new()));
        lines.push(plain_row(
            "Copy or record it now; the server cannot retrieve it later.",
        ));
    }
    if let Some(grant_id) = &panel.revoke_confirmation {
        lines.push(text::line(Vec::new()));
        lines.push(plain_row(format!(
            "Confirm revocation of grant {}? Press y to revoke or n to cancel.",
            sanitize_terminal_text(grant_id)
        )));
    }
    // The builder terminated every row with a newline, which opens a last empty row.
    lines.push(text::line(Vec::new()));
    lines
}

#[allow(clippy::too_many_arguments)]
async fn close_tab_at(
    index: usize,
    tabs: &mut Vec<Tab>,
    active_tab: &mut usize,
    mode: &SessionMode,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    deferred_events: &mut VecDeque<(usize, UiEvent)>,
    next_tab_id: &mut usize,
) -> Result<bool> {
    if tabs.is_empty() {
        return Ok(false);
    }
    *active_tab = index.min(tabs.len() - 1);

    if tabs.len() == 1 {
        if matches!(&mode, SessionMode::Remote(_)) {
            let tab = tabs.remove(*active_tab);
            detach_tab(tab, event_rx, deferred_events);
            return Ok(true);
        }
        match mode.create_tab(*next_tab_id, event_tx.clone()).await {
            Ok(replacement) => {
                let old_tab = tabs.remove(*active_tab);
                detach_tab(old_tab, event_rx, deferred_events);
                tabs.push(replacement);
                *next_tab_id += 1;
                *active_tab = 0;
            }
            Err(error) => {
                let message = format!("Cannot open replacement session: {error:#}");
                tabs[*active_tab].app.transcript.push_str(&format!(
                    "\n[tab not closed] {}\n",
                    sanitize_terminal_text(&message)
                ));
                tabs[*active_tab].app.status = "Could not open a replacement session".to_owned();
            }
        }
    } else {
        let tab = tabs.remove(*active_tab);
        let remote_session_id = tab.remote_session_id.clone();
        let pending_setting = tab
            .app
            .pending_remote_agent_setting()
            .filter(|pending| pending.owner_tab_id == tab.id);
        detach_tab(tab, event_rx, deferred_events);
        if let (Some(session_id), Some(pending)) = (remote_session_id.as_deref(), pending_setting) {
            for sibling in tabs
                .iter_mut()
                .filter(|sibling| sibling.remote_session_id.as_deref() == Some(session_id))
            {
                let refresh_setting =
                    sibling
                        .app
                        .shared_agent_setting_pending
                        .as_mut()
                        .and_then(|shared| {
                            if shared.sync_id == pending.sync_id {
                                shared.uncertain = true;
                                Some(shared.setting)
                            } else {
                                None
                            }
                        });
                if let Some(setting) = refresh_setting {
                    sibling.app.status = format!(
                        "{} result uncertain · waiting for remote state refresh",
                        setting.label()
                    );
                    let _ = sibling
                        .setting_tx
                        .send(SessionSettingRequest::RefreshAgentSettings {
                            sync_id: pending.sync_id,
                        });
                }
            }
        }
        *active_tab = (*active_tab).min(tabs.len() - 1);
    }
    if let Some(tab) = tabs.get_mut(*active_tab) {
        reset_double_key_timers(&mut tab.app);
    }

    Ok(false)
}

/// What a painted frame reports: the screen rows its click targets landed on, and the image
/// previews it left for the graphics protocol to draw.
#[derive(Default)]
struct DrawnRows {
    /// Screen row of every visible tool block, with its detail id.
    tool_details: Vec<(u64, u16)>,
    /// Screen row of every visible thinking-run row, with its run index.
    thinking_runs: Vec<(usize, u16)>,
    /// Screen row of every visible summary-card row, with its entry id.
    summary_cards: Vec<(EntryId, u16)>,
    /// The screen rectangle and painted cells of every visible image preview.
    images: Vec<ImagePlacement>,
    tabs: Vec<TabHit>,
    /// The selectable transcript rows and their geometry, empty when nothing was selectable.
    transcript: TranscriptRows,
    /// The clickable link labels the frame painted, in screen cells.
    hyperlinks: Vec<HyperlinkHit>,
    /// The docked picker rows the frame painted, empty when no picker is open.
    picker: PickerMouseHits,
    /// The prompt input rows the frame painted, so a click maps back to a prompt cell.
    editor_input: Option<EditorInputHit>,
    /// The jump-to-latest label the frame composited over the last transcript row.
    jump_to_latest: Option<JumpToLatestHit>,
    /// The navigation buttons the frame painted on the search box's bottom rule.
    search_buttons: SearchButtonHits,
    /// The transcript rows the frame had room for.
    painted_rows: usize,
    /// The document rows the painted transcript rows were cut from.
    document_rows: usize,
    /// The plain text of every transcript document row while an open search reads it; the text the
    /// last frame reported stays current while no search is open.
    transcript_text: Option<TranscriptText>,
    /// The document row that starts each user prompt the frame drew from.
    user_prompt_rows: Vec<usize>,
    /// A selection that a frame had to drop because its window or overlay changed.
    selection_expired: bool,
}

/// The cells of the jump-to-latest label the frame painted, so a press on it scrolls to the end
/// instead of starting a text selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct JumpToLatestHit {
    row: u16,
    column: u16,
    width: u16,
}

impl JumpToLatestHit {
    /// Whether a press at `mouse` lands on the label.
    fn contains(self, mouse: MouseEvent) -> bool {
        mouse.row == self.row
            && mouse.column >= self.column
            && usize::from(mouse.column)
                < usize::from(self.column).saturating_add(usize::from(self.width))
    }
}

/// The cells of the search box's navigation buttons the frame painted, so a press on one steps the
/// search the way the keys do instead of starting a text selection.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct SearchButtonHits {
    /// The screen row the buttons paint on, which is the box's bottom rule.
    row: u16,
    /// The screen columns the `↑` button covers, `None` when the box had no room for the buttons.
    previous: Option<std::ops::Range<u16>>,
    /// The screen columns the `↓` button covers, `None` when the box had no room for the buttons.
    next: Option<std::ops::Range<u16>>,
}

impl SearchButtonHits {
    /// The button a press at `mouse` lands on.
    fn at(&self, mouse: MouseEvent) -> Option<SearchButton> {
        if mouse.row != self.row {
            return None;
        }
        if self
            .previous
            .as_ref()
            .is_some_and(|span| span.contains(&mouse.column))
        {
            Some(SearchButton::Previous)
        } else if self
            .next
            .as_ref()
            .is_some_and(|span| span.contains(&mouse.column))
        {
            Some(SearchButton::Next)
        } else {
            None
        }
    }
}

/// The prompt input rows the frame painted, with the geometry that maps a click back to a
/// grapheme of the prompt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct EditorInputHit {
    /// Screen row of the first visible input row.
    first_row: u16,
    /// Input rows the frame painted.
    rows: usize,
    /// Blank columns between the editor edge and the input text.
    padding: usize,
    /// Text width of an input row.
    width: usize,
    /// Prompt row painted on `first_row`.
    scroll: usize,
}

impl EditorInputHit {
    /// Whether a press at `mouse` lands on an input cell rather than a border, hint or dock row.
    fn contains(self, mouse: MouseEvent) -> bool {
        mouse.row >= self.first_row
            && usize::from(mouse.row - self.first_row) < self.rows
            && usize::from(mouse.column) >= self.padding
            && usize::from(mouse.column) < self.padding + self.width
    }
}

/// What one transcript paint reports: the click targets, the selectable rows a drag selection can
/// cover, and the image previews it painted.
#[derive(Default)]
struct TranscriptHitRows {
    tool_details: Vec<(u64, u16)>,
    thinking_runs: Vec<(usize, u16)>,
    summary_cards: Vec<(EntryId, u16)>,
    /// Every visible image preview the frame left for the graphics protocol to draw.
    images: Vec<ImagePlacement>,
    /// The selectable transcript rows and their geometry, empty when nothing was selectable.
    transcript: TranscriptRows,
    /// The clickable link labels the paint covered, in screen cells.
    hyperlinks: Vec<HyperlinkHit>,
    /// The document rows the painted window was cut from.
    document_rows: usize,
    /// The plain text of every document row the paint covered, indexed by document row, reported
    /// while an open search reads it.
    transcript_text: Option<TranscriptText>,
    /// The document row that starts each user prompt, in document order; one entry per run of
    /// consecutive band rows.
    user_prompts: Vec<usize>,
    /// A selection that a frame had to drop because its window or overlay changed.
    selection_expired: bool,
}

/// The transcript window one paint covers and the protocol its rows are drawn with.
#[derive(Clone, Copy)]
struct TranscriptWindow {
    /// Screen row the first visible transcript line paints on.
    start_row: usize,
    /// The rows the window may paint.
    rows: usize,
    /// Blank columns the transcript leaves on each side of its rows.
    left_pad: usize,
    /// Whether an image preview keeps its thumbnail cells or is replaced by a placed image.
    image_protocol: ImageProtocol,
    /// Whether the painted rows are selectable transcript text.
    selectable: bool,
}

/// One transcript cell in document coordinates: the transcript document row and the display
/// column within that row's text area.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TranscriptCell {
    document_row: usize,
    column: u16,
}

/// A left press on the transcript that a following press counts as a multi-click: the cell it
/// landed on, when it landed, and the clicks a row of presses on that cell has taken.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TranscriptClick {
    cell: TranscriptCell,
    at: Instant,
    count: u8,
}

/// The longest gap between two left presses on one cell that still counts as one multi-click,
/// pi's `DOUBLE_CLICK_INTERVAL_MS`.
const TRANSCRIPT_MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// The gap between the one-row scrolls of a drag held past the transcript edge, pi's selection
/// auto-scroll interval.
const TRANSCRIPT_AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);

/// Characters that keep two word characters in one double-click selection, so paths, dotted
/// names, identifiers and addresses select whole: pi's `TERMINAL_WORD_SELECTION_JOINERS` plus
/// `'`, `:` and `@`.
const TRANSCRIPT_WORD_JOINERS: &[char] = &['/', '-', '+', '\\', '~', '_', '.', '\'', ':', '@'];

/// One grapheme of a transcript row, as a double-click sees it: the display columns it covers and
/// whether it belongs to a selectable word or a word joiner rather than separating them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TranscriptWordSegment {
    start: usize,
    end: usize,
    selectable: bool,
}

/// A drag selection over the transcript: the press cell and the latest pointer cell, both in
/// document coordinates, so scrolling or streamed output never moves the selected text.
///
/// The selection is painted with the `selectedBg` token and is dropped only when the transcript
/// stops being selectable (an overlay takes the rows away).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TranscriptSelection {
    anchor: TranscriptCell,
    cursor: TranscriptCell,
    /// Set once the pointer moves to a different cell, or right away when a double or triple click
    /// selects a word or row, so a click without movement keeps its tool/thinking toggle
    /// behaviour.
    dragged: bool,
}

impl TranscriptSelection {
    /// The two ends ordered top-to-bottom, left-to-right.
    fn ordered(&self) -> (TranscriptCell, TranscriptCell) {
        if (self.anchor.document_row, self.anchor.column)
            <= (self.cursor.document_row, self.cursor.column)
        {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }
}

/// A screen selection over the prompt input: the grapheme boundaries the press landed on and the
/// pointer dragged to, so the highlighted and copied text follows the editor's own text rather
/// than screen cells.
///
/// The selection lives only while the editor offers it; a key, another press or a scroll drops it
/// before it can address text that moved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PromptSelection {
    anchor: usize,
    cursor: usize,
    /// Set once the pointer drags, so a press and release without motion stays a plain click that
    /// places the cursor.
    dragged: bool,
}

impl PromptSelection {
    /// The two ends ordered low-to-high.
    fn ordered(&self) -> (usize, usize) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }
}

/// A transcript drag held past the window edge: which way to scroll and the pointer column the
/// selection edge follows while it does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TranscriptAutoScroll {
    /// `-1` scrolls toward the start of the document, `1` toward its end.
    direction: i8,
    /// Pointer column, clamped to each edge row's text area before it becomes the selection end.
    column: u16,
    /// When the next one-row scroll is due.
    at: Instant,
}

/// The visible transcript rows of the last painted frame, with the geometry that maps a screen
/// cell back to the text a selection copies.
#[derive(Default)]
struct TranscriptRows {
    /// Screen row of the first entry in `rows`.
    first_row: u16,
    /// Transcript document row that `first_row` shows.
    first_line: usize,
    /// Columns of left output padding before the first text column.
    left_pad: u16,
    /// Text width between the paddings.
    width: u16,
    /// Text of every painted row, escape sequences dropped, indexed from `first_row`.
    rows: Vec<String>,
    /// Document rows before the padded body, whose own margins already align them with it; every
    /// other document row carries the window's left pad.
    prefix_rows: usize,
    /// The plain text of every document row, set while a selection needs to copy rows outside the
    /// painted window.
    document: Option<TranscriptText>,
    /// The scrollbar the window drew beside its rows, when a press can drag it.
    scrollbar: Option<TranscriptScrollbar>,
}

/// The scroll state a transcript window follows, so a dragged scrollbar moves the offset that
/// painted it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TranscriptScroll {
    Transcript,
    Todos,
    Goal,
}

impl TranscriptScroll {
    fn offset(self, app: &App) -> usize {
        match self {
            Self::Transcript => app.scroll_from_bottom,
            Self::Todos => app.todos_scroll_from_bottom,
            Self::Goal => app.goal_scroll_from_bottom,
        }
    }

    fn set_offset(self, app: &mut App, rows: usize) {
        match self {
            Self::Transcript => app.scroll_from_bottom = rows,
            Self::Todos => app.todos_scroll_from_bottom = rows,
            Self::Goal => app.goal_scroll_from_bottom = rows,
        }
    }
}

/// The transcript scrollbar the last painted frame drew: the track's screen cells, the document
/// rows it scrolls through, and the scroll offset its window follows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TranscriptScrollbar {
    /// Screen column of the track.
    column: u16,
    /// Screen row of the first track cell.
    first_row: u16,
    /// Track cells, one per row of the transcript window.
    rows: u16,
    /// First track row covered by the thumb, relative to `first_row`.
    thumb_start: u16,
    /// Track rows covered by the thumb.
    thumb_rows: u16,
    /// The furthest window start the track reaches: the document rows below the window.
    max_offset: usize,
    /// The scroll offset the painted window follows.
    scroll: TranscriptScroll,
}

impl TranscriptScrollbar {
    /// Whether a press on screen `row` lands on the track.
    fn contains(&self, row: u16) -> bool {
        row >= self.first_row && usize::from(row - self.first_row) < usize::from(self.rows)
    }

    /// Whether the pointer cell rests on the track, which keeps an `Auto` track on screen.
    fn hovered(&self, column: u16, row: u16) -> bool {
        column == self.column && self.contains(row)
    }

    /// Whether a press on screen `row` lands on the thumb rather than the bare track.
    fn thumb_contains(&self, row: u16) -> bool {
        if !self.contains(row) {
            return false;
        }
        let local = usize::from(row - self.first_row);
        let start = usize::from(self.thumb_start);
        local >= start && local < start + usize::from(self.thumb_rows)
    }

    /// The thumb rows between the pointer and its top, so a drag keeps the grip it started with.
    /// A press on bare track grabs the middle of the thumb, which centres it under the pointer.
    fn grab_offset(&self, row: u16) -> usize {
        if self.thumb_contains(row) {
            usize::from(row - self.first_row - self.thumb_start)
        } else {
            usize::from(self.thumb_rows) / 2
        }
    }

    /// The `scroll_from_bottom` a pointer on screen `row` reaches while holding `grab` thumb rows.
    fn scroll_from_bottom_dragged(&self, row: u16, grab: usize) -> usize {
        let track_rows = usize::from(self.rows);
        let thumb_rows = usize::from(self.thumb_rows);
        let travel = track_rows.saturating_sub(thumb_rows);
        let local =
            usize::from(row.saturating_sub(self.first_row)).min(track_rows.saturating_sub(1));
        let thumb_top = local.saturating_sub(grab).min(travel);
        if travel == 0 {
            return self.max_offset;
        }
        let from_top = thumb_top
            .saturating_mul(self.max_offset)
            .saturating_add(travel / 2)
            / travel;
        self.max_offset
            .saturating_sub(from_top.min(self.max_offset))
    }
}

impl TranscriptRows {
    /// The cell under a press, or `None` when the press lands outside the painted transcript rows.
    fn cell(&self, row: u16, column: u16) -> Option<TranscriptCell> {
        let index = self.window_index_at_row(row)?;
        let document_row = self.first_line + index;
        Some(TranscriptCell {
            document_row,
            column: self.column(document_row, column),
        })
    }

    /// The cell under a drag, clamped to the painted rows and their text columns so a drag past
    /// an edge keeps extending the selection to that edge.
    fn clamped_cell(&self, row: u16, column: u16) -> Option<TranscriptCell> {
        if self.rows.is_empty() {
            return None;
        }
        let last_row = self
            .first_row
            .saturating_add(self.rows.len().saturating_sub(1) as u16);
        let index = usize::from(row.clamp(self.first_row, last_row) - self.first_row);
        let document_row = self.first_line + index;
        Some(TranscriptCell {
            document_row,
            column: self.column(document_row, column),
        })
    }

    /// The index into `rows` of the painted row that starts on screen row `row`.
    fn window_index_at_row(&self, row: u16) -> Option<usize> {
        let index = usize::from(row.checked_sub(self.first_row)?);
        (index < self.rows.len()).then_some(index)
    }

    /// The last screen row the painted window covers.
    fn last_screen_row(&self) -> Option<u16> {
        (!self.rows.is_empty()).then(|| {
            self.first_row
                .saturating_add(self.rows.len().saturating_sub(1) as u16)
        })
    }

    /// The index into `rows` of `document_row`, when the painted window covers it.
    fn window_index(&self, document_row: usize) -> Option<usize> {
        let index = document_row.checked_sub(self.first_line)?;
        (index < self.rows.len()).then_some(index)
    }

    /// The screen row that paints `document_row`, when the painted window covers it.
    fn screen_row(&self, document_row: usize) -> Option<u16> {
        let index = self.window_index(document_row)?;
        Some(self.first_row.saturating_add(u16::try_from(index).ok()?))
    }

    fn column(&self, document_row: usize, column: u16) -> u16 {
        let pad = self.pad_for(document_row);
        column.clamp(pad, pad.saturating_add(self.width.saturating_sub(1)))
    }

    /// The blank columns in front of `document_row`.
    fn pad_for(&self, document_row: usize) -> u16 {
        if document_row < self.prefix_rows {
            0
        } else {
            self.left_pad
        }
    }

    /// The selected text: each covered document row sliced to the selected columns, trailing
    /// spaces stripped, and the rows joined with newlines.
    ///
    /// The full document text is reported while a selection exists, so a selection that reached
    /// rows outside the painted window still copies from the document. The window rows stand in
    /// for a press and release that both land before the first frame with that selection.
    fn selected_text(&self, selection: &TranscriptSelection) -> Option<String> {
        match &self.document {
            Some(document) => self.selected_document_text(selection, document),
            None => self.selected_window_text(selection),
        }
    }

    fn selected_document_text(
        &self,
        selection: &TranscriptSelection,
        document: &TranscriptText,
    ) -> Option<String> {
        let (first, last) = selection.ordered();
        let mut selected = Vec::with_capacity(last.document_row - first.document_row + 1);
        for document_row in first.document_row..=last.document_row {
            let text = document.line(document_row)?;
            let pad = usize::from(self.pad_for(document_row));
            let start = if document_row == first.document_row {
                usize::from(first.column)
            } else {
                pad
            };
            let end = if document_row == last.document_row {
                usize::from(last.column)
            } else {
                pad + usize::from(self.width).saturating_sub(1)
            };
            let selected_row = if end < pad {
                String::new()
            } else {
                slice_display_columns(text, start.saturating_sub(pad), end.saturating_sub(pad))
            };
            selected.push(selected_row.trim_end_matches(' ').to_owned());
        }
        Some(selected.join("\n"))
    }

    fn selected_window_text(&self, selection: &TranscriptSelection) -> Option<String> {
        let (first, last) = selection.ordered();
        let first_index = self.window_index(first.document_row)?;
        let last_index = self.window_index(last.document_row)?;
        let last_pad = usize::from(self.pad_for(last.document_row));
        let last_column = last_pad + usize::from(self.width).saturating_sub(1);
        let mut selected = Vec::with_capacity(last_index - first_index + 1);
        for index in first_index..=last_index {
            let start = if index == first_index {
                usize::from(first.column)
            } else {
                usize::from(self.pad_for(self.first_line + index))
            };
            let end = if index == last_index {
                usize::from(last.column)
            } else {
                last_column
            };
            selected.push(
                slice_display_columns(&self.rows[index], start, end)
                    .trim_end_matches(' ')
                    .to_owned(),
            );
        }
        Some(selected.join("\n"))
    }

    /// What a left drag at `mouse` does to the selection: the cell it reaches, or `None` when the
    /// drag repeats the cell the selection already ends on and so paints the same selection.
    fn drag_cell(
        &self,
        selection: &TranscriptSelection,
        mouse: MouseEvent,
    ) -> Option<TranscriptCell> {
        let cell = self.clamped_cell(mouse.row, mouse.column)?;
        (cell != selection.cursor).then_some(cell)
    }

    /// The columns a double click on `cell` selects: the word under the cell, extended through the
    /// joiner characters that keep a path, identifier or address together. Both ends are inclusive
    /// display columns of `cell.document_row`, and a cell past the row's text selects no word.
    fn word_bounds(&self, cell: TranscriptCell) -> Option<(u16, u16)> {
        let text = self.rows.get(self.window_index(cell.document_row)?)?;
        let mut segments: Vec<TranscriptWordSegment> = Vec::new();
        let mut column = 0usize;
        for grapheme in text.graphemes(true) {
            let width = grapheme_width(grapheme);
            segments.push(TranscriptWordSegment {
                start: column,
                end: column + width,
                selectable: is_transcript_word_joiner(grapheme)
                    || prompt_segment_is_word_like(grapheme),
            });
            column += width;
        }
        let clicked = usize::from(cell.column);
        let clicked = segments
            .iter()
            .position(|segment| clicked >= segment.start && clicked < segment.end)?;
        let mut first = clicked;
        while first > 0 && segments[first - 1].selectable && segments[first].selectable {
            first -= 1;
        }
        let mut last = clicked;
        while last + 1 < segments.len()
            && segments[last].selectable
            && segments[last + 1].selectable
        {
            last += 1;
        }
        let start = segments[first].start;
        let end = segments[last].end;
        if start >= end {
            return None;
        }
        Some((u16::try_from(start).ok()?, u16::try_from(end - 1).ok()?))
    }

    /// The columns a triple click on `document_row` selects: everything from the row's left pad
    /// to the last column the window can select, so the copy keeps the row's whole text. Both ends
    /// are inclusive display columns.
    fn line_bounds(&self, document_row: usize) -> Option<(u16, u16)> {
        self.window_index(document_row)?;
        let start = self.pad_for(document_row);
        Some((start, start.saturating_add(self.width.saturating_sub(1))))
    }
}

pub(crate) use draw::*;
/// Whether `grapheme` is one of the characters that keep a double-click selection in one word.
pub(crate) use selection::*;
struct TranscriptLines<'a> {
    prefix: Vec<Line<'static>>,
    cached: Option<&'a RenderedTranscript<'a>>,
    extra: Vec<Line<'static>>,
}

impl<'a> TranscriptLines<'a> {
    fn from_text(prefix: Vec<Line<'static>>, lines: Vec<Line<'static>>) -> Self {
        Self {
            prefix,
            cached: None,
            extra: lines,
        }
    }

    fn with_cached(
        prefix: Vec<Line<'static>>,
        cached: &'a RenderedTranscript<'a>,
        extra: Vec<Line<'static>>,
    ) -> Self {
        Self {
            prefix,
            cached: Some(cached),
            extra,
        }
    }

    fn line_count(&self) -> usize {
        self.prefix.len() + self.cached.map_or(0, RenderedTranscript::line_count) + self.extra.len()
    }

    /// The document row of a cached transcript line, which the rendered transcript reports in its
    /// own line numbers.
    fn document_line(&self, cached_line: usize) -> usize {
        self.prefix.len().saturating_add(cached_line)
    }

    /// The blank columns in front of a document row: the output padding, except for the opening
    /// rows, whose own margins already align them with the padded body.
    fn row_pad(&self, index: usize, left_pad: usize) -> usize {
        if index < self.prefix.len() {
            0
        } else {
            left_pad
        }
    }

    fn line(&self, index: usize) -> &Line<'static> {
        if let Some(line) = self.prefix.get(index) {
            return line;
        }
        let index = index.saturating_sub(self.prefix.len());
        let cached_lines = self.cached.map_or(0, RenderedTranscript::line_count);
        if let Some(cached) = self.cached
            && index < cached_lines
        {
            return cached.line(index);
        }
        self.extra
            .get(index.saturating_sub(cached_lines))
            .unwrap_or(&widgets::text::EMPTY_LINE)
    }
}

/// The plain text of every document row a frame painted, in document order.
///
/// Every row of the document reports its text when the frame is built, so a search reads the text
/// the frame already has instead of walking the transcript again.
#[derive(Clone, Default)]
pub(crate) struct TranscriptText {
    prefix: Vec<String>,
    cached: Arc<Vec<String>>,
    extra: Vec<String>,
}

impl TranscriptText {
    fn from_lines(lines: &TranscriptLines<'_>) -> Self {
        Self {
            prefix: lines.prefix.iter().map(line_text).collect(),
            cached: lines
                .cached
                .map_or_else(Arc::default, RenderedTranscript::plain_rows),
            extra: lines.extra.iter().map(line_text).collect(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.prefix.is_empty() && self.cached.is_empty() && self.extra.is_empty()
    }

    /// Whether `other` holds the same rows, without comparing the whole document.
    ///
    /// The laid-out rows are shared between frames while the layout is unchanged and copied
    /// before any change while another holder still has them, so a holder sharing them holds the
    /// rows of the same layout; the rows around them are few and compared directly.
    pub(crate) fn same_rows(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cached, &other.cached)
            && self.prefix == other.prefix
            && self.extra == other.extra
    }

    /// Builds the text of a document from its rows, for tests that do not paint a frame.
    #[cfg(test)]
    pub(crate) fn from_rows(rows: Vec<String>) -> Self {
        Self {
            prefix: Vec::new(),
            cached: Arc::new(Vec::new()),
            extra: rows,
        }
    }

    /// The text of every row, for tests that compare the whole document.
    #[cfg(test)]
    pub(crate) fn rows(&self) -> Vec<&str> {
        self.lines().collect()
    }

    /// The text of every row, in document order.
    pub(crate) fn lines(&self) -> impl Iterator<Item = &str> {
        self.prefix
            .iter()
            .chain(self.cached.iter())
            .chain(self.extra.iter())
            .map(String::as_str)
    }

    /// The text of one document row, or `None` when the document has no such row.
    fn line(&self, index: usize) -> Option<&str> {
        if index < self.prefix.len() {
            return self.prefix.get(index).map(String::as_str);
        }
        let index = index - self.prefix.len();
        if index < self.cached.len() {
            return self.cached.get(index).map(String::as_str);
        }
        self.extra
            .get(index - self.cached.len())
            .map(String::as_str)
    }
}

fn paint_transcript_row(
    frame: &mut Frame,
    lines: &TranscriptLines<'_>,
    line: usize,
    row: u16,
    left_pad: usize,
) {
    let mut line = lines.line(line).clone();
    if left_pad > 0 {
        line.spans
            .insert(0, text::span(Style::default(), " ".repeat(left_pad)));
    }
    paint_line(frame, usize::from(row), line);
}

/// The half-block cells one painted row of an image preview covers.
struct PreviewRow {
    /// Screen column of the first thumbnail cell in the row.
    column: u16,
    /// The cells the row paints, one per half-block.
    cells: Vec<PreviewCell>,
}

/// Reads one row as thumbnail cells: optional blank padding, a run of half-block cells carrying
/// their pixel colours, and optional blank padding after them.
///
/// The thumbnail is the only producer of rows built like this, so a row that has any other text
/// in it reports nothing.
fn preview_row_cells(line: &Line<'_>) -> Option<PreviewRow> {
    let mut column = 0usize;
    let mut start = None;
    let mut cells = Vec::new();
    let mut trailing = false;
    for span in &line.spans {
        let content = span.content.as_ref();
        if content.is_empty() {
            continue;
        }
        if !trailing && content.chars().all(|character| character == '▀') {
            let cell = image_protocol::preview_cell(&span.style)?;
            start.get_or_insert(column);
            for _ in 0..content.chars().count() {
                cells.push(cell);
            }
            column += content.chars().count();
            continue;
        }
        if !content.chars().all(|character| character == ' ') {
            return None;
        }
        if cells.is_empty() {
            column += content.chars().count();
        } else {
            trailing = true;
        }
    }
    Some(PreviewRow {
        column: u16::try_from(start?).unwrap_or(u16::MAX),
        cells,
    })
}

/// One run of visible thumbnail rows and the cells they painted.
struct PreviewRun {
    column: u16,
    columns: u16,
    rows: usize,
    cells: Vec<PreviewCell>,
}

/// The thumbnail run starting at visible row `first_row`, when the whole preview is inside the
/// painted window.
///
/// A run that starts or ends against the window edge, with more thumbnail rows on the other side,
/// is part of a preview the window cut: the cells of its missing rows are unknown, so placing it
/// would draw the wrong pixels in a rectangle that is too small. Those rows keep their thumbnail.
fn preview_run(
    lines: &TranscriptLines<'_>,
    start: usize,
    first_row: usize,
    visible: usize,
) -> Option<PreviewRun> {
    let first_line = start + first_row;
    let first = preview_row_cells(lines.line(first_line))?;
    let columns = u16::try_from(first.cells.len()).ok()?;
    if columns == 0 {
        return None;
    }
    if first_line > 0
        && preview_row_cells(lines.line(first_line - 1))
            .is_some_and(|row| row.cells.len() == usize::from(columns))
    {
        return None;
    }
    let mut run = PreviewRun {
        column: first.column,
        columns,
        rows: 1,
        cells: first.cells,
    };
    while run.rows < visible - first_row {
        let Some(next) = preview_row_cells(lines.line(first_line + run.rows)) else {
            break;
        };
        if next.column != run.column || next.cells.len() != usize::from(run.columns) {
            break;
        }
        run.cells.extend(next.cells);
        run.rows += 1;
    }
    let after = first_line + run.rows;
    if after < lines.line_count()
        && preview_row_cells(lines.line(after))
            .is_some_and(|row| row.cells.len() == usize::from(run.columns))
    {
        return None;
    }
    Some(run)
}

/// The screen rectangle a preview run fills.
fn preview_area(run: &PreviewRun, screen_row: usize, left_pad: usize) -> Rect {
    Rect {
        x: u16::try_from(left_pad + usize::from(run.column)).unwrap_or(u16::MAX),
        y: u16::try_from(screen_row).unwrap_or(u16::MAX),
        width: run.columns,
        height: u16::try_from(run.rows).unwrap_or(u16::MAX),
    }
}

/// Blanks one row of the cells the thumbnail painted, so the image is drawn over an empty
/// rectangle instead of over the characters. The row and its columns stay where they were.
fn blank_preview_cells(frame: &mut Frame, area: Rect, offset: u16) {
    let area_frame = frame.area();
    let row = area.y.saturating_add(offset);
    if row >= area_frame.height {
        return;
    }
    let buffer = frame.buffer_mut();
    for column in area.x..area.x.saturating_add(area.width).min(area_frame.width) {
        buffer[(column, row)].reset();
    }
}

#[derive(Clone, Copy)]
enum TranscriptMarkerKind {
    Tool,
    Bash,
    Image,
    MarkdownStart,
    MarkdownEnd,
    ThemeStyle,
    ThinkingStart,
    ThinkingEnd,
    SummaryCardStart,
    SummaryCardEnd,
}

/// Appends one piece of a transcript segment to the atom being parsed and returns the offset just
/// past what it consumed.
///
/// A markdown segment renders its rows here; the surrounding theme-style markers carry the colours
/// the block adds to them. With `stop_at_cut` the piece ends at the markdown renderer's first cut
/// (see [`append_markdown_chunk`]): the rows it rendered do not depend on the text after it, so
/// the next piece continues the segment from the layout this one leaves behind and renders what
/// rendering the whole segment would. A raw piece splits at its first blank line, which its
/// line-per-row rendering also keeps identical. The block parser renders a whole markdown segment
/// through [`append_markdown_chunk`] instead, preparing the segment once for all of its chunks.
#[allow(clippy::too_many_arguments)] // Mirrors the parse state the piece reads.
fn append_transcript_piece(
    atom: &mut TranscriptAtom,
    text: &str,
    start: usize,
    limit: usize,
    markdown_enabled: bool,
    layout: &mut MarkdownLayout,
    width: usize,
    thinking: bool,
    stop_at_cut: bool,
) -> usize {
    let piece = &text[start..limit];
    if markdown_enabled {
        let normalized = widgets::markdown::normalize(piece);
        let source = widgets::markdown::MarkdownSource::new(&normalized, layout);
        return append_markdown_chunk(
            atom,
            text,
            start,
            limit,
            &source,
            0,
            layout,
            width,
            thinking,
            stop_at_cut,
        )
        .0;
    }
    let (content, cut) = if stop_at_cut {
        let cut = piece.find("\n\n").map(|blank| start + blank + 2);
        (
            widgets::text::raw_rows(&text[start..cut.unwrap_or(limit)]),
            cut,
        )
    } else {
        (widgets::text::raw_rows(piece), None)
    };
    append_piece_rows(atom, content, thinking);
    cut.unwrap_or(limit)
}

/// Appends the rows of the markdown segment `source` holds, from its line `first_line` on, to
/// the atom being parsed. That line starts at byte `start` of `text`, and the segment ends at
/// `limit`.
///
/// Returns the offset just past what it consumed and how many lines that was: with `stop_at_cut`
/// the rows end at the renderer's first cut, after which the rows do not depend on the text that
/// follows, so the next chunk continues from the layout this one leaves behind.
#[allow(clippy::too_many_arguments)] // Mirrors the parse state the chunk reads.
fn append_markdown_chunk(
    atom: &mut TranscriptAtom,
    text: &str,
    start: usize,
    limit: usize,
    source: &widgets::markdown::MarkdownSource<'_>,
    first_line: usize,
    layout: &mut MarkdownLayout,
    width: usize,
    thinking: bool,
    stop_at_cut: bool,
) -> (usize, usize) {
    let rows =
        widgets::markdown::markdown_source_rows(source, first_line, layout, width, stop_at_cut);
    let mut content = rows.lines;
    if rows.ends_with_newline {
        if content.is_empty() {
            content.push(Line::default());
        }
        content.push(Line::default());
    }
    let consumed = match rows.used_lines {
        Some(lines) => {
            // Newlines are what the renderer counts lines by, and they are the bytes the text and
            // its tab-expanded copy share, so the line count maps straight back to an offset.
            let end = start
                + text[start..limit]
                    .split_inclusive('\n')
                    .take(lines)
                    .map(str::len)
                    .sum::<usize>();
            (end, lines)
        }
        None => (limit, 0),
    };
    append_piece_rows(atom, content, thinking);
    consumed
}

/// Appends a piece's rows to the atom, in italics inside a thinking run.
fn append_piece_rows(atom: &mut TranscriptAtom, mut content: Vec<Line<'static>>, thinking: bool) {
    if thinking {
        for row in &mut content {
            for span in &mut row.spans {
                span.style = span.style.add_modifier(Modifier::ITALIC);
            }
        }
    }
    atom.append(&content);
}

/// Appends the closer of a fence the markdown segment left open to the atom being parsed.
fn append_markdown_closer(
    atom: &mut TranscriptAtom,
    layout: &MarkdownLayout,
    accumulated_ends_with_newline: bool,
) {
    let mut lines = Vec::new();
    widgets::markdown::close_layout(&mut lines, layout, accumulated_ends_with_newline);
    atom.append(&lines);
}

fn tmux_termfeatures_list_hyperlinks(output: &str) -> bool {
    output
        .split(',')
        .map(str::trim)
        .any(|feature| feature == "hyperlinks")
}

fn probe_tmux_hyperlinks() -> bool {
    use std::process::{Command, Stdio};

    let mut child = match Command::new("tmux")
        .args(["display-message", "-p", "#{client_termfeatures}"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
    let mut output = String::new();
    if stdout.read_to_string(&mut output).is_err() {
        return false;
    }
    tmux_termfeatures_list_hyperlinks(&output)
}

fn hyperlink_capability(
    pi_hyperlinks: Option<&str>,
    term_program: &str,
    terminal_emulator: &str,
    term: &str,
    in_tmux: bool,
    tmux_probe: impl FnOnce() -> bool,
) -> bool {
    match pi_hyperlinks {
        Some("1") => return true,
        Some("0") => return false,
        _ => {}
    }
    let term_program = term_program.to_ascii_lowercase();
    let terminal_emulator = terminal_emulator.to_ascii_lowercase();
    let term = term.to_ascii_lowercase();
    if in_tmux || term.starts_with("tmux") {
        return tmux_probe();
    }
    if term.starts_with("screen") {
        return false;
    }
    terminal_hyperlink_capability_from_names(&term_program, &terminal_emulator, &term)
}

fn terminal_hyperlink_capability_from_names(
    term_program: &str,
    terminal_emulator: &str,
    term: &str,
) -> bool {
    if term_program == "herdr"
        || term_program == "rex"
        || term_program == "kitty"
        || term_program == "ghostty"
        || term_program == "wezterm"
        || term_program == "warpterminal"
        || term_program == "iterm.app"
        || term_program == "vscode"
        || term_program == "zed"
        || term_program == "alacritty"
    {
        return true;
    }
    if env::var_os("KITTY_WINDOW_ID").is_some()
        || env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
        || env::var_os("WEZTERM_PANE").is_some()
        || env::var_os("WARP_SESSION_ID").is_some()
        || env::var_os("WARP_TERMINAL_SESSION_UUID").is_some()
        || env::var_os("ITERM_SESSION_ID").is_some()
        || env::var_os("WT_SESSION").is_some()
        || env::var_os("ALACRITTY_WINDOW_ID").is_some()
    {
        return true;
    }
    term.starts_with("alacritty")
        || term.starts_with("ghostty")
        || terminal_emulator == "jetbrains-jediterm"
}

fn terminal_supports_hyperlinks() -> bool {
    static HYPERLINKS: OnceLock<bool> = OnceLock::new();
    *HYPERLINKS.get_or_init(|| {
        hyperlink_capability(
            env::var("PI_HYPERLINKS").ok().as_deref(),
            &env::var("TERM_PROGRAM").unwrap_or_default(),
            &env::var("TERMINAL_EMULATOR").unwrap_or_default(),
            &env::var("TERM").unwrap_or_default(),
            env::var_os("TMUX").is_some(),
            probe_tmux_hyperlinks,
        )
    })
}

fn terminal_escape_sequence_len(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&0x1b) {
        return None;
    }
    match bytes.get(1).copied()? {
        b'[' => bytes
            .iter()
            .enumerate()
            .skip(2)
            .find(|(_, byte)| (0x40..=0x7e).contains(*byte))
            .map(|(index, _)| index + 1),
        b']' => {
            let mut index = 2;
            while index < bytes.len() {
                if bytes[index] == 0x07 {
                    return Some(index + 1);
                }
                if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'\\') {
                    return Some(index + 2);
                }
                index += 1;
            }
            None
        }
        _ => Some(2),
    }
}

fn terminal_hyperlink_target(href: &str) -> Option<&str> {
    if href.len() > 4096 || href.chars().any(char::is_control) {
        return None;
    }
    let (scheme, target) = href.split_once(':')?;
    if target.is_empty() {
        return None;
    }
    if scheme.eq_ignore_ascii_case("mailto") {
        return Some(href);
    }
    if (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && target.starts_with("//")
    {
        return Some(href);
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Osc8Link {
    params: String,
    url: String,
    terminator: String,
}

fn parse_osc8_sequence(sequence: &str) -> Option<Option<Osc8Link>> {
    let body = sequence.strip_prefix("\x1b]8;")?;
    let terminator = if body.ends_with('\x07') {
        "\x07"
    } else {
        "\x1b\\"
    };
    let body = body
        .strip_suffix('\x07')
        .or_else(|| body.strip_suffix("\x1b\\"))?;
    let (params, url) = body.split_once(';')?;
    if url.is_empty() {
        Some(None)
    } else {
        Some(Some(Osc8Link {
            params: params.to_owned(),
            url: url.to_owned(),
            terminator: terminator.to_owned(),
        }))
    }
}

#[cfg(test)]
fn osc8_open(link: &Osc8Link) -> String {
    format!("\x1b]8;{};{}{}", link.params, link.url, link.terminator)
}

fn osc8_close(link: &Osc8Link) -> String {
    format!("\x1b]8;;{}", link.terminator)
}

/// Tracks SGR attributes and OSC 8 hyperlinks so wrapping can close and reopen them across lines.
///
/// Only the frozen ANSI oracles still wrap: the production pipeline wraps lines.
#[cfg(test)]
#[derive(Default, Clone)]
struct AnsiStyleTracker {
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    blink: bool,
    inverse: bool,
    hidden: bool,
    strikethrough: bool,
    foreground: Option<String>,
    background: Option<String>,
    hyperlink: Option<Osc8Link>,
}

#[cfg(test)]
impl AnsiStyleTracker {
    fn process(&mut self, sequence: &str) {
        if let Some(link) = parse_osc8_sequence(sequence) {
            self.hyperlink = link;
            return;
        }
        if !sequence.ends_with('m') {
            return;
        }
        let Some(parameters) = sequence
            .strip_prefix("\x1b[")
            .and_then(|sequence| sequence.strip_suffix('m'))
        else {
            return;
        };
        if parameters.is_empty() || parameters == "0" {
            self.reset();
            return;
        }
        let parts = parameters.split(';').collect::<Vec<_>>();
        let mut index = 0;
        while index < parts.len() {
            let Ok(code) = parts[index].parse::<u32>() else {
                index += 1;
                continue;
            };
            match code {
                38 | 48 if parts.get(index + 1) == Some(&"5") && parts.get(index + 2).is_some() => {
                    let color = format!("{code};5;{}", parts[index + 2]);
                    if code == 38 {
                        self.foreground = Some(color);
                    } else {
                        self.background = Some(color);
                    }
                    index += 3;
                    continue;
                }
                38 | 48 if parts.get(index + 1) == Some(&"2") && parts.get(index + 4).is_some() => {
                    let color = format!(
                        "{code};2;{};{};{}",
                        parts[index + 2],
                        parts[index + 3],
                        parts[index + 4]
                    );
                    if code == 38 {
                        self.foreground = Some(color);
                    } else {
                        self.background = Some(color);
                    }
                    index += 5;
                    continue;
                }
                0 => self.reset(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                5 => self.blink = true,
                7 => self.inverse = true,
                8 => self.hidden = true,
                9 => self.strikethrough = true,
                21 => self.bold = false,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                25 => self.blink = false,
                27 => self.inverse = false,
                28 => self.hidden = false,
                29 => self.strikethrough = false,
                39 => self.foreground = None,
                49 => self.background = None,
                30..=37 | 90..=97 => self.foreground = Some(code.to_string()),
                40..=47 | 100..=107 => self.background = Some(code.to_string()),
                _ => {}
            }
            index += 1;
        }
    }

    fn reset(&mut self) {
        self.bold = false;
        self.dim = false;
        self.italic = false;
        self.underline = false;
        self.blink = false;
        self.inverse = false;
        self.hidden = false;
        self.strikethrough = false;
        self.foreground = None;
        self.background = None;
        // SGR reset does not affect OSC 8 hyperlink state.
    }

    fn active_codes(&self) -> String {
        let mut codes = Vec::new();
        if self.bold {
            codes.push("1");
        }
        if self.dim {
            codes.push("2");
        }
        if self.italic {
            codes.push("3");
        }
        if self.underline {
            codes.push("4");
        }
        if self.blink {
            codes.push("5");
        }
        if self.inverse {
            codes.push("7");
        }
        if self.hidden {
            codes.push("8");
        }
        if self.strikethrough {
            codes.push("9");
        }
        if let Some(foreground) = &self.foreground {
            codes.push(foreground);
        }
        if let Some(background) = &self.background {
            codes.push(background);
        }
        let mut result = if codes.is_empty() {
            String::new()
        } else {
            format!("\x1b[{}m", codes.join(";"))
        };
        if let Some(link) = &self.hyperlink {
            result.push_str(&osc8_open(link));
        }
        result
    }

    fn line_end_reset(&self) -> String {
        let mut result = String::new();
        if self.underline {
            result.push_str("\x1b[24m");
        }
        if self.strikethrough {
            result.push_str("\x1b[29m");
        }
        if let Some(link) = &self.hyperlink {
            result.push_str(&osc8_close(link));
        }
        result
    }

    fn has_active_codes(&self) -> bool {
        self.bold
            || self.dim
            || self.italic
            || self.underline
            || self.blink
            || self.inverse
            || self.hidden
            || self.strikethrough
            || self.foreground.is_some()
            || self.background.is_some()
            || self.hyperlink.is_some()
    }
}

#[cfg(test)]
fn update_style_tracker_from_text(text: &str, tracker: &mut AnsiStyleTracker) {
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            tracker.process(&rest[..sequence_len]);
            cursor += sequence_len;
        } else {
            cursor += rest.graphemes(true).next().map_or(1, str::len);
        }
    }
}

#[cfg(test)]
fn extract_ansi_codes(text: &str) -> String {
    let mut codes = String::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            codes.push_str(&rest[..sequence_len]);
            cursor += sequence_len;
        } else {
            cursor += rest.graphemes(true).next().map_or(1, str::len);
        }
    }
    codes
}

#[cfg(test)]
fn trim_line_end_keeping_ansi(line: &str) -> String {
    let mut end = line.len();
    let mut suffix = String::new();
    loop {
        let prefix = &line[..end];
        let Some(position) = prefix.rfind('\x1b') else {
            break;
        };
        let sequence_len = terminal_escape_sequence_len(&prefix[position..]).unwrap_or(0);
        if position + sequence_len != prefix.len() || sequence_len == 0 {
            break;
        }
        suffix.insert_str(0, &prefix[position..]);
        end = position;
    }
    let trimmed = line[..end].trim_end_matches(char::is_whitespace);
    format!("{trimmed}{suffix}")
}

fn grapheme_width(grapheme: &str) -> usize {
    if grapheme == "\t" {
        return 3;
    }
    if grapheme.chars().all(char::is_control) && !grapheme.is_empty() {
        return 0;
    }
    let mut characters = grapheme.chars();
    if let (Some(character), None) = (characters.next(), characters.next())
        && (0x1f1e6..=0x1f1ff).contains(&(character as u32))
    {
        return 2;
    }
    grapheme.width()
}

fn visible_width(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    if text.is_ascii() && !text.contains('\x1b') && !text.contains('\t') {
        return text.len();
    }
    let mut width = 0;
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            cursor += sequence_len;
            continue;
        }
        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("cursor points to a non-empty text suffix");
        width += grapheme_width(grapheme);
        cursor += grapheme.len();
    }
    width
}

fn is_cjk_break_grapheme(grapheme: &str) -> bool {
    let Some(character) = grapheme.chars().next() else {
        return false;
    };
    let code = character as u32;
    matches!(code,
        0x2e80..=0x2fff
            | 0x3000..=0x303f
            | 0x3040..=0x30ff
            | 0x3100..=0x312f
            | 0x3130..=0x318f
            | 0x31a0..=0x31bf
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xa960..=0xa97f
            | 0xac00..=0xd7af
            | 0xf900..=0xfaff
            | 0xff00..=0xffef
            | 0x20000..=0x2fa1f
    )
}

#[cfg(test)]
struct WrapToken {
    text: String,
    whitespace: bool,
}

#[cfg(test)]
fn split_tokens_with_ansi(text: &str) -> Vec<WrapToken> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut current_whitespace = None;
    let mut pending = String::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            pending.push_str(&rest[..sequence_len]);
            cursor += sequence_len;
            continue;
        }
        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("cursor points to a non-empty text suffix");
        let whitespace = grapheme.chars().all(char::is_whitespace);
        if is_cjk_break_grapheme(grapheme) {
            if !current.is_empty() {
                tokens.push(WrapToken {
                    text: std::mem::take(&mut current),
                    whitespace: current_whitespace.unwrap_or(false),
                });
            }
            let mut token = std::mem::take(&mut pending);
            token.push_str(grapheme);
            tokens.push(WrapToken {
                text: token,
                whitespace: false,
            });
            current_whitespace = None;
            cursor += grapheme.len();
            continue;
        }
        if current_whitespace.is_some_and(|kind| kind != whitespace) && !current.is_empty() {
            tokens.push(WrapToken {
                text: std::mem::take(&mut current),
                whitespace: current_whitespace.unwrap_or(false),
            });
        }
        if !pending.is_empty() {
            current.push_str(&pending);
            pending.clear();
        }
        current_whitespace = Some(whitespace);
        current.push_str(grapheme);
        cursor += grapheme.len();
    }
    if !pending.is_empty() {
        if current.is_empty() && !tokens.is_empty() {
            tokens
                .last_mut()
                .expect("token exists")
                .text
                .push_str(&pending);
        } else {
            current.push_str(&pending);
        }
    }
    if !current.is_empty() {
        tokens.push(WrapToken {
            text: current,
            whitespace: current_whitespace.unwrap_or(false),
        });
    }
    tokens
}

#[cfg(test)]
fn break_long_word(word: &str, width: usize, tracker: &mut AnsiStyleTracker) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = tracker.active_codes();
    let mut current_width = 0;
    let mut cursor = 0;
    while cursor < word.len() {
        let rest = &word[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            let sequence = &rest[..sequence_len];
            current.push_str(sequence);
            tracker.process(sequence);
            cursor += sequence_len;
            continue;
        }
        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("cursor points to a non-empty word suffix");
        let grapheme_width = grapheme_width(grapheme);
        if current_width + grapheme_width > width {
            current.push_str(&tracker.line_end_reset());
            lines.push(std::mem::take(&mut current));
            current = tracker.active_codes();
            current_width = 0;
        }
        current.push_str(grapheme);
        current_width += grapheme_width;
        cursor += grapheme.len();
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[cfg(test)]
fn wrap_single_line(line: &str, width: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    if visible_width(line) <= width {
        return vec![line.to_owned()];
    }
    let mut wrapped = Vec::new();
    let mut tracker = AnsiStyleTracker::default();
    let tokens = split_tokens_with_ansi(line);
    let mut current = String::new();
    let mut current_width = 0;
    for token in tokens {
        let token_width = visible_width(&token.text);
        if token_width > width && !token.whitespace {
            if !current.is_empty() {
                let mut line_to_wrap = trim_line_end_keeping_ansi(&current);
                line_to_wrap.push_str(&tracker.line_end_reset());
                wrapped.push(line_to_wrap);
                current.clear();
            }
            let mut broken = break_long_word(&token.text, width, &mut tracker);
            let last = broken.pop().unwrap_or_default();
            wrapped.extend(broken);
            current_width = visible_width(&last);
            current = last;
            continue;
        }
        let total = current_width + token_width;
        if total > width && current_width > 0 {
            let mut line_to_wrap = trim_line_end_keeping_ansi(&current);
            if token.whitespace {
                line_to_wrap.push_str(&extract_ansi_codes(&token.text));
                update_style_tracker_from_text(&token.text, &mut tracker);
            }
            line_to_wrap.push_str(&tracker.line_end_reset());
            wrapped.push(line_to_wrap);
            if token.whitespace {
                current = tracker.active_codes();
                current_width = 0;
                continue;
            }
            current = tracker.active_codes();
            current.push_str(&token.text);
            current_width = token_width;
        } else if token.whitespace && total > width && token.text.contains('\x1b') {
            current.push_str(&extract_ansi_codes(&token.text));
        } else {
            current.push_str(&token.text);
            current_width += token_width;
        }
        update_style_tracker_from_text(&token.text, &mut tracker);
    }
    if !current.is_empty() {
        wrapped.push(trim_line_end_keeping_ansi(&current));
    }
    if wrapped.is_empty() {
        vec![String::new()]
    } else {
        wrapped
            .into_iter()
            .map(|line| trim_line_end_keeping_ansi(&line))
            .collect()
    }
}

/// The ANSI wrapper the frozen oracle copies still wrap with.
#[cfg(test)]
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if text.is_empty() {
        return vec![String::new()];
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut result = Vec::new();
    let mut tracker = AnsiStyleTracker::default();
    for input_line in normalized.split('\n') {
        let prefix = if result.is_empty() {
            String::new()
        } else {
            tracker.active_codes()
        };
        let line = format!("{prefix}{input_line}");
        result.extend(wrap_single_line(&line, width));
        update_style_tracker_from_text(input_line, &mut tracker);
    }
    if let Some(last) = result.last_mut()
        && tracker.has_active_codes()
    {
        last.push_str(&tracker.line_end_reset());
        last.push_str("\x1b[0m");
    }
    result
}

fn active_osc8_close(prefix: &str) -> String {
    if !prefix.contains("\x1b]8;") {
        return String::new();
    }
    let mut active = None;
    let mut cursor = 0;
    while cursor < prefix.len() {
        let rest = &prefix[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            if let Some(link) = parse_osc8_sequence(&rest[..sequence_len]) {
                active = link;
            }
            cursor += sequence_len;
        } else {
            cursor += rest.graphemes(true).next().map_or(1, str::len);
        }
    }
    active.map_or_else(String::new, |link| osc8_close(&link))
}

struct PromptLayout {
    lines: Vec<String>,
    cursor_row: usize,
    cursor_column: usize,
    cursor_positions: Vec<(usize, usize)>,
}

fn layout_prompt_input(prompt: &str, cursor: usize, width: usize) -> PromptLayout {
    let width = width.max(1);
    let graphemes = prompt.graphemes(true).collect::<Vec<_>>();
    let cursor = cursor.min(graphemes.len());
    let mut lines = vec![String::new()];
    let mut line_width = 0usize;
    let mut cursor_positions = Vec::with_capacity(graphemes.len() + 1);

    for grapheme in graphemes.iter().copied() {
        if grapheme == "\n" {
            cursor_positions.push(if line_width >= width {
                (lines.len(), 0)
            } else {
                (lines.len() - 1, line_width)
            });
            lines.push(String::new());
            line_width = 0;
            continue;
        }

        let grapheme_width = grapheme.width();
        if line_width > 0 && line_width.saturating_add(grapheme_width) > width {
            lines.push(String::new());
            line_width = 0;
        }
        cursor_positions.push((lines.len() - 1, line_width));
        lines
            .last_mut()
            .expect("prompt layout has an input line")
            .push_str(grapheme);
        line_width = line_width.saturating_add(grapheme_width);
    }

    if line_width >= width {
        lines.push(String::new());
        cursor_positions.push((lines.len() - 1, 0));
    } else {
        cursor_positions.push((lines.len() - 1, line_width));
    }
    let (cursor_row, cursor_column) = cursor_positions[cursor];
    PromptLayout {
        lines,
        cursor_row,
        cursor_column,
        cursor_positions,
    }
}

/// The grapheme boundary of `layout` nearest the input cell `mouse` points at.
///
/// The row and column are clamped to the painted input rows, so a drag that leaves the editor
/// still maps to its nearest edge instead of the layout's last row.
fn prompt_grapheme_at(layout: &PromptLayout, hit: EditorInputHit, mouse: MouseEvent) -> usize {
    let visible_row =
        usize::from(mouse.row.saturating_sub(hit.first_row)).min(hit.rows.saturating_sub(1));
    let line_index = (hit.scroll + visible_row).min(layout.lines.len().saturating_sub(1));
    let target = usize::from(mouse.column).saturating_sub(hit.padding);
    let target = layout
        .lines
        .get(line_index)
        .map_or(0, |line| target.min(display_width(line)));
    layout
        .cursor_positions
        .iter()
        .enumerate()
        .filter(|(_, (row, _))| *row == line_index)
        .min_by_key(|(_, (_, column))| column.abs_diff(target))
        .map(|(index, _)| index)
        .unwrap_or_else(|| layout.cursor_positions.len().saturating_sub(1))
}

/// The display-column range, inclusive, that `selection` covers on one layout row, or `None` when
/// the row carries none of the selected graphemes.
///
/// `cursor_positions` maps every grapheme to its row and start column, so the range follows the
/// editor's own wrapping; zero-width graphemes and newlines mark no cell.
pub(crate) fn prompt_selection_columns(
    prompt: &str,
    layout: &PromptLayout,
    selection: &PromptSelection,
    line_index: usize,
) -> Option<(usize, usize)> {
    let graphemes = prompt.graphemes(true).collect::<Vec<_>>();
    let (first, last) = selection.ordered();
    let last = last.min(graphemes.len());
    let first = first.min(last);
    let mut start: Option<usize> = None;
    let mut end = 0usize;
    for (index, grapheme) in graphemes.iter().enumerate().take(last).skip(first) {
        let Some(&(row, column)) = layout.cursor_positions.get(index) else {
            continue;
        };
        if row != line_index {
            continue;
        }
        let width = grapheme_width(grapheme);
        if width == 0 {
            continue;
        }
        start = Some(start.map_or(column, |start| start.min(column)));
        end = end.max(column + width);
    }
    start.map(|start| (start, end.saturating_sub(1)))
}

pub(crate) fn display_width(text: &str) -> usize {
    visible_width(text)
}

fn truncate_fragment_to_width(text: &str, max_width: usize) -> (String, usize) {
    let mut result = String::new();
    let mut pending = String::new();
    let mut kept_width = 0;
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            pending.push_str(&rest[..sequence_len]);
            cursor += sequence_len;
            continue;
        }
        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("cursor points to a non-empty text suffix");
        let grapheme_width = grapheme_width(grapheme);
        if kept_width + grapheme_width > max_width {
            break;
        }
        result.push_str(&pending);
        pending.clear();
        result.push_str(grapheme);
        kept_width += grapheme_width;
        cursor += grapheme.len();
    }
    (result, kept_width)
}

fn finalize_truncated_result(
    prefix: &str,
    prefix_width: usize,
    ellipsis: &str,
    ellipsis_width: usize,
    max_width: usize,
    pad: bool,
) -> String {
    let reset = "\x1b[0m";
    let hyperlink_close = active_osc8_close(prefix);
    let mut result = format!("{prefix}{hyperlink_close}{reset}");
    if !ellipsis.is_empty() {
        result.push_str(ellipsis);
        result.push_str(reset);
    }
    if pad {
        result.push_str(&" ".repeat(max_width.saturating_sub(prefix_width + ellipsis_width)));
    }
    result
}

fn truncate_to_width(text: &str, max_width: usize, ellipsis: &str, pad: bool) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.is_empty() {
        return if pad {
            " ".repeat(max_width)
        } else {
            String::new()
        };
    }
    let text_width = visible_width(text);
    if text_width <= max_width {
        return if pad {
            format!("{text}{}", " ".repeat(max_width - text_width))
        } else {
            text.to_owned()
        };
    }
    let ellipsis_width = visible_width(ellipsis);
    if ellipsis_width >= max_width {
        let (fragment, fragment_width) = truncate_fragment_to_width(text, max_width);
        if fragment_width == 0 {
            return if pad {
                " ".repeat(max_width)
            } else {
                String::new()
            };
        }
        return finalize_truncated_result("", 0, &fragment, fragment_width, max_width, pad);
    }
    let target_width = max_width - ellipsis_width;
    let (fragment, fragment_width) = truncate_fragment_to_width(text, target_width);
    finalize_truncated_result(
        &fragment,
        fragment_width,
        ellipsis,
        ellipsis_width,
        max_width,
        pad,
    )
}

fn normalize_prompt_newlines(prompt: String) -> String {
    prompt.replace("\r\n", "\n").replace('\r', "\n")
}

fn is_ascii_word_character(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BracketedPasteTarget {
    Login,
    ImSetup,
    ModelPicker,
    ScopedModels,
    SessionPicker,
    TreeSearch,
    Search,
    Prompt,
    Interaction,
    Ignored,
}

fn bracketed_paste_target(app: &App) -> BracketedPasteTarget {
    if app.search.is_some() {
        return BracketedPasteTarget::Search;
    }
    if app.login.is_some() {
        return BracketedPasteTarget::Login;
    }
    if app.im_setup.is_some() {
        return BracketedPasteTarget::ImSetup;
    }
    if app.model_picker.is_some() {
        return BracketedPasteTarget::ModelPicker;
    }
    if app.scoped_models_editor.is_some() {
        return BracketedPasteTarget::ScopedModels;
    }
    if app
        .session_picker
        .as_ref()
        .is_some_and(|picker| picker.rename.is_none())
    {
        return BracketedPasteTarget::SessionPicker;
    }
    if app
        .branch_picker
        .as_ref()
        .is_some_and(|picker| matches!(picker.kind, BranchPickerKind::Tree))
        && app.tree_label_edit.is_none()
    {
        return BracketedPasteTarget::TreeSearch;
    }
    if app.access_panel.is_some()
        || app.theme_picker.is_some()
        || app.permission_preset_picker.is_some()
        || app.thinking_picker.is_some()
        || app.session_picker.is_some()
        || app.settings_picker.is_some()
        || app.warnings_picker.is_some()
        || app.trust_picker.is_some()
        || app.branch_picker.is_some()
        || app.durable_panel.is_some()
        || app.tool_detail_focus.is_some()
        || app.show_todos
        || app.show_goal
    {
        return BracketedPasteTarget::Ignored;
    }
    if is_question_interaction(app) {
        return BracketedPasteTarget::Interaction;
    }
    if prompt_paste_target_available(app) {
        return BracketedPasteTarget::Prompt;
    }
    BracketedPasteTarget::Ignored
}

/// Route a bracketed paste without bypassing login, pickers, panels, or the
/// permission interaction. Returns whether prompt autocomplete should refresh.
fn route_bracketed_paste(app: &mut App, text: &str) -> bool {
    match bracketed_paste_target(app) {
        BracketedPasteTarget::Login => {
            login::handle_paste(app, text);
            false
        }
        BracketedPasteTarget::ImSetup => {
            im_setup::handle_paste(app, text);
            false
        }
        BracketedPasteTarget::ModelPicker => {
            let pasted = single_line_paste(text);
            let mut picker = app.model_picker.take();
            if let Some(picker) = picker.as_mut() {
                picker.query.insert(&pasted);
                picker.refilter(
                    app.model_picker_scope,
                    &app.scoped_models,
                    app.current_model_value.as_deref(),
                    app.default_model_value.as_deref(),
                );
                picker.selected = 0;
            }
            app.model_picker = picker;
            false
        }
        BracketedPasteTarget::ScopedModels => {
            let pasted = single_line_paste(text);
            app.scoped_models_query.insert(&pasted);
            clamp_scoped_models_selection(app);
            false
        }
        BracketedPasteTarget::SessionPicker => {
            let pasted = single_line_paste(text);
            if let Some(picker) = app.session_picker.as_mut() {
                picker.query.insert(&pasted);
                picker.refilter();
                picker.selected = 0;
            }
            false
        }
        BracketedPasteTarget::TreeSearch => {
            let pasted = single_line_paste(text);
            if let Some(picker) = app.branch_picker.as_mut() {
                if let Some(tree) = picker.tree.as_mut() {
                    tree.search_query.insert(&pasted);
                    tree.folded.clear();
                }
                refresh_branch_picker_tree(picker);
            }
            false
        }
        BracketedPasteTarget::Search => {
            insert_transcript_search_paste(app, text);
            false
        }
        BracketedPasteTarget::Prompt => {
            app.insert_prompt_paste(text);
            true
        }
        BracketedPasteTarget::Interaction => {
            for character in normalize_bracketed_paste(text).chars() {
                app.insert_interaction_char(character);
            }
            false
        }
        BracketedPasteTarget::Ignored => false,
    }
}

/// Keeps the scoped-models selection on a row after the search query changed.
fn clamp_scoped_models_selection(app: &mut App) {
    let Some(editor) = app.scoped_models_editor.as_mut() else {
        return;
    };
    let filtered = filtered_scoped_models_indices(&editor.items, &app.scoped_models_query);
    editor.selected = editor.selected.min(filtered.len().saturating_sub(1));
}

/// A bracketed paste as the single line a query row can hold: its line breaks become spaces.
fn single_line_paste(text: &str) -> String {
    normalize_bracketed_paste(text).replace('\n', " ")
}

fn normalize_bracketed_paste(text: &str) -> String {
    let decoded = decode_tmux_csi_u_control_keys(text);
    let normalized = decoded
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ");
    normalized
        .chars()
        .filter(|ch| *ch == '\n' || *ch as u32 >= 32)
        .collect()
}

fn parse_prompt_paste_marker(text: &str, start: usize) -> Option<(u64, usize, usize)> {
    const PREFIX: &str = "[paste #";
    if !text.get(start..)?.starts_with(PREFIX) {
        return None;
    }

    let bytes = text.as_bytes();
    let id_start = start + PREFIX.len();
    let mut id_end = id_start;
    while bytes.get(id_end).is_some_and(u8::is_ascii_digit) {
        id_end += 1;
    }
    if id_end == id_start {
        return None;
    }
    let id = text.get(id_start..id_end)?.parse::<u64>().ok()?;

    let mut end = id_end;
    match *bytes.get(end)? {
        b']' => end += 1,
        b' ' => {
            end += 1;
            let has_line_prefix = bytes.get(end) == Some(&b'+');
            if has_line_prefix {
                end += 1;
            }
            let count_start = end;
            while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            if end == count_start {
                return None;
            }
            let suffix: &[u8] = if has_line_prefix {
                b" lines]"
            } else {
                b" chars]"
            };
            if bytes.get(end..end + suffix.len())? != suffix {
                return None;
            }
            end += suffix.len();
        }
        _ => return None,
    }

    Some((id, id_end, end))
}

fn prompt_paste_marker_spans(
    text: &str,
    pastes: &BTreeMap<u64, Arc<str>>,
) -> Vec<PromptPasteMarker> {
    const PREFIX: &str = "[paste #";
    let mut markers = Vec::new();
    let mut search_from = 0;
    while let Some(offset) = text.get(search_from..).and_then(|tail| tail.find(PREFIX)) {
        let start = search_from + offset;
        if let Some((id, _, end)) = parse_prompt_paste_marker(text, start)
            && pastes.contains_key(&id)
        {
            markers.push(PromptPasteMarker {
                id,
                byte_start: start,
                byte_end: end,
            });
            search_from = end;
            continue;
        }
        search_from = start + PREFIX.len();
    }
    markers
}

fn replace_paste_marker_id(text: &str, target_id: u64, contents: &str) -> String {
    const PREFIX: &str = "[paste #";
    let mut output = String::with_capacity(text.len());
    let mut copied_through = 0;
    let mut search_from = 0;
    while let Some(offset) = text.get(search_from..).and_then(|tail| tail.find(PREFIX)) {
        let start = search_from + offset;
        if let Some((id, _, end)) = parse_prompt_paste_marker(text, start) {
            if id == target_id {
                output.push_str(&text[copied_through..start]);
                output.push_str(contents);
                copied_through = end;
            }
            search_from = end;
            continue;
        }
        search_from = start + PREFIX.len();
    }
    output.push_str(&text[copied_through..]);
    output
}

fn renumber_prompt_paste_markers(text: &str, removed_id: u64) -> String {
    const PREFIX: &str = "[paste #";
    let mut output = String::with_capacity(text.len());
    let mut copied_through = 0;
    let mut search_from = 0;
    while let Some(offset) = text.get(search_from..).and_then(|tail| tail.find(PREFIX)) {
        let start = search_from + offset;
        if let Some((id, id_end, end)) = parse_prompt_paste_marker(text, start) {
            if id > removed_id {
                output.push_str(&text[copied_through..start]);
                output.push_str(&format!("[paste #{}", id - 1));
                output.push_str(&text[id_end..end]);
                copied_through = end;
            }
            search_from = end;
            continue;
        }
        search_from = start + PREFIX.len();
    }
    output.push_str(&text[copied_through..]);
    output
}

fn decode_tmux_csi_u_control_keys(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'[') {
            let digits_start = index + 2;
            let mut digits_end = digits_start;
            while bytes.get(digits_end).is_some_and(u8::is_ascii_digit) {
                digits_end += 1;
            }
            if digits_end > digits_start
                && bytes.get(digits_end..digits_end + 3) == Some(&b";5u"[..])
                && let Ok(codepoint) = text[digits_start..digits_end].parse::<u32>()
                && ((97..=122).contains(&codepoint) || (65..=90).contains(&codepoint))
            {
                let control_code = if codepoint >= 97 {
                    codepoint - 96
                } else {
                    codepoint - 64
                };
                if let Some(ch) = char::from_u32(control_code) {
                    output.push(ch);
                    index = digits_end + 3;
                    continue;
                }
            }
        }

        let ch = text[index..]
            .chars()
            .next()
            .expect("index remains at a UTF-8 boundary");
        output.push(ch);
        index += ch.len_utf8();
    }

    output
}

fn sanitize_terminal_text(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch == '\n' || !ch.is_control() {
                ch
            } else {
                '�'
            }
        })
        .collect()
}

fn sanitize_single_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

/// Split a `defaultModel` setting into an optional provider filter and a model ID.
///
/// The setting accepts Pi's `provider/model` form (split at the first slash so model IDs may
/// contain slashes) or a bare model ID, which keeps Pi's initial-provider choice.
fn default_model_identity(value: &str) -> Option<(Option<&str>, &str)> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    match value.split_once('/') {
        Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
            Some((Some(provider), model))
        }
        Some(_) => None,
        None => Some((None, value)),
    }
}

/// The footer's model label while no provider is signed in, as Pi shows it.
const SIGNED_OUT_MODEL_LABEL: &str = "no-model";

/// What a signed-out tab says when it opens and when it holds a prompt back.
const SIGNED_OUT_STATUS: &str =
    "Not signed in · run /login to sign in to a provider, or set a provider API key and restart";

/// The provider a signed-out session is created on. Its chat API accepts a client without a
/// credential, so the session can exist before any login.
const SIGNED_OUT_PROVIDER: &str = "anthropic";

/// The model id a signed-out session is created with. It names no catalog model, so it never
/// equals a model a login makes available: switching to any real model after `/login` replaces
/// the session's credential-less provider client instead of keeping it as the same model.
const SIGNED_OUT_MODEL: &str = "no-model";

/// The provider and model a TUI with no signed-in provider starts its sessions on. Prompts are
/// held back while a tab uses it, so no request ever reaches the provider with it.
fn signed_out_placeholder_model() -> Result<(ProviderKind, String)> {
    Ok((
        SIGNED_OUT_PROVIDER.parse::<ProviderKind>()?,
        SIGNED_OUT_MODEL.to_owned(),
    ))
}

/// Prefer the configured `defaultModel` over Pi's initial-model pick when it names an
/// authenticated model. A bare model ID keeps the provider Pi's resolver selected.
fn select_configured_default_model<'a>(
    providers: &'a [ConfiguredProviderModels],
    default_model: Option<&str>,
) -> Option<(&'a ConfiguredProviderModels, &'a ModelRecord)> {
    let (provider_filter, model_id) = default_model_identity(default_model?)?;
    match provider_filter {
        Some(provider_id) => providers.iter().find_map(|provider| {
            (provider.provider.id() == provider_id)
                .then(|| {
                    provider
                        .models
                        .iter()
                        .find(|model| model.id == model_id)
                        .map(|model| (provider, model))
                })
                .flatten()
        }),
        None => {
            let (provider, _) = vanora_core::select_configured_chat_model(providers)?;
            provider
                .models
                .iter()
                .find(|model| model.id == model_id)
                .map(|model| (provider, model))
        }
    }
}

fn restore_session_model_selection(
    args: &mut Args,
    snapshot: &vanora_core::SessionSnapshot,
) -> Result<()> {
    if args.provider.is_some()
        || args.model.is_some()
        || args.api.is_some()
        || env::var_os("VANORA_PROVIDER").is_some()
    {
        return Ok(());
    }

    let Some(selection) = vanora_core::persisted_model_selection(snapshot)? else {
        return Ok(());
    };
    args.provider = Some(selection.provider);
    args.model = Some(selection.model_id);
    args.api = selection
        .api
        .as_deref()
        .map(|api| api.parse::<ProviderApi>())
        .transpose()?;
    Ok(())
}

fn validate_provider_api(provider: &ProviderKind, api: Option<ProviderApi>) -> Result<()> {
    let apis = provider.chat_apis();
    if apis.is_empty() {
        bail!("provider {} does not expose a chat API", provider.id());
    }
    if let Some(api) = api
        && !apis.contains(&api)
    {
        bail!(
            "provider {} does not use {api}; choose from {}",
            provider.id(),
            apis.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod perf_bench;
#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
