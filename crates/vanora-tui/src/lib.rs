//! Terminal frontend for the headless Vanora runtime.
//!
//! A persistent `AgentSession` lives in a background task. This frontend edits
//! prompts, streams agent events into a scrollable transcript, and keeps the
//! conversation open until the user closes the screen.

mod commands;
mod frame;
pub(crate) mod image_protocol;
mod input;
mod keymap;
mod login;
mod paint;
mod preferences;
mod program_status;
mod theme;
mod widgets;

use std::{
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
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    execute,
    style::{Print, ResetColor},
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use frame::FrameClock;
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
    CancellationToken, CompactionEntryData, ConfiguredProviderModels, EntryId, GoalState,
    GoalStatus, LocalToolFileSystem, ModelConfig, ModelCycleDirection, ModelRecord,
    NavigateTreeOptions, PermissionMode, PromptTemplateCommand, PromptTemplates, ProviderApi,
    ProviderKind, ProviderRequestOptions, QueueMode, RawImageContent, RunConfig, ScopedModel,
    SessionDefaults, SessionId, SessionReadHandle, SessionStore, Skill, SkillCatalog,
    TaskCompletionNotificationMode, TaskCompletionOutcome, ThinkingLevel, ThinkingSelection,
    TodoItem, TodoState, TodoStatus, ToolExecutionMode, ToolFileSystem, ToolPath, VanoraSettings,
    interaction::{
        InteractionClient, InteractionEvent, InteractionKind, InteractionReceiver,
        InteractionRequest, InteractionResponse, PermissionDecision, PlanDecision,
    },
    plugins::{PluginCommandSpec, PluginLoadConfig, PluginManager, load_plugins},
};
use vanora_protocol::{
    CompactResult, InteractionKind as RpcInteractionKind,
    InteractionResponse as RpcInteractionResponse, InteractionResponseMessage,
    InteractionResponseType, MAX_WEBSOCKET_MESSAGE_BYTES,
    PermissionDecision as RpcPermissionDecision, PlanDecision as RpcPlanDecision,
    QueuedInputResult, RpcCommand, RpcCycleDirection, RpcInputRecord, RpcOutputRecord,
    RpcQueueMode, RpcThinkingLevel,
};
use widgets::{markdown::MarkdownLayout, text};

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

    /// Claude-Code-style preset: plan, default, accept-edits, dont-ask, allow, or bypass.
    #[arg(long, value_name = "PRESET")]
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
            Self::Local(local) => Ok(Tab::new(NewTabParams {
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
            })),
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

    async fn create_resumed_tab(
        &self,
        id: usize,
        session_id: SessionId,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Result<Tab> {
        match self {
            Self::Local(local) => {
                let session = AgentSession::resume(
                    local.settings.run_config(),
                    local.settings.store.clone(),
                    session_id,
                )?;
                let transcript = transcript_from_session(&local.settings.store, session_id)?;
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
                Ok(tab)
            }
            Self::Remote(_) => bail!("resume is not available for remote tabs"),
        }
    }

    async fn create_branched_tab(
        &self,
        id: usize,
        source_id: SessionId,
        point: BranchPoint,
        event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
    ) -> Result<Tab> {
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
                let transcript = transcript_from_session(&local.settings.store, branch.id)?;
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
                Ok(tab)
            }
            Self::Remote(_) => bail!("branch selection is not available for remote tabs"),
        }
    }
}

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
    QueueModesInfo {
        steering: Option<QueueMode>,
        follow_up: Option<QueueMode>,
        error: Option<String>,
        announce: bool,
    },
    CommandRefreshFailed(String),
    Agent(AgentEvent),
    AgentState {
        goal: GoalState,
        todos: TodoState,
        plan_active: bool,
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
    SessionNameInfo(Option<String>),
    SessionInfoFinished {
        session_name: Option<String>,
        session_file: Option<PathBuf>,
        stats: Option<vanora_core::SessionStatsSnapshot>,
        error: Option<String>,
        uncertain: bool,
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
        previous_session_id: Option<String>,
        session_id: Option<String>,
    },
    SessionUnavailable {
        message: String,
        previous_session_id: Option<String>,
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
                            PlanDecision::AcceptEdits => RpcPlanDecision::AcceptEdits,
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

#[derive(Clone, Debug)]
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
    /// Apply a user-requested goal action through the owning session.
    Goal(serde_json::Value),
    /// Apply a user-requested plan-mode action through the owning session.
    Plan(serde_json::Value),
}

struct PendingRemotePrompt {
    text: String,
    image_count: usize,
}

struct ToolCallDetails {
    name: String,
    input: Value,
    output: Option<String>,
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

struct ScopedModelsEditor {
    items: Vec<ScopedModelsEditorItem>,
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
    query: String,
    selected: usize,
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

struct ThinkingPicker {
    items: Vec<PromptAutocompleteItem>,
    selected: usize,
}

struct SessionPicker {
    items: Vec<SessionPickerItem>,
    selected: usize,
    rename: Option<SessionRenameEditor>,
    query: String,
    scope: SessionScope,
    /// The session awaiting a delete confirmation; `None` keeps normal picker input.
    pending_delete: Option<SessionId>,
    sort: SessionSort,
    /// The current tab's working directory; the `Current` scope filters on it and `None` behaves
    /// like `All`.
    current_dir: Option<PathBuf>,
}

struct SessionRenameEditor {
    session_id: SessionId,
    name: String,
    cursor: usize,
}

struct SessionPickerItem {
    id: SessionId,
    name: String,
    entries: usize,
    cwd: Option<PathBuf>,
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

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Current => "Current",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionSort {
    Recent,
    Name,
}

impl SessionSort {
    fn toggle(self) -> Self {
        match self {
            Self::Recent => Self::Name,
            Self::Name => Self::Recent,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Recent => "Recent",
            Self::Name => "Name",
        }
    }
}

/// The sessions the picker shows: `Current` keeps the sessions created in the tab's working
/// directory, and a non-empty query keeps the names or ids that contain it, case-insensitively.
/// `Recent` keeps the store's newest-first order; `Name` sorts by lowercased name.
fn filtered_session_picker_items<'a>(
    items: &'a [SessionPickerItem],
    query: &str,
    scope: SessionScope,
    current_dir: Option<&Path>,
    sort: SessionSort,
) -> Vec<&'a SessionPickerItem> {
    let query = query.to_lowercase();
    let mut filtered = items
        .iter()
        .filter(|item| match scope {
            SessionScope::All => true,
            SessionScope::Current => {
                current_dir.is_some_and(|dir| item.cwd.as_deref() == Some(dir))
            }
        })
        .filter(|item| {
            query.is_empty()
                || item.name.to_lowercase().contains(&query)
                || item.id.to_string().to_lowercase().contains(&query)
        })
        .collect::<Vec<_>>();
    if sort == SessionSort::Name {
        filtered.sort_by_cached_key(|item| item.name.to_lowercase());
    }
    filtered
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
    tree: Option<SessionTreeState>,
}

struct BranchPickerItem {
    point: BranchPoint,
    label: String,
    prompt: Option<String>,
    entry_id: Option<EntryId>,
    has_children: bool,
    folded: bool,
}

#[derive(Clone)]
struct SessionTreeNode {
    parent_id: Option<EntryId>,
    children: Vec<EntryId>,
    text: String,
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
    search_query: String,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SettingsRow {
    Model,
    ThinkingLevel,
    Theme,
    AutoCompaction,
    AutoRetry,
    TaskCompletionNotifications,
    SteeringMode,
    FollowUpMode,
    EditorPadding,
    OutputPadding,
    AutocompleteMaxVisible,
    HideThinking,
    QuietStartup,
    DoubleEscape,
    TreeFilter,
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
    CodeIndent,
}

impl SettingsRow {
    fn label(self) -> &'static str {
        match self {
            Self::Model => "Model",
            Self::ThinkingLevel => "Thinking level",
            Self::Theme => "Theme",
            Self::AutoCompaction => "Auto-compaction",
            Self::AutoRetry => "Auto-retry",
            Self::TaskCompletionNotifications => "Task completion notifications",
            Self::SteeringMode => "Steering mode",
            Self::FollowUpMode => "Follow-up mode",
            Self::EditorPadding => "Editor padding",
            Self::OutputPadding => "Output padding",
            Self::AutocompleteMaxVisible => "Autocomplete max items",
            Self::HideThinking => "Hide thinking blocks",
            Self::QuietStartup => "Quiet startup",
            Self::DoubleEscape => "Double-Escape action",
            Self::TreeFilter => "Tree filter",
            Self::SkillCommands => "Skill commands",
            Self::ShowImages => "Show images",
            Self::ImageWidth => "Image width",
            Self::AutoResizeImages => "Auto-resize images",
            Self::BlockImages => "Block images",
            Self::HardwareCursor => "Hardware cursor",
            Self::TerminalProgress => "Terminal progress",
            Self::Scrollbar => "Fullscreen scrollbar",
            Self::CopyOnSelect => "Copy on select",
            Self::WheelScroll => "Wheel scroll lines",
            Self::Mermaid => "Mermaid diagrams",
            Self::CodeIndent => "Code block indent",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Model => "Select the model for this session",
            Self::ThinkingLevel => "Reasoning effort for the current model",
            Self::Theme => "Color theme for the interface",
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
            Self::EditorPadding => "Horizontal padding for input editor (0-3)",
            Self::OutputPadding => {
                "Horizontal padding for messages, tool output, and command output"
            }
            Self::AutocompleteMaxVisible => "Max visible items in autocomplete dropdown (3-20)",
            Self::HideThinking => {
                "Start with thinking blocks hidden; the thinking toggle flips them"
            }
            Self::QuietStartup => "Hide the startup logo, key hints, and onboarding rows",
            Self::DoubleEscape => {
                "Action for pressing Escape twice in an empty editor: none, tree, or fork"
            }
            Self::TreeFilter => {
                "Initial session tree filter: default, no-tools, user-only, labeled-only, or all"
            }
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
                "Fullscreen transcript scrollbar: auto shows it only when rows overflow, always, or hidden"
            }
            Self::CopyOnSelect => "Copy a mouse selection to the clipboard when the drag ends",
            Self::WheelScroll => {
                "Transcript rows per mouse wheel notch: auto, or a value from 1 to 100"
            }
            Self::Mermaid => {
                "Render supported mermaid fences as diagrams, or keep them as code blocks"
            }
            Self::CodeIndent => "Indentation in front of fenced code lines",
        }
    }
}

struct Transcript {
    text: String,
    tool_details: BTreeMap<u64, ToolCallDetails>,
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
    cache: RefCell<Option<RenderCache>>,
}

impl Default for Transcript {
    fn default() -> Self {
        Self {
            text: String::new(),
            tool_details: BTreeMap::new(),
            call_detail_ids: HashMap::new(),
            next_detail_id: 0,
            image_preview_count: 0,
            inline_previews: Vec::new(),
            image_previews_enabled: true,
            image_width_cells: TOOL_IMAGE_THUMBNAIL_WIDTH,
            tool_order: Vec::new(),
            detail_revisions: BTreeMap::new(),
            text_revision: 0,
            cache: RefCell::new(None),
        }
    }
}

const TOOL_DETAIL_MARKER_PREFIX: &str = "\u{e000}vanora-tool:";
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

/// Theme background token that paints a user message as a full-width band.
const USER_MESSAGE_BACKGROUND_TOKEN: &str = "userMessageBg";
const THINKING_START_MARKER: &str = "\u{e000}vanora-thinking:start\u{e001}";
const THINKING_END_MARKER: &str = "\u{e000}vanora-thinking:end\u{e001}";
const MAX_TOOL_IMAGE_PREVIEWS: usize = 3;
const MAX_TRANSCRIPT_IMAGE_PREVIEWS: usize = 24;
const MAX_MESSAGE_IMAGE_PREVIEWS: usize = 3;
const MAX_TOOL_OUTPUT_UPDATE_BYTES: usize = 50 * 1024;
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

    fn note_detail_change(&mut self, detail_id: u64) {
        let revision = self.detail_revisions.entry(detail_id).or_insert(0);
        *revision = revision.wrapping_add(1);
    }

    fn escape_reserved_markers(value: &str) -> String {
        value
            .replace(TOOL_DETAIL_MARKER_PREFIX, "\u{e000}vanora-text:")
            .replace(TRANSCRIPT_IMAGE_MARKER_PREFIX, "\u{e000}vanora-text:")
            .replace(MARKDOWN_MARKER_PREFIX, "\u{e000}vanora-text:")
            .replace(TRANSCRIPT_THEME_STYLE_MARKER_PREFIX, "\u{e000}vanora-text:")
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
            detail.output_truncated = true;
        }
        let output = detail.output.get_or_insert_with(String::new);
        output.push_str(delta);
        detail.output_truncated |= trim_tool_output_tail(output);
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
        let key = RenderKey::new(
            expanded_details,
            false,
            focused_detail,
            width,
            workspace_root,
            hide_thinking,
            toggled_thinking,
            tool_details_key,
        );
        self.refresh_render_cache(&key);
        let cache = self.cache.borrow();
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
        let key = RenderKey::new(
            request.expanded,
            request.all_tool_details_expanded,
            request.focused,
            request.width,
            request.workspace_root,
            request.hide_thinking,
            request.toggled_thinking,
            request.tool_details_key,
        );
        self.refresh_render_cache(&key);
        let cache = self.cache.borrow();
        let cache = cache.as_ref().expect("render cache was refreshed");
        f(&RenderedTranscript {
            blocks: &cache.blocks,
            line_starts: &cache.line_starts,
            tool_detail_lines: &cache.tool_detail_lines,
            thinking_hit_lines: &cache.thinking_hit_lines,
            focused_line: cache.focused_line,
        })
    }

    fn refresh_render_cache(&self, key: &RenderKey) {
        let mut slot = self.cache.borrow_mut();
        let rebuild = match slot.as_ref() {
            None => true,
            Some(cache) => cache.key != *key || self.text.len() < cache.consumed,
        };
        if rebuild {
            *slot = Some(self.build_render_cache(key));
            return;
        }
        let cache = slot.as_mut().expect("render cache is present");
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
                    | TranscriptBlockKind::Thinking => true,
                }
        }));
        let mut dirty_from = None;
        if cache.text_revision != self.text_revision || cache.text_len != self.text.len() {
            dirty_from = Some(self.refresh_render_cache_tail(cache, key));
        }
        if let Some(index) = self.refresh_render_cache_tool_details(cache, key) {
            dirty_from = Some(dirty_from.map_or(index, |current: usize| current.min(index)));
        }
        if let Some(from) = dirty_from {
            cache.refresh_summaries_from(from);
        }
    }

    fn build_render_cache(&self, key: &RenderKey) -> RenderCache {
        let mut state = TranscriptParseState::default();
        let blocks = self.parse_transcript_blocks(&self.text, 0, self.text.len(), &mut state, key);
        let mut cache = RenderCache {
            key: key.clone(),
            consumed: self.text.len(),
            markdown: MarkdownLayout::default(),
            in_markdown: false,
            in_user_message_band: false,
            carried_style: CarriedStyle::default(),
            thinking: ThinkingParsePoint::default(),
            blocks,
            text_len: self.text.len(),
            text_revision: self.text_revision,
            line_starts: Vec::new(),
            tool_detail_lines: Vec::new(),
            thinking_hit_lines: Vec::new(),
            focused_line: None,
        };
        cache.adopt_tail_state();
        cache.refresh_summaries();
        cache
    }

    /// Re-parses the open tail block (and anything appended after it), returning the index of the
    /// first block it rebuilt.
    fn refresh_render_cache_tail(&self, cache: &mut RenderCache, key: &RenderKey) -> usize {
        let consumed = cache.consumed;
        cache.blocks.retain(|block| block.text_start < consumed);
        let mut first_rebuilt = cache.blocks.len();
        let mut state = TranscriptParseState {
            markdown: cache.markdown.clone(),
            in_markdown: cache.in_markdown,
            in_user_message_band: cache.in_user_message_band,
            carried_style: cache.carried_style,
            thinking: cache.thinking,
            accumulated_ends_with_newline: cache.blocks.last().is_some_and(|block| {
                block
                    .content
                    .rows
                    .last()
                    .is_some_and(widgets::text::is_blank_row)
            }),
        };
        let tail =
            self.parse_transcript_blocks(&self.text, consumed, self.text.len(), &mut state, key);
        let tail_was_empty = tail.is_empty();
        cache.blocks.extend(tail);
        if tail_was_empty && let Some(last) = cache.blocks.last_mut() {
            // Nothing follows the retained block now, so it owns the transcript's final line.
            last.lines = wrap_transcript_block_lines(&last.content, key.width, true);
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
        cache: &mut RenderCache,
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
            block.content = content;
            block.tools = tools;
            block.lines = wrap_transcript_block_lines(&block.content, key.width, is_last);
            first_rebuilt = Some(index);
        }
        first_rebuilt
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
            accumulated_ends_with_newline,
        };
        let blocks = self.parse_transcript_blocks(
            &self.text,
            block.text_start,
            block.text_end,
            &mut state,
            key,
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
        self.cache.borrow_mut().take();
    }

    /// Replace the conversation after the session-id header, keeping the header row.
    fn replace_history_after_header(&mut self, mut history: Transcript) {
        let header_end = self
            .text
            .strip_prefix("[session id: ")
            .and_then(|rest| rest.find("\n\n"))
            .map(|index| index + "[session id: ".len() + 2);
        let header = header_end.map(|end| self.text[..end].to_owned());
        let image_previews_enabled = self.image_previews_enabled;
        let image_width_cells = self.image_width_cells;
        if !image_previews_enabled {
            history.clear_image_previews();
        }
        *self = history;
        self.image_previews_enabled = image_previews_enabled;
        self.image_width_cells = image_width_cells;
        if let Some(header) = header {
            self.text.insert_str(0, &header);
            self.note_text_change();
        }
        self.cache.borrow_mut().take();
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
        let mut history_text = history.text;
        let history_image_preview_count = history.image_preview_count;
        let mut detail_ids = HashMap::new();
        for (old_id, detail) in history.tool_details {
            self.next_detail_id = self.next_detail_id.saturating_add(1).max(1);
            let new_id = self.next_detail_id;
            history_text =
                history_text.replace(&tool_detail_marker(old_id), &tool_detail_marker(new_id));
            detail_ids.insert(old_id, new_id);
            self.tool_details.insert(new_id, detail);
        }
        for (call_id, old_id) in history.call_detail_ids {
            if let Some(new_id) = detail_ids.get(&old_id) {
                self.call_detail_ids.insert(call_id, *new_id);
            }
        }
        let preview_offset = self.inline_previews.len();
        for (old_index, preview) in history.inline_previews.into_iter().enumerate() {
            history_text = history_text.replace(
                &transcript_image_marker(old_index),
                &transcript_image_marker(preview_offset + old_index),
            );
            self.inline_previews.push(preview);
        }
        self.image_preview_count = self
            .image_preview_count
            .saturating_add(history_image_preview_count)
            .min(MAX_TRANSCRIPT_IMAGE_PREVIEWS);
        self.text.insert_str(insert_at, &history_text);
        self.note_text_change();
        self.cache.borrow_mut().take();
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
        self.cache.borrow_mut().take();
        self.rebuild_tool_order();
    }
}

impl Deref for Transcript {
    type Target = String;

    fn deref(&self) -> &Self::Target {
        &self.text
    }
}

/// Everything that changes how a block renders; a mismatch rebuilds the whole cache.
#[derive(Clone, Debug, Eq, PartialEq)]
struct RenderKey {
    width: usize,
    hide_thinking: bool,
    /// Thinking runs whose visibility is flipped from `hide_thinking`, sorted.
    toggled_thinking: Vec<usize>,
    tool_details_key: String,
    workspace_root: Option<PathBuf>,
    expanded: Vec<u64>,
    all_tool_details_expanded: bool,
    focused: Option<u64>,
}

impl RenderKey {
    fn new(
        expanded_details: &HashSet<u64>,
        all_tool_details_expanded: bool,
        focused_detail: Option<u64>,
        width: usize,
        workspace_root: Option<&Path>,
        hide_thinking: bool,
        toggled_thinking: &HashSet<usize>,
        tool_details_key: &str,
    ) -> Self {
        let mut expanded = expanded_details.iter().copied().collect::<Vec<_>>();
        expanded.sort_unstable();
        let mut toggled = toggled_thinking.iter().copied().collect::<Vec<_>>();
        toggled.sort_unstable();
        Self {
            width,
            hide_thinking,
            toggled_thinking: toggled,
            tool_details_key: tool_details_key.to_owned(),
            workspace_root: workspace_root.map(Path::to_path_buf),
            expanded,
            all_tool_details_expanded,
            focused: focused_detail,
        }
    }

    fn is_expanded(&self, detail_id: u64) -> bool {
        self.all_tool_details_expanded || self.expanded.binary_search(&detail_id).is_ok()
    }

    /// Whether thinking run `run` renders its content, `hide_thinking` flipped by its own toggle.
    fn shows_thinking_content(&self, run: usize) -> bool {
        !self.hide_thinking != self.toggled_thinking.binary_search(&run).is_ok()
    }
}

/// Where the block parser stands relative to the transcript's thinking runs.
///
/// Blocks close on line boundaries, so a run spans several blocks and a re-parse can start in the
/// middle of one; every block keeps the point it started at, the way it keeps its style prefix.
#[derive(Clone, Copy, Debug, Default)]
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
    /// Whether the rendered output emitted so far ends with a newline. Closing an open code fence
    /// depends on the accumulated output, not on the fragment being built.
    accumulated_ends_with_newline: bool,
    /// Whether the output emitted so far is inside a theme-style span whose background is the user
    /// message band.
    in_user_message_band: bool,
}

struct RenderCache {
    key: RenderKey,
    /// Blocks covering `0..consumed`, plus the open tail block that starts at `consumed`.
    blocks: Vec<CachedBlock>,
    consumed: usize,
    markdown: MarkdownLayout,
    in_markdown: bool,
    in_user_message_band: bool,
    carried_style: CarriedStyle,
    thinking: ThinkingParsePoint,
    text_len: usize,
    text_revision: u64,
    /// `line_starts[i]` is the first line index of block `i`; the last entry is the total.
    line_starts: Vec<usize>,
    tool_detail_lines: Vec<(u64, usize)>,
    /// Every transcript line a thinking run occupies, so a click anywhere on the run toggles it.
    thinking_hit_lines: Vec<(usize, usize)>,
    focused_line: Option<usize>,
}

impl RenderCache {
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
            }
            None => {
                self.consumed = self.text_len;
                self.markdown = MarkdownLayout::default();
                self.in_markdown = false;
                self.in_user_message_band = false;
                self.carried_style = CarriedStyle::default();
                self.thinking = ThinkingParsePoint::default();
            }
        }
    }

    fn refresh_summaries(&mut self) {
        self.refresh_summaries_from(0);
    }

    /// Recomputes the line prefix sums and the tool and thinking line indexes from `from` onwards.
    fn refresh_summaries_from(&mut self, from: usize) {
        let from = from.min(self.blocks.len());
        let mut line_starts = std::mem::take(&mut self.line_starts);
        let mut tool_detail_lines = std::mem::take(&mut self.tool_detail_lines);
        let mut thinking_hit_lines = std::mem::take(&mut self.thinking_hit_lines);
        line_starts.truncate(from + 1);
        if line_starts.is_empty() {
            line_starts.push(0);
        }
        let mut line = *line_starts.last().expect("line starts has the first entry");
        tool_detail_lines.retain(|(_, tool_line)| *tool_line < line);
        thinking_hit_lines.retain(|(_, hit_line)| *hit_line < line);
        if self.focused_line.is_some_and(|focused| focused >= line) {
            self.focused_line = None;
        }
        for index in from..self.blocks.len() {
            for tool in &self.blocks[index].tools {
                tool_detail_lines.push((tool.id, line));
                if self.key.focused == Some(tool.id) {
                    self.focused_line = Some(line);
                }
            }
            if let Some(run) = self.blocks[index].thinking_run {
                let rows = self.blocks[index].lines.len();
                thinking_hit_lines.extend((line..line.saturating_add(rows)).map(|row| (run, row)));
            }
            line = line.saturating_add(self.blocks[index].lines.len());
            line_starts.push(line);
        }
        self.line_starts = line_starts;
        self.tool_detail_lines = tool_detail_lines;
        self.thinking_hit_lines = thinking_hit_lines;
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
    pub(crate) tool_details_key: &'a str,
}

/// Borrowed view over the cached, already wrapped transcript lines.
pub(crate) struct RenderedTranscript<'a> {
    blocks: &'a [CachedBlock],
    line_starts: &'a [usize],
    tool_detail_lines: &'a [(u64, usize)],
    thinking_hit_lines: &'a [(usize, usize)],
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

    /// Transcript lines each thinking run occupies, in transcript order.
    pub(crate) fn thinking_hit_lines(&self) -> &[(usize, usize)] {
        self.thinking_hit_lines
    }

    pub(crate) fn focused_line(&self) -> Option<usize> {
        self.focused_line
    }
}

impl Transcript {
    fn parse_transcript_blocks(
        &self,
        text: &str,
        from: usize,
        limit: usize,
        state: &mut TranscriptParseState,
        key: &RenderKey,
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
                let segment = &text[offset..segment_end];
                let start = transcript_block_start(&open, state);
                let kind = if state.in_markdown {
                    TranscriptBlockKind::Markdown
                } else {
                    TranscriptBlockKind::RawText
                };
                let mut atom = TranscriptAtom::new(offset, segment_end, kind);
                atom.thinking_run = state.thinking.current;
                append_transcript_segment(
                    &mut atom,
                    segment,
                    state.in_markdown,
                    &mut state.markdown,
                    width,
                );
                push_transcript_atom(&mut blocks, &mut open, start, atom, state, key);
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
                        append_transcript_segment(
                            &mut atom,
                            marker_rest,
                            state.in_markdown,
                            &mut state.markdown,
                            width,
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
                            atom.append(&crate::widgets::tool_card::render(
                                detail,
                                key.is_expanded(detail_id),
                                key.focused == Some(detail_id),
                                width,
                                key.workspace_root.as_deref(),
                                &key.tool_details_key,
                            ));
                        } else {
                            atom.append(&widgets::text::raw_rows("[tool details unavailable]"));
                        }
                    } else {
                        atom.append(&widgets::text::raw_rows("[invalid tool details marker]"));
                    }
                }
                TranscriptMarkerKind::Image => {
                    let marker_body = &marker_rest[TRANSCRIPT_IMAGE_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        // Unterminated marker: the rest of the text renders literally.
                        append_transcript_segment(
                            &mut atom,
                            marker_rest,
                            state.in_markdown,
                            &mut state.markdown,
                            width,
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
                TranscriptMarkerKind::ThemeStyle => {
                    if marker_rest.starts_with(TRANSCRIPT_THEME_STYLE_END_MARKER) {
                        state.in_user_message_band = false;
                        state.carried_style = CarriedStyle::default();
                        atom.text_end = marker_start + TRANSCRIPT_THEME_STYLE_END_MARKER.len();
                    } else {
                        let marker_body =
                            &marker_rest[TRANSCRIPT_THEME_STYLE_MARKER_PREFIX.len()..];
                        let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                            append_transcript_segment(
                                &mut atom,
                                marker_rest,
                                state.in_markdown,
                                &mut state.markdown,
                                width,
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
                    last.lines = wrap_transcript_block_lines(&last.content, key.width, true);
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

fn append_user_transcript_message(transcript: &mut Transcript, text: &str, image_marker: &str) {
    transcript.begin_theme_style("userMessageText", Some("userMessageBg"));
    transcript.begin_markdown();
    // Markdown's paddingY=1: a blank band row above and below the message text.
    let mut content = String::from("\n");
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            content.push('\n');
        }
        content.push(' ');
        content.push_str(line);
    }
    content.push_str(image_marker);
    transcript.push_str(&content);
    transcript.push_str("\n\n");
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

fn tool_call_summary(detail: &ToolCallDetails, workspace_root: Option<&Path>) -> String {
    let home = home_dir();
    let shorten = |path: &str| {
        compact_tool_summary(&shorten_display_path(path, workspace_root, home.as_deref()))
    };
    match detail.name.as_str() {
        "bash" => detail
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
            .unwrap_or_else(|| sanitize_single_line(&detail.name)),
        "read" => {
            let path = detail
                .input
                .get("path")
                .and_then(Value::as_str)
                .map(shorten)
                .unwrap_or_else(|| "?".to_owned());
            format!("read: {path}{}", read_line_range_suffix(&detail.input))
        }
        "edit" => detail
            .input
            .get("path")
            .and_then(Value::as_str)
            .map(|path| format!("edit: {}", shorten(path)))
            .unwrap_or_else(|| sanitize_single_line(&detail.name)),
        "find" => {
            let pattern = detail
                .input
                .get("pattern")
                .and_then(Value::as_str)
                .map(compact_tool_summary)
                .unwrap_or_else(|| "?".to_owned());
            let mut summary = format!(
                "find {pattern} in {}",
                tool_render_path(&detail.input, workspace_root)
            );
            if let Some(limit) = tool_render_limit(&detail.input) {
                summary.push_str(&format!(" (limit {limit})"));
            }
            summary
        }
        "grep" => {
            let pattern = detail
                .input
                .get("pattern")
                .and_then(Value::as_str)
                .map(compact_tool_summary)
                .unwrap_or_else(|| "?".to_owned());
            let mut summary = format!(
                "grep /{pattern}/ in {}",
                tool_render_path(&detail.input, workspace_root)
            );
            if let Some(glob) = detail
                .input
                .get("glob")
                .and_then(Value::as_str)
                .filter(|glob| !glob.is_empty())
            {
                summary.push_str(&format!(" ({})", compact_tool_summary(glob)));
            }
            if let Some(limit) = tool_render_limit(&detail.input) {
                summary.push_str(&format!(" limit {limit}"));
            }
            summary
        }
        "ls" => {
            let mut summary = format!("ls {}", tool_render_path(&detail.input, workspace_root));
            if let Some(limit) = tool_render_limit(&detail.input) {
                summary.push_str(&format!(" (limit {limit})"));
            }
            summary
        }
        "write" => format!(
            "write {}",
            detail
                .input
                .get("path")
                .and_then(Value::as_str)
                .map(shorten)
                .unwrap_or_else(|| "?".to_owned())
        ),
        _ => sanitize_single_line(&detail.name),
    }
}

fn trim_tool_output_tail(output: &mut String) -> bool {
    let mut removed_output = false;
    if output.len() > MAX_TOOL_OUTPUT_UPDATE_BYTES {
        let mut start = output.len() - MAX_TOOL_OUTPUT_UPDATE_BYTES;
        while !output.is_char_boundary(start) {
            start += 1;
        }
        if let Some(newline) = output[start..].find('\n') {
            start += newline + 1;
        }
        output.drain(..start);
        removed_output = true;
    }

    let excess_lines = output
        .lines()
        .count()
        .saturating_sub(MAX_TOOL_OUTPUT_UPDATE_LINES);
    if excess_lines > 0 {
        let mut start = 0;
        for _ in 0..excess_lines {
            let Some(newline) = output[start..].find('\n') else {
                break;
            };
            start += newline + 1;
        }
        if start > 0 {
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

struct App {
    provider_label: String,
    api_label: Option<String>,
    model_label: String,
    session_name: Option<String>,
    session_name_pending: bool,
    session_info_pending: bool,
    model_switch_pending: bool,
    model_switch_uncertain: bool,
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
    /// The resource groups the startup header lists, in Context/Skills/Prompts/Themes order.
    startup_resources: Vec<(String, Vec<String>)>,
    /// Thinking runs whose visibility is flipped from `show_thinking_blocks`, by run index.
    toggled_thinking_runs: HashSet<usize>,
    cursor: usize,
    prompt_vertical_column: Option<usize>,
    prompt_undo: Vec<PromptSnapshot>,
    prompt_redo: Vec<PromptSnapshot>,
    prompt_pastes: BTreeMap<u64, Arc<str>>,
    prompt_paste_counter: u64,
    last_prompt_edit_was_word: bool,
    prompt_kill_ring: VecDeque<String>,
    last_prompt_action: PromptAction,
    prompt_yank_byte_range: Option<(usize, usize)>,
    prompt_jump: Option<PromptJumpDirection>,
    last_ctrl_c: Option<Instant>,
    last_escape: Option<Instant>,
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
    spinner_frame: usize,
    streaming_tool_calls: BTreeMap<usize, StreamingToolCall>,
    streaming_thinking: BTreeMap<usize, String>,
    streaming_text_content: Option<StreamingTextContent>,
    retry_stream_start_offset: Option<usize>,
    assistant_markdown_open: bool,
    state: RunState,
    goal_state: GoalState,
    plan_active: bool,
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
    /// The transcript rows the last painted frame had room for, which is what a page step
    /// scrolls by.
    transcript_rows: usize,
    /// The transcript drag selection, in screen cells of the last painted frame.
    transcript_selection: Option<TranscriptSelection>,
    /// The open transcript search, `None` while the prompt editor owns the keys.
    search: Option<TranscriptSearch>,
    /// The plain text of every transcript document row the last painted frame drew from, which is
    /// what an open search matches against.
    last_transcript_text: Vec<String>,
    /// The document row that starts each user prompt of the last painted frame, in document order,
    /// which is what a prompt jump scrolls to.
    last_user_prompt_rows: Vec<usize>,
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
    theme_picker: Option<ThemePicker>,
    thinking_picker: Option<ThinkingPicker>,
    login: Option<login::LoginUi>,
    session_picker: Option<SessionPicker>,
    settings_picker: Option<SettingsPicker>,
    scoped_models: Vec<ScopedModel>,
    scoped_model_options: Vec<ScopedModelOption>,
    scoped_models_editor: Option<ScopedModelsEditor>,
    durable_panel: Option<DurablePanel>,
    pending_resume_session: Option<SessionId>,
    branch_picker: Option<BranchPicker>,
    tree_label_edit: Option<TreeLabelEditor>,
    tree_navigation_confirm: bool,
    pending_branch: Option<(SessionId, BranchPoint, Option<String>)>,
    rename_prefill: bool,
    reload_status_pending: Option<String>,
    steering_mode: QueueMode,
    follow_up_mode: QueueMode,
    queue_modes_initialized: bool,
    workspace_root: Option<PathBuf>,
    bash_running: bool,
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
        app.task_completion_notification_mode = settings.task_completion_notification_mode;
        app.thinking_autocomplete_items = thinking_autocomplete_items;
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
            settings,
            interaction_client,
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

fn dispatch_worker_event(tabs: &mut [Tab], tab_id: usize, event: UiEvent) {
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
        && let (Some(store), Some(session_id)) = (tab.session_store.as_ref(), tab.session_id)
    {
        match transcript_from_session(store, session_id) {
            Ok(history) => tab.app.transcript.replace_history_after_header(history),
            Err(error) => {
                tab.app.status = format!(
                    "Navigated to selected point · transcript refresh failed: {}",
                    sanitize_terminal_text(&format!("{error:#}"))
                );
            }
        }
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
    dispatch_worker_event(tabs, tab_id, event);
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

fn reset_double_key_timers(app: &mut App) {
    app.last_ctrl_c = None;
    app.last_escape = None;
}

impl App {
    fn new(
        provider_label: impl AsRef<str>,
        api_label: Option<String>,
        model: impl AsRef<str>,
        prompt: String,
        session_id: Option<String>,
    ) -> Self {
        let prompt = normalize_prompt_newlines(prompt);
        let mut transcript = Transcript::default();
        if let Some(id) = session_id.as_deref() {
            transcript.push_str(&format!("[session id: {}]\n\n", sanitize_terminal_text(id)));
        }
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
            model_switch_pending: false,
            model_switch_uncertain: false,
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
            startup_resources: Vec::new(),
            toggled_thinking_runs: HashSet::new(),
            cursor: prompt.graphemes(true).count(),
            prompt_vertical_column: None,
            prompt_undo: Vec::new(),
            prompt_redo: Vec::new(),
            prompt_pastes: BTreeMap::new(),
            prompt_paste_counter: 0,
            last_prompt_edit_was_word: false,
            prompt_kill_ring: VecDeque::new(),
            last_prompt_action: PromptAction::Other,
            prompt_yank_byte_range: None,
            prompt_jump: None,
            last_ctrl_c: None,
            last_escape: None,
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
            spinner_frame: 0,
            streaming_tool_calls: BTreeMap::new(),
            streaming_thinking: BTreeMap::new(),
            streaming_text_content: None,
            retry_stream_start_offset: None,
            assistant_markdown_open: false,
            state: RunState::Editing,
            goal_state: GoalState::default(),
            plan_active: false,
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
            transcript_rows: 10,
            transcript_selection: None,
            search: None,
            last_transcript_text: Vec::new(),
            last_user_prompt_rows: Vec::new(),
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
            theme_picker: None,
            thinking_picker: None,
            login: None,
            session_picker: None,
            settings_picker: None,
            scoped_models: Vec::new(),
            scoped_model_options: Vec::new(),
            scoped_models_editor: None,
            durable_panel: None,
            pending_resume_session: None,
            branch_picker: None,
            tree_label_edit: None,
            tree_navigation_confirm: false,
            pending_branch: None,
            rename_prefill: false,
            reload_status_pending: None,
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            queue_modes_initialized: false,
            workspace_root: None,
            bash_running: false,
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
            || self.model_picker.is_some()
            || self.theme_picker.is_some()
            || self.thinking_picker.is_some()
            || self.session_picker.is_some()
            || self.settings_picker.is_some()
            || self.scoped_models_editor.is_some()
            || self.branch_picker.is_some()
    }

    fn update_model_info(&mut self, model_info: &serde_json::Value) {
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
                if message.get("role").and_then(Value::as_str) == Some("assistant") {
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
            }
            AgentEvent::Warning { message } => {
                self.transcript.push_str(&format!(
                    "\n[warning] {}\n",
                    sanitize_terminal_text(&message)
                ));
                self.follow_output();
            }
            AgentEvent::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                ..
            } => {
                if let Some(start_offset) = self.retry_stream_start_offset.take() {
                    self.transcript.text.truncate(start_offset);
                    self.streaming_text_content = None;
                    self.streaming_thinking.clear();
                    self.streaming_tool_calls.clear();
                    self.assistant_markdown_open = false;
                }
                self.start_retry_status(attempt, max_attempts, delay_ms);
                self.follow_output();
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
                self.follow_output();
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
                self.follow_output();
            }
            AgentEvent::ToolCallOutput {
                id,
                delta,
                truncated,
            } => {
                if self.transcript.record_tool_output(&id, &delta, truncated) {
                    self.follow_output();
                }
            }
            AgentEvent::ToolCallPreview { id, details } => {
                if self.transcript.record_tool_preview(&id, details) {
                    self.follow_output();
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
                self.follow_output();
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
                    self.follow_output();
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
                self.follow_output();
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
        self.follow_output();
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
                self.transcript.text.truncate(streaming.start_offset);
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

    fn handle_worker_event(&mut self, event: UiEvent) {
        match event {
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
            UiEvent::CommandRefreshFailed(message) => {
                self.status = sanitize_terminal_text(&message);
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
            } => {
                self.goal_state = goal;
                self.todo_state = todos;
                self.plan_active = plan_active;
            }
            UiEvent::GoalChanged { goal, message } => {
                let resume_hint = goal
                    .current()
                    .is_some_and(|goal| goal.status == GoalStatus::Paused);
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
            UiEvent::SessionNameInfo(name) => {
                self.session_name = name;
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
                    self.follow_output();
                } else {
                    self.status =
                        "Could not read session information: server returned no statistics"
                            .to_owned();
                }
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
                    self.follow_output();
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
                                let selected = tree
                                    .leaf
                                    .and_then(|leaf| {
                                        items.iter().position(|item| item.entry_id == Some(leaf))
                                    })
                                    .unwrap_or(0);
                                self.branch_picker = Some(BranchPicker {
                                    session_id: SessionId::new(),
                                    kind: BranchPickerKind::Tree,
                                    items,
                                    selected,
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
            UiEvent::BashFinished {
                command,
                result,
                error,
            } => {
                self.bash_running = false;
                if let Some(result) = result {
                    self.finish_assistant_markdown();
                    self.transcript.push_str("\n");
                    self.transcript
                        .push_theme_style("dim", None, &format!("$ {command}"));
                    self.transcript.push_str("\n");
                    let output = if result.output.is_empty() {
                        "(no output)"
                    } else {
                        &result.output
                    };
                    self.transcript.push_str(&sanitize_terminal_text(output));
                    if !self.transcript.ends_with('\n') {
                        self.transcript.push('\n');
                    }
                    if let Some(code) = result.exit_code.filter(|code| *code != 0) {
                        self.transcript.push_theme_style(
                            "error",
                            None,
                            &format!("[exit code {code}]"),
                        );
                        self.transcript.push_str("\n");
                    }
                    if result.cancelled {
                        self.transcript
                            .push_theme_style("warning", None, "[command aborted]");
                        self.transcript.push_str("\n");
                    }
                    if let Some(path) = result.full_output_path.as_deref() {
                        self.transcript.push_theme_style(
                            "dim",
                            None,
                            &format!("[full output: {path}]"),
                        );
                        self.transcript.push_str("\n");
                    }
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
                self.follow_output();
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
                        self.follow_output();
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
                    self.follow_output();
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
            UiEvent::PromptFinished {
                error,
                previous_session_id,
                session_id,
            } => {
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
                    self.append_previous_session(previous_session_id);
                }
                if let Some(id) = session_id {
                    self.transcript.push_str(&format!(
                        "\n[session id: {}]\n\n",
                        sanitize_terminal_text(&id)
                    ));
                    self.follow_output();
                }
                self.status = match error {
                    Some(_) => {
                        "Request failed · session restarted; enter another prompt".to_owned()
                    }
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
            UiEvent::SessionUnavailable {
                message,
                previous_session_id,
            } => {
                let pending_queue_input = self.pending_queue_input.take();
                if let Some(request) = &pending_queue_input {
                    self.queue_input_uncertain = true;
                    if self.prompt.is_empty() {
                        self.prompt = request.command.clone();
                        self.cursor = self.prompt.graphemes(true).count();
                        if self.pending_images.is_empty() {
                            self.pending_images = request.images.clone();
                            self.pending_image_source_bytes = request.image_source_bytes;
                        }
                    }
                }
                self.model_switch_pending = false;
                self.thinking_switch_pending = false;
                self.agent_setting_pending = None;
                self.manual_compaction_pending = false;
                self.program_outcome = ProgramOutcome::error(&message);
                self.abandon_interactions();
                self.transcript.push_str(&format!(
                    "\n[session unavailable] {}\n",
                    sanitize_terminal_text(&message)
                ));
                self.append_previous_session(previous_session_id);
                self.follow_output();
                self.state = RunState::Unavailable;
                self.status = "Session unavailable · press Esc or q to close".to_owned();
                if pending_queue_input.is_some() {
                    self.status.push_str(" · queued input result is uncertain");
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
                };
                let truncation = if truncated {
                    " (truncated to 100 KB)"
                } else {
                    ""
                };
                self.status = match system_error {
                    None => format!("Copied {subject} to the system clipboard{truncation}"),
                    Some(system_error) => match write_osc52_clipboard(&text) {
                        Ok(()) => format!(
                            "Copied {subject} to the terminal clipboard (OSC 52){truncation}"
                        ),
                        Err(osc_error) => format!(
                            "Could not copy the {subject}: system clipboard unavailable ({system_error}); {osc_error}"
                        ),
                    },
                };
            }
            UiEvent::RemoteHistoryLoaded(history) => {
                self.transcript.merge_history_after_header(history);
                if self.pending_interactions.is_empty() && self.state == RunState::Connecting {
                    self.state = RunState::Editing;
                    self.status = String::new();
                }
                self.follow_output();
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
                self.follow_output();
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
                self.follow_output();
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
                    self.follow_output();
                }
                self.state = RunState::Editing;
                self.status = "Remote request failed · enter another prompt".to_owned();
            }
            UiEvent::RemoteProtocolError(message) => {
                self.transcript.push_str(&format!(
                    "\n[unsupported remote protocol item] {}\n",
                    sanitize_terminal_text(&message)
                ));
                self.follow_output();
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

    /// Flips every tool card at once; F4 still browses and flips one card at a time.
    fn toggle_all_tool_details(&mut self) {
        self.all_tool_details_expanded = !self.all_tool_details_expanded;
        self.expanded_tool_details.clear();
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

    fn append_previous_session(&mut self, session_id: Option<String>) {
        if let Some(id) = session_id {
            self.transcript.push_str(&format!(
                "[previous session retained; resume with --resume {}]\n",
                sanitize_terminal_text(&id)
            ));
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
        let (line_start, line_end) = prompt_line_bounds(&graphemes, cursor);
        let target = if cursor == line_start && line_start > 0 {
            line_start - 1
        } else {
            prompt_word_cursor_left(&graphemes[..line_end], cursor, line_start)
        };
        self.cursor = self.snap_prompt_cursor_to_paste_marker(target, -1);
        self.prompt_vertical_column = None;
        self.last_prompt_edit_was_word = false;
        self.reset_prompt_action();
    }

    fn move_prompt_cursor_word_right(&mut self) {
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.cursor.min(graphemes.len());
        let (_, line_end) = prompt_line_bounds(&graphemes, cursor);
        let target = if cursor == line_end && line_end < graphemes.len() {
            line_end + 1
        } else {
            prompt_word_cursor_right(&graphemes, cursor, line_end)
        };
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
        let (line_start, line_end) = prompt_line_bounds(&graphemes, cursor);
        if cursor == line_start {
            if cursor > 0 {
                self.kill_prompt_range(cursor - 1, cursor, true);
            }
            return;
        }
        let start = prompt_word_cursor_left(&graphemes[..line_end], cursor, line_start);
        self.kill_prompt_range(start, cursor, true);
    }

    fn delete_prompt_word_after_cursor(&mut self) {
        self.exit_prompt_history_browsing();
        let graphemes = self.prompt.graphemes(true).collect::<Vec<_>>();
        let cursor = self.snap_prompt_cursor_to_paste_marker(self.cursor, 1);
        self.cursor = cursor;
        let (_, line_end) = prompt_line_bounds(&graphemes, cursor);
        if cursor == line_end {
            if line_end < graphemes.len() {
                self.kill_prompt_range(cursor, cursor + 1, false);
            }
            return;
        }
        let end = prompt_word_cursor_right(&graphemes, cursor, line_end);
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
        if accumulate {
            if let Some(last) = self.prompt_kill_ring.back_mut() {
                if prepend {
                    last.insert_str(0, &killed);
                } else {
                    last.push_str(&killed);
                }
            } else {
                self.prompt_kill_ring.push_back(killed.clone());
            }
        } else {
            self.prompt_kill_ring.push_back(killed.clone());
        }
        let cursor = self.prompt[..byte_start].graphemes(true).count();
        self.prompt.replace_range(byte_start..byte_end, "");
        self.cursor = cursor;
        self.last_prompt_action = PromptAction::Kill;
    }

    fn yank_prompt_kill(&mut self) {
        let Some(killed) = self.prompt_kill_ring.back().cloned() else {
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
        let Some(previous) = self.prompt_kill_ring.back().cloned() else {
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
        if let Some(previous) = self.prompt_kill_ring.pop_back() {
            self.prompt_kill_ring.push_front(previous);
        }
        let Some(next) = self.prompt_kill_ring.back().cloned() else {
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
            restore_terminal(
                state.keyboard_enhancement_pushed,
                state.modify_other_keys_active,
                &program_status,
            );
            state.generation = state.generation.wrapping_add(1);
        }
    }
}

impl TerminalSession {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode().context("enable terminal raw mode")?;
        let session = Self {
            terminal_io: TerminalIo(Arc::new(Mutex::new(TerminalState::default()))),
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
        let show_hardware_cursor = preferences::current().show_hardware_cursor;
        let enter_result = if show_hardware_cursor {
            execute!(
                stdout,
                EnterAlternateScreen,
                EnableBracketedPaste,
                EnableMouseCapture,
                Print("\x1b[?1004h")
            )
        } else {
            execute!(
                stdout,
                EnterAlternateScreen,
                Hide,
                EnableBracketedPaste,
                EnableMouseCapture,
                Print("\x1b[?1004h")
            )
        };
        if let Err(error) = enter_result {
            restore_terminal(keyboard_enhancement_pushed, modify_other_keys_active, &[]);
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
                restore_terminal(false, modify_other_keys_active, &[]);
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
                    restore_terminal(keyboard_enhancement_pushed, false, &[]);
                    return Err(error).context("enable modifyOtherKeys fallback");
                }
                modify_other_keys_active = true;
            }
        }
        #[cfg(unix)]
        // EnableMouseCapture turns on normal tracking (1000), button-event tracking (1002) and
        // all-motion tracking (1003). Drag selection needs the motion events a held button
        // reports, so keep 1002 on; 1003 stays off so pointing the mouse without a button held
        // still reports nothing.
        if let Err(error) = execute!(stdout, Print("\x1b[?1003l\x1b[?1002h")) {
            restore_terminal(keyboard_enhancement_pushed, modify_other_keys_active, &[]);
            return Err(error)
                .context("limit terminal mouse events to button drags and wheel input");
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
    let _ = execute!(stdout, DisableMouseCapture);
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
    let _ = execute!(stdout, LeaveAlternateScreen);
    let _ = stdout.flush();
    let _ = terminal::disable_raw_mode();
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
        std::process::Command::new("cmd")
            .args(["/C", &format!("{command} \"{}\"", path.display())])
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

fn next_terminal_event(deferred: &mut VecDeque<Event>) -> Result<Option<Event>> {
    if let Some(event) = deferred.pop_front() {
        return Ok(Some(event));
    }
    if !event::poll(Duration::ZERO).context("poll terminal input")? {
        return Ok(None);
    }

    let event = event::read().context("read terminal input")?;
    if matches!(
        &event,
        Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved
    ) {
        for _ in 0..256 {
            if !event::poll(Duration::ZERO).context("poll terminal input")? {
                break;
            }
            let pending = event::read().context("read terminal input")?;
            if !matches!(
                &pending,
                Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved
            ) {
                deferred.push_back(pending);
                break;
            }
        }
    }
    Ok(Some(event))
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

pub async fn run() -> Result<()> {
    let mut args = Args::parse();
    theme::initialize(args.use_theme.as_deref())?;
    preferences::initialize(theme::settings_path());
    let prompt = args.prompt.join(" ");
    let keybindings_path = args.keybindings.clone().or_else(|| {
        user_config_dir()
            .ok()
            .map(|directory| directory.join("keybindings.json"))
    });
    let keymap = keymap::KeymapCell::new(keybindings_path);
    for warning in keymap.current().diagnostics() {
        eprintln!("vanora-tui: warning: {warning}");
    }
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<(usize, UiEvent)>();
    let (mut mode, initial_tab, resumed_transcript) = if let Some(server_url) =
        args.server.as_deref()
    {
        if args.provider.is_some()
            || args.model.is_some()
            || args.base_url.is_some()
            || args.google_cloud_project.is_some()
            || args.google_cloud_location.is_some()
            || args.api.is_some()
            || args.thinking.is_some()
            || args.api_key.is_some()
            || args.resume.is_some()
        {
            bail!("local provider and --resume options cannot be combined with --server");
        }
        let token = args
            .server_token
            .clone()
            .or_else(|| env::var("VANORA_SERVER_TOKEN").ok())
            .context("provide --server-token or set VANORA_SERVER_TOKEN")?;
        let client = RemoteServerClient::new(server_url, token)?;
        let access = client.access().await?;
        if access.is_view_only() && !prompt.trim().is_empty() {
            bail!("view-only session grants cannot submit a startup prompt");
        }
        let session_id =
            choose_remote_session(&client, &access, args.session.as_deref(), args.new_session)
                .await?;
        let model_autocomplete_items = if access.is_view_only() {
            Vec::new()
        } else {
            match time::timeout(Duration::from_secs(5), client.list_models()).await {
                Ok(Ok(models)) => remote_model_autocomplete_items(models),
                Ok(Err(_)) | Err(_) => Vec::new(),
            }
        };
        let connection = client.connect_session(&session_id).await?;
        let tab = Tab::new_remote(
            1,
            connection,
            client.clone(),
            access.clone(),
            model_autocomplete_items.clone(),
            keymap.clone(),
            event_tx.clone(),
        );
        (
            SessionMode::Remote(Box::new(RemoteSessionMode {
                client,
                access,
                model_autocomplete_items,
                keymap,
            })),
            tab,
            None,
        )
    } else {
        if args.server_token.is_some() || args.session.is_some() || args.new_session {
            bail!("--server-token, --session, and --new-session require --server");
        }
        let explicit_tool_dir = args.tool_dir_is_explicit();
        let mut tool_dir = args.tool_dir();
        let user_config_dir = user_config_dir()?;
        let mut vanora_settings = VanoraSettings::load(&tool_dir, &user_config_dir);
        let store = vanora_settings
            .session_store()
            .context("locate the session store")?;
        if let Some(id) = args.resume {
            if !explicit_tool_dir {
                let snapshot = store
                    .load(id)
                    .with_context(|| format!("load session {id} working directory"))?;
                if let Some(cwd) = vanora_core::session_working_directory(&snapshot) {
                    tool_dir = cwd;
                    args.tool_dir = Some(tool_dir.clone());
                    vanora_settings = VanoraSettings::load(&tool_dir, &user_config_dir);
                }
            }
            restore_session_model_selection(&mut args, &store, id)?;
        }
        // The saved default only applies to the automatic selection; an explicit --provider,
        // --model, VANORA_PROVIDER, or a resumed session's model wins over it.
        let configured_default_model = if args.provider.is_none()
            && args.model.is_none()
            && env::var_os("VANORA_PROVIDER").is_none()
        {
            vanora_settings.default_model.clone()
        } else {
            None
        };
        let provider_name = args
            .provider
            .clone()
            .or_else(|| env::var("VANORA_PROVIDER").ok());
        let model_config = ModelConfig::load_default()?;
        let requested_provider = provider_name
            .as_deref()
            .map(|provider| {
                model_config.provider_kind(provider)?.with_context(|| {
                    format!(
                        "unknown Vanora provider {provider:?}; define it in ~/.vanora/models.json"
                    )
                })
            })
            .transpose()?;
        let requested_provider_for_scope = requested_provider.clone();
        if requested_provider.is_none()
            && (args.model.is_some()
                || args.api_key.is_some()
                || args.base_url.is_some()
                || args.google_cloud_project.is_some()
                || args.google_cloud_location.is_some())
        {
            bail!(
                "--model, --api-key, and provider-specific endpoint options require --provider or VANORA_PROVIDER"
            );
        }
        let (provider, model, auth, autocomplete_models) = if let Some(model) = args.model.as_ref()
        {
            let provider = requested_provider
                .context("select a provider with --provider or VANORA_PROVIDER")?;
            validate_provider_api(&provider, args.api)?;
            let auth = vanora_core::resolve_provider_auth(
                provider.clone(),
                args.api_key.clone(),
                args.base_url.as_deref(),
                true,
            )
            .await?;
            let auth = vanora_core::apply_configured_model_auth(&provider, model, auth).await?;
            let mut autocomplete_models = model_config.chat_models(provider.id())?;
            if let Some(api) = args.api {
                autocomplete_models.retain(|candidate| candidate.api == api.as_str());
            }
            (provider, model.clone(), auth, autocomplete_models)
        } else {
            let candidates = vanora_core::configured_chat_models_with_config(
                requested_provider.clone(),
                args.api,
                args.api_key.clone(),
                args.base_url.as_deref(),
                Some(&model_config),
            )
            .await?;
            let autocomplete_models = candidates
                .iter()
                .flat_map(|provider| provider.models.iter().cloned())
                .collect::<Vec<_>>();
            let (selected_provider, selected_model) = select_configured_default_model(
                &candidates,
                configured_default_model.as_deref(),
            )
            .or_else(|| vanora_core::select_configured_chat_model(&candidates))
            .with_context(|| {
                if let Some(requested_provider) = &requested_provider {
                    format!(
                        "no authenticated chat model is available for provider {}; pass --model to select one explicitly",
                        requested_provider.id()
                    )
                } else {
                    "no authenticated provider chat model is available; configure provider auth or pass --provider and --model".to_owned()
                }
            })?;
            let auth = vanora_core::apply_configured_model_auth(
                &selected_provider.provider,
                &selected_model.id,
                selected_provider.auth.clone(),
            )
            .await?;
            if args.api.is_some() {
                validate_provider_api(&selected_provider.provider, args.api)?;
            }
            (
                selected_provider.provider.clone(),
                selected_model.id.clone(),
                auth,
                autocomplete_models,
            )
        };
        let model_record = autocomplete_models
            .iter()
            .find(|record| record.provider == provider.id() && record.id == model)
            .cloned()
            .or_else(|| vanora_core::model_catalog::find_model(provider.id(), &model));
        let thinking_autocomplete_items = model_record.as_ref().map_or_else(
            || prompt_model_thinking_items(false, None),
            |record| {
                prompt_model_thinking_items(
                    record.capabilities.reasoning,
                    record.thinking_level_map.as_ref(),
                )
            },
        );
        let mut model_autocomplete_items = autocomplete_models
            .iter()
            .map(|record| {
                prompt_model_autocomplete_item(&record.provider, &record.id, Some(&record.name))
            })
            .collect::<Vec<_>>();
        let current_model_item = prompt_model_autocomplete_item(
            provider.id(),
            &model,
            model_record.as_ref().map(|record| record.name.as_str()),
        );
        if !model_autocomplete_items
            .iter()
            .any(|candidate| candidate.value == current_model_item.value)
        {
            model_autocomplete_items.push(current_model_item);
        }
        let mut scoped_model_options = autocomplete_models
            .iter()
            .map(|record| ScopedModelOption {
                provider: record.provider.clone(),
                model_id: record.id.clone(),
                name: record.name.clone(),
            })
            .collect::<Vec<_>>();
        let current_scope_option = ScopedModelOption {
            provider: provider.id().to_owned(),
            model_id: model.clone(),
            name: model_record
                .as_ref()
                .map_or_else(|| model.clone(), |record| record.name.clone()),
        };
        if !scoped_model_options
            .iter()
            .any(|option| option.key() == current_scope_option.key())
        {
            scoped_model_options.push(current_scope_option);
        }
        let base_url = args.base_url.clone().or(auth.base_url);
        let api_key = auth.api_key;
        let mut request_options = auth.request_options;
        vanora_settings.apply_provider_retry_options(&mut request_options);
        if provider.is_builtin() {
            vanora_core::refresh_provider_model_catalog(
                provider.id(),
                (!api_key.is_empty()).then_some(api_key.as_str()),
                base_url.as_deref(),
            )
            .await;
        }
        let thinking_selection = args
            .thinking
            .map(ThinkingArg::selection)
            .or_else(|| {
                args.resume.is_none().then(|| {
                    vanora_settings.default_thinking_selection_for_model(provider.id(), &model)
                })?
            })
            .unwrap_or(ThinkingSelection::Unspecified);
        let session_defaults = vanora_settings.session_defaults_for_model(provider.id(), &model);
        let project_agent_dir = tool_dir.join(".vanora").join("agents");
        let agent_user_dir = user_agent_dir()?;
        let mut plugin_manager = PluginManager::empty();
        if !args.no_plugins {
            let plugin_config = PluginLoadConfig {
                workspace: &tool_dir,
                user_config_dir: &user_config_dir,
                settings: &vanora_settings,
                cli_plugins: &args.plugins,
                trust_project: args.trust_project,
            };
            for error in load_plugins(&mut plugin_manager, &plugin_config).await {
                eprintln!("vanora-tui: plugin: {error}");
            }
        }
        let plugin_manager = Arc::new(plugin_manager);
        vanora_core::plugins::set_global_plugins(Arc::clone(&plugin_manager));
        let mut settings_prompt_paths = vanora_settings.prompt_paths();
        let mut settings_skill_paths = vanora_settings.skill_paths();
        settings_prompt_paths.extend(
            plugin_manager
                .prompt_paths()
                .into_iter()
                .map(|(_, path)| path),
        );
        settings_skill_paths.extend(
            plugin_manager
                .skill_roots()
                .into_iter()
                .map(|(_, path)| path),
        );
        let (prompt_templates, skills) = discover_prompt_resources(
            &tool_dir,
            &agent_user_dir,
            &settings_prompt_paths,
            &settings_skill_paths,
        );
        let scope_patterns = args
            .models
            .last()
            .map(|patterns| split_model_patterns(patterns))
            .or_else(|| vanora_settings.enabled_models.clone())
            .unwrap_or_default();
        let scoped_models = if scope_patterns.is_empty() {
            Vec::new()
        } else {
            let scope_providers = vanora_core::configured_chat_models_with_config(
                requested_provider_for_scope.clone(),
                args.api,
                args.api_key.clone(),
                args.base_url.as_deref(),
                Some(&model_config),
            )
            .await?;
            let scope_records = scope_providers
                .into_iter()
                .flat_map(|provider| provider.models)
                .collect::<Vec<vanora_core::ModelRecord>>();
            let resolved = vanora_core::resolve_model_scope(&scope_patterns, &scope_records);
            for diagnostic in &resolved.diagnostics {
                eprintln!("vanora-tui: warning: {}", diagnostic.message);
            }
            resolved.models
        };
        let mut mcp = vanora_core::McpConfig::load_for_project(&tool_dir)?;
        for (plugin, path) in plugin_manager.mcp_paths() {
            match vanora_core::McpConfig::load_from_path(&path) {
                Ok(plugin_mcp) => {
                    for (name, server) in plugin_mcp.servers {
                        mcp.servers.insert(format!("{plugin}__{name}"), server);
                    }
                }
                Err(error) => eprintln!(
                    "vanora-tui: plugin {plugin} MCP config {}: {error:#}",
                    path.display()
                ),
            }
        }
        let settings = SessionSettings {
            provider: provider.clone(),
            api: args.api,
            model: model.clone(),
            api_key,
            api_key_override: args.api_key.clone(),
            base_url_override: args.base_url.clone(),
            request_options: request_options.clone(),
            thinking_selection,
            base_url,
            google_cloud_project: args
                .google_cloud_project
                .clone()
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    request_options
                        .env
                        .as_ref()
                        .and_then(|values| values.get("GOOGLE_CLOUD_PROJECT"))
                        .cloned()
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    request_options
                        .env
                        .as_ref()
                        .and_then(|values| values.get("GCLOUD_PROJECT"))
                        .cloned()
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    env::var("GOOGLE_CLOUD_PROJECT")
                        .ok()
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    env::var("GCLOUD_PROJECT")
                        .ok()
                        .filter(|value| !value.is_empty())
                }),
            google_cloud_location: args
                .google_cloud_location
                .clone()
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    request_options
                        .env
                        .as_ref()
                        .and_then(|values| values.get("GOOGLE_CLOUD_LOCATION"))
                        .cloned()
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    env::var("GOOGLE_CLOUD_LOCATION")
                        .ok()
                        .filter(|value| !value.is_empty())
                }),
            tool_dir: tool_dir.clone(),
            agent_user_dir,
            agent_project_dir: project_agent_dir,
            settings_skill_paths,
            settings_prompt_paths,
            store: store.clone(),
            permission_mode: args.permission_mode,
            permission_preset: args
                .permission_preset
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|error| anyhow::anyhow!("{error}"))?,
            mcp,
            prompt_templates,
            skills,
            scoped_models,
            session_defaults,
            task_completion_notification_mode: vanora_settings.task_completion_notification_mode,
            settings: Arc::new(vanora_settings.clone()),
        };
        let display_api = args
            .api
            .or_else(|| model_record.as_ref()?.api.parse::<ProviderApi>().ok())
            .or_else(|| provider.chat_apis().first().copied());
        let (session, resumed_transcript) = match args.resume {
            Some(id) => {
                let config = settings.run_config();
                let session = if explicit_tool_dir {
                    AgentSession::resume_with_tool_dir(config, store.clone(), id)?
                } else {
                    AgentSession::resume(config, store.clone(), id)?
                };
                (session, Some(transcript_from_session(&store, id)?))
            }
            None => (settings.create_session()?, None),
        };
        let tab = Tab::new(NewTabParams {
            id: 1,
            session,
            settings: settings.clone(),
            provider: provider.clone(),
            api: display_api,
            model: model.clone(),
            model_autocomplete_items: model_autocomplete_items.clone(),
            thinking_autocomplete_items: thinking_autocomplete_items.clone(),
            scoped_model_options: scoped_model_options.clone(),
            keymap: keymap.clone(),
            event_tx: event_tx.clone(),
        });
        (
            SessionMode::Local(Box::new(LocalSessionMode {
                settings,
                provider,
                api: display_api,
                model,
                model_autocomplete_items,
                thinking_autocomplete_items,
                scoped_model_options,
                keymap,
            })),
            tab,
            resumed_transcript,
        )
    };
    let termination_signal = TerminationSignal::new()?;
    let session = TerminalSession::enter()?;
    let terminal_io = session.terminal_io();
    let terminal_io_for_listener = terminal_io.clone();
    let termination_listener = tokio::spawn(async move {
        let exit_code = termination_signal.wait().await.unwrap_or(1);
        terminal_io_for_listener.restore();
        // The main loop may be awaiting a non-cancellable async action. Exit
        // here so a consumed OS signal cannot leave the restored TUI running.
        std::process::exit(exit_code);
    });
    let mut tabs = vec![initial_tab];
    if let Some(transcript) = resumed_transcript {
        tabs[0]
            .app
            .transcript
            .merge_history_after_header(transcript);
    }
    tabs[0].app.set_prompt(prompt);
    let mut active_tab = 0usize;
    let mut next_tab_id = 2usize;
    let mut next_agent_setting_sync_id = 1_u64;
    let mut deferred_events = VecDeque::new();
    let mut deferred_terminal_events = VecDeque::new();
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend).context("create terminal")?;
    let mut clock = FrameClock::new();
    let mut dirty = true;
    let mut last_rows = DrawnRows::default();
    let mut seen_generation = terminal_io.generation();
    // The environment does not change while the TUI runs, so the protocol is detected once and
    // the same value decides both how a frame is painted and which sequences follow it.
    let image_protocol = ImageProtocol::detect();
    let mut image_painter = ImagePainter::new(image_protocol);
    // Input polling and the spinner share the old 50 ms ticker cadence.
    const TICK: Duration = Duration::from_millis(50);
    let mut last_animation = Instant::now();

    loop {
        let mut changed = false;
        while let Some((tab_id, event)) = deferred_events.pop_front() {
            dispatch_worker_event_with_notification(
                &mut tabs,
                tab_id,
                event,
                !terminal_io.is_terminal_focused(),
            );
            changed = true;
        }
        while let Ok((tab_id, event)) = event_rx.try_recv() {
            dispatch_worker_event_with_notification(
                &mut tabs,
                tab_id,
                event,
                !terminal_io.is_terminal_focused(),
            );
            changed = true;
        }
        for tab in &mut tabs {
            if tab.app.pending_paste_autocomplete {
                tab.app.pending_paste_autocomplete = false;
                let tab_id = tab.id;
                let autocomplete_root = tab.autocomplete_root.clone();
                schedule_prompt_autocomplete(
                    &mut tab.app,
                    tab_id,
                    autocomplete_root,
                    &event_tx,
                    false,
                );
                // Scheduling can drop the menu and rewrite the prompt row, so a
                // frame with that state has to be painted even though no key or
                // worker event caused it.
                changed = true;
            }
        }
        for tab in &mut tabs {
            let login_open = tab.app.login.is_some();
            login::poll(&mut tab.app);
            // `poll` closes the panel and writes `app.status` when a login finishes
            // or disconnects; catching the transition here paints the last login
            // frame and the status line on the iteration that made the change.
            if login_open != tab.app.login.is_some() {
                changed = true;
            }
        }
        let now = Instant::now();
        for tab in &mut tabs {
            if tab.app.refresh_retry_status(now) {
                changed = true;
            }
        }
        let mut unresolved_agent_settings = Vec::new();
        for tab in &mut tabs {
            if tab.worker.as_ref().is_some_and(JoinHandle::is_finished) {
                if tab.app.agent_setting_sync_owner == Some(tab.id)
                    && let (Some(setting), Some(sync_id)) =
                        (tab.app.agent_setting_pending, tab.app.agent_setting_sync_id)
                    && !tab.app.agent_setting_uncertain.contains(&setting)
                {
                    unresolved_agent_settings.push((
                        tab.id,
                        UiEvent::AgentSettingFinished {
                            command: String::new(),
                            sync_id,
                            setting,
                            enabled: None,
                            error: Some(format!(
                                "session worker ended while changing {}; reconnect to refresh the session state",
                                setting.label()
                            )),
                            uncertain: true,
                        },
                    ));
                }
                let task = tab.worker.take().expect("worker checked above");
                // Taking the worker means this block rewrites the tab state, the
                // status line and possibly the transcript; without a repaint the
                // spinner and "Working…" border would stay on screen forever.
                changed = true;
                match task.await {
                    Ok(Ok(())) => {
                        tab.app.model_switch_pending = false;
                        tab.app.thinking_switch_pending = false;
                        tab.app.agent_setting_pending = None;
                        tab.app.manual_compaction_pending = false;
                        tab.app.state = RunState::Unavailable;
                        tab.app.status = "Session ended · close this tab to continue".to_owned();
                    }
                    Ok(Err(error)) => {
                        tab.app.model_switch_pending = false;
                        tab.app.thinking_switch_pending = false;
                        tab.app.agent_setting_pending = None;
                        tab.app.manual_compaction_pending = false;
                        tab.app.transcript.push_str(&format!(
                            "\n[session error] {}\n",
                            sanitize_terminal_text(&format!("{error:#}"))
                        ));
                        tab.app.state = RunState::Unavailable;
                        tab.app.status =
                            "Session unavailable · close this tab to continue".to_owned();
                    }
                    Err(error) => {
                        tab.app.model_switch_pending = false;
                        tab.app.thinking_switch_pending = false;
                        tab.app.agent_setting_pending = None;
                        tab.app.manual_compaction_pending = false;
                        tab.app.transcript.push_str(&format!(
                            "\n[session task error] {}\n",
                            sanitize_terminal_text(&format!("{error:#}"))
                        ));
                        tab.app.state = RunState::Unavailable;
                        tab.app.status =
                            "Session unavailable · close this tab to continue".to_owned();
                    }
                }
                tab.app.follow_output();
            }
        }
        for (tab_id, event) in unresolved_agent_settings {
            dispatch_worker_event_with_notification(
                &mut tabs,
                tab_id,
                event,
                !terminal_io.is_terminal_focused(),
            );
            // These settings events are generated here rather than received from a
            // worker channel, so nothing else marks the frame dirty.
            changed = true;
        }

        if let Some(message) = theme::reload_if_changed() {
            tabs[active_tab].app.status = message;
            changed = true;
        }
        if tabs.iter().any(|tab| tab.app.login.is_some()) {
            changed = true;
        }

        let (width, _) = terminal::size().context("read terminal size")?;

        if let Some(terminal_event) = next_terminal_event(&mut deferred_terminal_events)? {
            changed = true;
            // Hit rows are the ones the terminal is currently showing.
            let tool_detail_rows = &last_rows.tool_details;
            let thinking_run_rows = &last_rows.thinking_runs;
            let tab_hits = &last_rows.tabs;
            let transcript_rows = &last_rows.transcript;
            match terminal_event {
                Event::FocusGained => {
                    terminal_io.set_terminal_focused(true);
                }
                Event::FocusLost => {
                    terminal_io.set_terminal_focused(false);
                }
                Event::Key(key)
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    if key.code == KeyCode::Esc {
                        tabs[active_tab].app.transcript_selection = None;
                    }
                    let input_width = usize::from(width.max(1));
                    let tab_id = tabs[active_tab].id;
                    let autocomplete_root = tabs[active_tab].autocomplete_root.clone();
                    let login_handled = login::handle_key(&mut tabs[active_tab].app, key);
                    let autocomplete_action = if login_handled {
                        None
                    } else {
                        handle_prompt_autocomplete_key(&mut tabs[active_tab].app, key)
                    };
                    let autocomplete_handled = autocomplete_action.is_some();
                    let explicit_tab_autocomplete = !login_handled
                        && autocomplete_action.is_none()
                        && tabs[active_tab]
                            .app
                            .keymap
                            .current()
                            .matches(&key, keymap::INPUT_TAB)
                        && prompt_editor_active(&tabs[active_tab].app)
                        && tabs[active_tab].app.theme_picker.is_none()
                        && extract_prompt_tab_autocomplete_key(
                            &tabs[active_tab].app.prompt,
                            tabs[active_tab].app.prompt_cursor_byte(),
                            tabs[active_tab].app.state,
                        )
                        .is_some_and(|key| {
                            !matches!(
                                &key.context,
                                PromptAutocompleteContext::Path
                                    | PromptAutocompleteContext::FilePath
                            ) || autocomplete_root.is_some()
                        });
                    let action = if login_handled {
                        Action::None
                    } else if let Some(action) = autocomplete_action {
                        action
                    } else if explicit_tab_autocomplete {
                        schedule_prompt_autocomplete(
                            &mut tabs[active_tab].app,
                            tab_id,
                            autocomplete_root.clone(),
                            &event_tx,
                            true,
                        );
                        Action::None
                    } else {
                        handle_key(&mut tabs[active_tab].app, key, input_width)
                    };
                    if !matches!(&action, Action::None) {
                        tabs[active_tab].app.cancel_prompt_autocomplete();
                    } else if !login_handled && !autocomplete_handled && !explicit_tab_autocomplete
                    {
                        schedule_prompt_autocomplete(
                            &mut tabs[active_tab].app,
                            tab_id,
                            autocomplete_root,
                            &event_tx,
                            false,
                        );
                    }
                    match action {
                        Action::Quit => break,
                        Action::Submit(prompt) => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            let queue_tx = tabs[active_tab].queue_tx.clone();
                            let session_reader = tabs[active_tab].session_reader.clone();
                            let session_id = tabs[active_tab].session_id;
                            let current_dir = tabs[active_tab].autocomplete_root.clone();
                            let remote_durable = match &mode {
                                SessionMode::Remote(remote) => {
                                    Some((remote.client.clone(), remote.access.clone()))
                                }
                                SessionMode::Local(_) => None,
                            };
                            if handle_tui_todos_command(&mut tabs[active_tab].app, &prompt)
                                || handle_tui_plan_command(
                                    &mut tabs[active_tab].app,
                                    Some(&setting_tx),
                                    &prompt,
                                )
                                || handle_tui_goal_command(
                                    &mut tabs[active_tab].app,
                                    Some(&setting_tx),
                                    &prompt,
                                )
                                || handle_tui_hotkeys_command(&mut tabs[active_tab].app, &prompt)
                                || login::handle_login_command(&mut tabs[active_tab].app, &prompt)
                                || handle_tui_logout_command(&mut tabs[active_tab].app, &prompt)
                                || handle_tui_export_command(
                                    &mut tabs[active_tab].app,
                                    session_reader.as_ref(),
                                    &prompt,
                                )
                                || handle_tui_session_info_command(
                                    &mut tabs[active_tab].app,
                                    tab_id,
                                    session_reader,
                                    &setting_tx,
                                    &event_tx,
                                    &prompt,
                                )
                                || handle_tui_theme_command(&mut tabs[active_tab].app, &prompt)
                                || handle_tui_import_command(
                                    &mut tabs[active_tab].app,
                                    match &mode {
                                        SessionMode::Local(local) => Some(&local.settings.store),
                                        SessionMode::Remote(_) => None,
                                    },
                                    &prompt,
                                )
                                || handle_tui_resume_command(
                                    &mut tabs[active_tab].app,
                                    match &mode {
                                        SessionMode::Local(local) => Some(&local.settings.store),
                                        SessionMode::Remote(_) => None,
                                    },
                                    current_dir,
                                    &prompt,
                                )
                                || handle_tui_clone_command(
                                    &mut tabs[active_tab].app,
                                    session_id,
                                    &prompt,
                                )
                                || handle_tui_fork_command(
                                    &mut tabs[active_tab].app,
                                    match &mode {
                                        SessionMode::Local(local) => Some(&local.settings.store),
                                        SessionMode::Remote(_) => None,
                                    },
                                    session_id,
                                    &prompt,
                                )
                                || {
                                    let reader = tabs[active_tab].session_reader.clone();
                                    handle_tui_tree_command(
                                        &mut tabs[active_tab].app,
                                        reader.as_ref(),
                                        session_id,
                                        matches!(&mode, SessionMode::Remote(_)),
                                        &setting_tx,
                                        &prompt,
                                    )
                                }
                                || handle_tui_settings_command(&mut tabs[active_tab].app, &prompt)
                                || handle_tui_scoped_models_command(
                                    &mut tabs[active_tab].app,
                                    &prompt,
                                )
                                || handle_tui_durable_command(
                                    &mut tabs[active_tab].app,
                                    tab_id,
                                    remote_durable,
                                    &event_tx,
                                    &prompt,
                                )
                                || handle_tui_reload_command(
                                    &mut tabs[active_tab],
                                    &mut mode,
                                    &prompt,
                                )
                            {
                                tabs[active_tab].app.follow_output();
                            } else if tabs[active_tab].app.has_pending_session_operation() {
                                tabs[active_tab].app.status =
                                    "Wait for the current session operation to finish before submitting"
                                        .to_owned();
                            } else if tabs[active_tab].app.pending_queue_input.is_some() {
                                tabs[active_tab].app.status =
                                    "Wait for the queued input to be acknowledged before submitting"
                                        .to_owned();
                            } else if handle_tui_session_name_command(
                                &mut tabs[active_tab].app,
                                &setting_tx,
                                &prompt,
                            ) || handle_tui_model_command(
                                &mut tabs[active_tab].app,
                                &setting_tx,
                                &prompt,
                            ) {
                                tabs[active_tab].app.follow_output();
                            } else if handle_tui_agent_setting_command(
                                &mut tabs[active_tab].app,
                                &setting_tx,
                                &prompt,
                                next_agent_setting_sync_id,
                            ) {
                                let sync_id = next_agent_setting_sync_id;
                                next_agent_setting_sync_id =
                                    next_agent_setting_sync_id.wrapping_add(1).max(1);
                                if tabs[active_tab].app.agent_setting_sync_id == Some(sync_id)
                                    && let Some(setting) =
                                        tabs[active_tab].app.agent_setting_pending
                                {
                                    let source_tab_id = tabs[active_tab].id;
                                    tabs[active_tab].app.agent_setting_sync_owner =
                                        Some(source_tab_id);
                                    let remote_session_id =
                                        tabs[active_tab].remote_session_id.clone();
                                    if let Some(session_id) = remote_session_id.as_deref() {
                                        for tab in &mut tabs {
                                            if tab.id != source_tab_id
                                                && tab.remote_session_id.as_deref()
                                                    == Some(session_id)
                                            {
                                                tab.app.shared_agent_setting_pending =
                                                    Some(SharedAgentSettingPending {
                                                        sync_id,
                                                        setting,
                                                        owner_tab_id: source_tab_id,
                                                        uncertain: false,
                                                    });
                                                tab.app.status = format!(
                                                    "Waiting for {} update in Tab {}",
                                                    setting.label(),
                                                    source_tab_id
                                                );
                                            }
                                        }
                                    }
                                }
                                tabs[active_tab].app.follow_output();
                            } else if handle_tui_manual_compaction_command(
                                &mut tabs[active_tab].app,
                                &setting_tx,
                                &prompt,
                            ) {
                                if tabs[active_tab].app.manual_compaction_pending {
                                    tabs[active_tab].cancel_tx.send_replace(CancelCommand::Idle);
                                    tabs[active_tab].app.state = RunState::Running;
                                    tabs[active_tab].app.status =
                                        "Compacting context… · Esc or Ctrl+C to interrupt"
                                            .to_owned();
                                }
                                tabs[active_tab].app.follow_output();
                            } else if handle_tui_thinking_command(
                                &mut tabs[active_tab].app,
                                &setting_tx,
                                &prompt,
                            ) {
                                tabs[active_tab].app.follow_output();
                            } else if tabs[active_tab].app.is_view_only() {
                                tabs[active_tab].app.status =
                                    "View-only guest · prompts are disabled".to_owned();
                            } else if handle_tui_image_command(&mut tabs[active_tab].app, &prompt)
                                || handle_tui_queue_input_command(
                                    &mut tabs[active_tab].app,
                                    &queue_tx,
                                    &prompt,
                                    matches!(&mode, SessionMode::Remote(_)),
                                )
                            {
                                tabs[active_tab].app.follow_output();
                            } else if matches!(&mode, SessionMode::Remote(_))
                                && let Some(error) = remote_prompt_size_error(
                                    &prompt,
                                    &tabs[active_tab].app.pending_images,
                                )
                            {
                                tabs[active_tab].app.status = error;
                                tabs[active_tab].app.follow_output();
                            } else {
                                let pending_images = tabs[active_tab].app.pending_images.clone();
                                let prompt_request = TuiPrompt {
                                    text: prompt.clone(),
                                    images: pending_images.clone(),
                                };
                                if tabs[active_tab].prompt_tx.send(prompt_request).is_ok() {
                                    tabs[active_tab].app.notification_prompt = Some(prompt.clone());
                                    tabs[active_tab].app.notification_assistant_text = None;
                                    tabs[active_tab].app.uncertain_queue_drafts.clear();
                                    if !prompt.is_empty() {
                                        tabs[active_tab].app.add_prompt_history(&prompt);
                                    }
                                    if matches!(&mode, SessionMode::Remote(_)) {
                                        tabs[active_tab].app.pending_remote_prompt =
                                            Some(PendingRemotePrompt {
                                                text: prompt.clone(),
                                                image_count: pending_images.len(),
                                            });
                                    }
                                    let attached = if pending_images.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" [{} image(s) attached]", pending_images.len())
                                    };
                                    append_user_transcript_message(
                                        &mut tabs[active_tab].app.transcript,
                                        &sanitize_terminal_text(&prompt),
                                        &attached,
                                    );
                                    tabs[active_tab].app.pending_images.clear();
                                    tabs[active_tab].app.pending_image_source_bytes = 0;
                                    if !prompt.is_empty()
                                        && tabs[active_tab].app.session_name.is_none()
                                        && tabs[active_tab].title.starts_with("Session ")
                                    {
                                        tabs[active_tab].title =
                                            tab_title(&prompt, tabs[active_tab].id);
                                    }
                                    tabs[active_tab].app.state = RunState::Running;
                                    tabs[active_tab].app.status = if pending_images.is_empty() {
                                        "Starting agent…".to_owned()
                                    } else {
                                        format!(
                                            "Starting agent · sending {} image(s)…",
                                            pending_images.len()
                                        )
                                    };
                                    tabs[active_tab].app.follow_output();
                                    tabs[active_tab].app.clear_prompt_text();
                                    tabs[active_tab].app.cursor = 0;
                                    tabs[active_tab].app.reset_prompt_undo_after_submit();
                                } else {
                                    tabs[active_tab].app.state = RunState::Unavailable;
                                    tabs[active_tab].app.status =
                                        "Session unavailable · press Esc or q to close".to_owned();
                                }
                            }
                            // Command handlers that bail out before touching the
                            // editor leave the submitted text in place; clear it
                            // unless the handler replaced it, e.g. `/goal edit`
                            // prefills the objective into the prompt.
                            if prompt.starts_with('/') {
                                clear_submitted_command(&mut tabs[active_tab].app, &prompt);
                            }
                            if let Some(session_id) =
                                tabs[active_tab].app.pending_resume_session.take()
                            {
                                match mode
                                    .create_resumed_tab(next_tab_id, session_id, event_tx.clone())
                                    .await
                                {
                                    Ok(tab) => {
                                        tabs.push(tab);
                                        active_tab = tabs.len() - 1;
                                        next_tab_id += 1;
                                    }
                                    Err(error) => {
                                        tabs[active_tab].app.status =
                                            format!("Could not resume session: {error:#}");
                                    }
                                }
                            }
                        }
                        Action::SubmitBash {
                            command,
                            exclude_from_context,
                        } => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            if setting_tx
                                .send(SessionSettingRequest::Bash {
                                    command: command.clone(),
                                    exclude_from_context,
                                })
                                .is_ok()
                            {
                                tabs[active_tab].app.bash_running = true;
                                tabs[active_tab].app.status = format!("Running `{command}`…");
                                let history = format!(
                                    "{}{command}",
                                    if exclude_from_context { "!!" } else { "!" }
                                );
                                tabs[active_tab].app.add_prompt_history(&history);
                                tabs[active_tab].app.clear_prompt_text();
                                tabs[active_tab].app.cursor = 0;
                                tabs[active_tab].app.reset_prompt_undo_after_submit();
                            } else {
                                tabs[active_tab].app.status =
                                    "Session unavailable · command was not sent".to_owned();
                            }
                        }
                        Action::Cancel => {
                            if tabs[active_tab].app.is_view_only() {
                                tabs[active_tab].app.status =
                                    "View-only guest · cancellation is disabled".to_owned();
                            } else if tabs[active_tab].app.bash_running {
                                tabs[active_tab].bash_control.abort_bash();
                                tabs[active_tab].app.status = "Interrupting command…".to_owned();
                            } else if tabs[active_tab].cancel_tx.send_replace(CancelCommand::User)
                                != CancelCommand::Shutdown
                            {
                                tabs[active_tab].app.clear_retry_status();
                                tabs[active_tab].app.abandon_interactions();
                                tabs[active_tab].app.state = RunState::Cancelling;
                                tabs[active_tab].app.status =
                                    "Interrupting current request…".to_owned();
                            }
                        }
                        Action::Respond(response) => {
                            if tabs[active_tab].app.is_view_only() {
                                tabs[active_tab].app.status =
                                    "View-only guest · interactions cannot be answered".to_owned();
                            } else if let Some(reply) =
                                tabs[active_tab].app.respond_to_interaction(response)
                            {
                                let delivered = tabs[active_tab]
                                    .remote_interaction_tx
                                    .as_ref()
                                    .is_some_and(|sender| sender.send(reply).is_ok());
                                if !delivered {
                                    tabs[active_tab].app.status =
                                        "Remote interaction channel is unavailable".to_owned();
                                }
                            }
                        }
                        Action::NewTab => {
                            let mut tab = mode.create_tab(next_tab_id, event_tx.clone()).await?;
                            if let Some(session_id) = tab.remote_session_id.as_deref()
                                && let Some(pending) = tabs
                                    .iter()
                                    .filter(|source| {
                                        source.remote_session_id.as_deref() == Some(session_id)
                                    })
                                    .find_map(|source| source.app.pending_remote_agent_setting())
                            {
                                tab.app.shared_agent_setting_pending = Some(pending);
                                tab.app.status = format!(
                                    "Waiting for {} update in shared remote session",
                                    pending.setting.label()
                                );
                                if pending.uncertain {
                                    let _ = tab.setting_tx.send(
                                        SessionSettingRequest::RefreshAgentSettings {
                                            sync_id: pending.sync_id,
                                        },
                                    );
                                }
                            }
                            tabs.push(tab);
                            active_tab = tabs.len() - 1;
                            next_tab_id += 1;
                        }
                        Action::ResumeTab(session_id) => {
                            match mode
                                .create_resumed_tab(next_tab_id, session_id, event_tx.clone())
                                .await
                            {
                                Ok(tab) => {
                                    tabs.push(tab);
                                    active_tab = tabs.len() - 1;
                                    next_tab_id += 1;
                                }
                                Err(error) => {
                                    tabs[active_tab].app.status =
                                        format!("Could not resume session: {error:#}");
                                }
                            }
                        }
                        Action::Suspend => {
                            #[cfg(unix)]
                            {
                                session.terminal_io().restore();
                                let pid = std::process::id().to_string();
                                let _ = std::process::Command::new("kill")
                                    .args(["-TSTP", &pid])
                                    .status();
                                session.reenter()?;
                            }
                            #[cfg(not(unix))]
                            {
                                tabs[active_tab].app.status =
                                    "Suspend is not supported on this platform".to_owned();
                            }
                        }
                        Action::CopyLastMessage => {
                            let tab_id = tabs[active_tab].id;
                            let session_reader = tabs[active_tab].session_reader.clone();
                            handle_tui_copy_command(
                                &mut tabs[active_tab].app,
                                session_reader.as_ref(),
                                "/copy",
                                tab_id,
                                &event_tx,
                            );
                        }
                        Action::CopyPromptInput => {
                            let tab_id = tabs[active_tab].id;
                            handle_prompt_input_copy(&mut tabs[active_tab].app, tab_id, &event_tx);
                        }
                        Action::RenameSession { session_id, name } => {
                            if tabs[active_tab].session_id == Some(session_id) {
                                let command = format!("/name {name}");
                                let setting_tx = tabs[active_tab].setting_tx.clone();
                                handle_tui_session_name_command(
                                    &mut tabs[active_tab].app,
                                    &setting_tx,
                                    &command,
                                );
                            } else {
                                match &mode {
                                    SessionMode::Local(local) => {
                                        match local
                                            .settings
                                            .store
                                            .set_display_name(session_id, name.clone())
                                        {
                                            Ok(()) => {
                                                if let Some(picker) =
                                                    tabs[active_tab].app.session_picker.as_mut()
                                                    && let Some(item) = picker
                                                        .items
                                                        .iter_mut()
                                                        .find(|item| item.id == session_id)
                                                {
                                                    item.name = name.clone();
                                                }
                                                tabs[active_tab].app.status = format!(
                                                    "Renamed session {} to {}",
                                                    session_id,
                                                    sanitize_terminal_text(&name)
                                                );
                                            }
                                            Err(error) => {
                                                tabs[active_tab].app.status = format!(
                                                    "Could not rename session: {}",
                                                    sanitize_terminal_text(&format!("{error:#}"))
                                                );
                                            }
                                        }
                                    }
                                    SessionMode::Remote(_) => {
                                        tabs[active_tab].app.status =
                                            "Session rename is unavailable for remote tabs"
                                                .to_owned();
                                    }
                                }
                            }
                        }
                        Action::DeleteSession(session_id) => match &mode {
                            SessionMode::Local(local) => {
                                match local.settings.store.delete_session(session_id) {
                                    Ok(()) => {
                                        if let Some(picker) =
                                            tabs[active_tab].app.session_picker.as_mut()
                                        {
                                            if let Some(index) = picker
                                                .items
                                                .iter()
                                                .position(|item| item.id == session_id)
                                            {
                                                picker.items.remove(index);
                                            }
                                            let remaining = filtered_session_picker_items(
                                                &picker.items,
                                                &picker.query,
                                                picker.scope,
                                                picker.current_dir.as_deref(),
                                                picker.sort,
                                            )
                                            .len();
                                            picker.selected =
                                                picker.selected.min(remaining.saturating_sub(1));
                                        }
                                        tabs[active_tab].app.status =
                                            format!("Deleted session {session_id}");
                                    }
                                    Err(error) => {
                                        tabs[active_tab].app.status = format!(
                                            "Could not delete session: {}",
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        );
                                    }
                                }
                            }
                            SessionMode::Remote(_) => {
                                tabs[active_tab].app.status =
                                    "Session deletion is unavailable for remote tabs".to_owned();
                            }
                        },
                        Action::SetTreeLabel { target, label } => {
                            if matches!(mode, SessionMode::Remote(_)) {
                                tabs[active_tab].app.status =
                                    "Label editing is unsupported for remote sessions".to_owned();
                            } else if tabs[active_tab]
                                .setting_tx
                                .send(SessionSettingRequest::EntryLabel { target, label })
                                .is_err()
                            {
                                tabs[active_tab].app.status =
                                    "Session unavailable · label change was not sent".to_owned();
                            }
                        }
                        Action::NavigateTree {
                            target,
                            summarize,
                            custom_instructions,
                        } => {
                            if tabs[active_tab]
                                .setting_tx
                                .send(SessionSettingRequest::NavigateTree {
                                    target,
                                    summarize,
                                    custom_instructions,
                                })
                                .is_err()
                            {
                                tabs[active_tab].app.status =
                                    "Session unavailable · tree navigation was not requested"
                                        .to_owned();
                            } else {
                                tabs[active_tab].app.status = if summarize {
                                    "Summarizing branch and navigating…".to_owned()
                                } else {
                                    "Navigating session tree…".to_owned()
                                };
                            }
                        }
                        Action::OpenTree => {
                            let session_id = tabs[active_tab].session_id;
                            match &mode {
                                SessionMode::Local(_) => {
                                    let reader = tabs[active_tab].session_reader.clone();
                                    open_branch_tree(
                                        &mut tabs[active_tab].app,
                                        reader.as_ref(),
                                        session_id,
                                    );
                                }
                                SessionMode::Remote(_) => {
                                    if tabs[active_tab]
                                        .setting_tx
                                        .send(SessionSettingRequest::LoadTree)
                                        .is_ok()
                                    {
                                        tabs[active_tab].app.status =
                                            "Loading remote session tree…".to_owned();
                                    } else {
                                        tabs[active_tab].app.status =
                                            "Remote session unavailable · tree was not requested"
                                                .to_owned();
                                    }
                                }
                            }
                        }
                        Action::OpenFork => {
                            let session_id = tabs[active_tab].session_id;
                            handle_tui_fork_command(
                                &mut tabs[active_tab].app,
                                match &mode {
                                    SessionMode::Local(local) => Some(&local.settings.store),
                                    SessionMode::Remote(_) => None,
                                },
                                session_id,
                                "/fork",
                            );
                        }
                        Action::OpenResume => {
                            let current_dir = tabs[active_tab].autocomplete_root.clone();
                            handle_tui_resume_command(
                                &mut tabs[active_tab].app,
                                match &mode {
                                    SessionMode::Local(local) => Some(&local.settings.store),
                                    SessionMode::Remote(_) => None,
                                },
                                current_dir,
                                "/resume",
                            );
                        }
                        Action::CloseTab => {
                            if close_tab_at(
                                active_tab,
                                &mut tabs,
                                &mut active_tab,
                                &mode,
                                &event_tx,
                                &mut event_rx,
                                &mut deferred_events,
                                &mut next_tab_id,
                            )
                            .await?
                            {
                                break;
                            }
                        }
                        Action::NextTab => {
                            active_tab = (active_tab + 1) % tabs.len();
                            reset_double_key_timers(&mut tabs[active_tab].app);
                        }
                        Action::PreviousTab => {
                            active_tab = active_tab.checked_sub(1).unwrap_or(tabs.len() - 1);
                            reset_double_key_timers(&mut tabs[active_tab].app);
                        }
                        Action::CycleModel(direction) => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            cycle_tui_model(&mut tabs[active_tab].app, &setting_tx, direction);
                        }
                        Action::OpenModelPicker => open_model_picker(&mut tabs[active_tab].app),
                        Action::Settings(row) => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            let queue_control = tabs[active_tab].queue_control.clone();
                            match row {
                                SettingsRow::Model => {
                                    open_model_picker(&mut tabs[active_tab].app);
                                }
                                SettingsRow::Theme => {
                                    handle_tui_theme_command(&mut tabs[active_tab].app, "/theme");
                                }
                                SettingsRow::ThinkingLevel => {
                                    cycle_tui_thinking_level(
                                        &mut tabs[active_tab].app,
                                        &setting_tx,
                                    );
                                }
                                SettingsRow::AutoCompaction | SettingsRow::AutoRetry => {
                                    let setting = if row == SettingsRow::AutoCompaction {
                                        AutoAgentSetting::Compaction
                                    } else {
                                        AutoAgentSetting::Retry
                                    };
                                    let enabled = match setting {
                                        AutoAgentSetting::Compaction => {
                                            !tabs[active_tab].app.auto_compaction_enabled
                                        }
                                        AutoAgentSetting::Retry => {
                                            !tabs[active_tab].app.auto_retry_enabled
                                        }
                                    };
                                    let command = format!(
                                        "/{} {}",
                                        match setting {
                                            AutoAgentSetting::Compaction => "auto-compact",
                                            AutoAgentSetting::Retry => "auto-retry",
                                        },
                                        if enabled { "on" } else { "off" }
                                    );
                                    let sync_id = next_agent_setting_sync_id;
                                    if handle_tui_agent_setting_command(
                                        &mut tabs[active_tab].app,
                                        &setting_tx,
                                        &command,
                                        sync_id,
                                    ) {
                                        next_agent_setting_sync_id =
                                            next_agent_setting_sync_id.wrapping_add(1).max(1);
                                        if tabs[active_tab].app.agent_setting_sync_id
                                            == Some(sync_id)
                                            && let Some(setting) =
                                                tabs[active_tab].app.agent_setting_pending
                                        {
                                            save_agent_setting_default(
                                                &mut tabs[active_tab].app,
                                                setting,
                                                enabled,
                                            );
                                            let source_tab_id = tabs[active_tab].id;
                                            tabs[active_tab].app.agent_setting_sync_owner =
                                                Some(source_tab_id);
                                            let remote_session_id =
                                                tabs[active_tab].remote_session_id.clone();
                                            if let Some(session_id) = remote_session_id.as_deref() {
                                                for tab in &mut tabs {
                                                    if tab.id != source_tab_id
                                                        && tab.remote_session_id.as_deref()
                                                            == Some(session_id)
                                                    {
                                                        tab.app.shared_agent_setting_pending =
                                                            Some(SharedAgentSettingPending {
                                                                sync_id,
                                                                setting,
                                                                owner_tab_id: source_tab_id,
                                                                uncertain: false,
                                                            });
                                                        tab.app.status = format!(
                                                            "Waiting for {} update in Tab {}",
                                                            setting.label(),
                                                            source_tab_id
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                SettingsRow::TaskCompletionNotifications => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_task_completion_notification_mode();
                                    tabs[active_tab].app.task_completion_notification_mode = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_task_completion_notification_mode(
                                            value,
                                        ) {
                                            Ok(()) => format!(
                                                "Task completion notifications: {}",
                                                value.as_str()
                                            ),
                                            Err(error) => format!(
                                                "Task completion notifications: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::SteeringMode => {
                                    let value = next_queue_mode(tabs[active_tab].app.steering_mode);
                                    handle_tui_queue_mode_command(
                                        &mut tabs[active_tab].app,
                                        queue_control.as_ref(),
                                        &setting_tx,
                                        QueueInputMode::Steer,
                                        value,
                                    );
                                }
                                SettingsRow::FollowUpMode => {
                                    let value =
                                        next_queue_mode(tabs[active_tab].app.follow_up_mode);
                                    handle_tui_queue_mode_command(
                                        &mut tabs[active_tab].app,
                                        queue_control.as_ref(),
                                        &setting_tx,
                                        QueueInputMode::FollowUp,
                                        value,
                                    );
                                }
                                SettingsRow::EditorPadding => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_editor_padding_x();
                                    tabs[active_tab].app.editor_padding_x = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_editor_padding_x(value) {
                                            Ok(()) => format!("Editor padding: {value}"),
                                            Err(error) => format!(
                                                "Editor padding: {value} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::OutputPadding => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_output_pad();
                                    tabs[active_tab].app.output_pad = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_output_pad(value) {
                                            Ok(()) => format!("Output padding: {value}"),
                                            Err(error) => format!(
                                                "Output padding: {value} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::AutocompleteMaxVisible => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_autocomplete_max_visible();
                                    tabs[active_tab].app.autocomplete_max_visible = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_autocomplete_max_visible(value) {
                                            Ok(()) => {
                                                format!("Autocomplete max items: {value}")
                                            }
                                            Err(error) => format!(
                                                "Autocomplete max items: {value} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::HideThinking => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_hide_thinking_block();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_thinking_blocks = !value;
                                    app.toggled_thinking_runs.clear();
                                    app.status = match preferences::set_hide_thinking_block(value) {
                                        Ok(()) => {
                                            format!("Hide thinking blocks: {}", on_off(value))
                                        }
                                        Err(error) => format!(
                                            "Hide thinking blocks: {} · could not save: {}",
                                            on_off(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::QuietStartup => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_quiet_startup();
                                    tabs[active_tab].app.quiet_startup = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_quiet_startup(value) {
                                            Ok(()) => {
                                                format!("Quiet startup: {}", on_off(value))
                                            }
                                            Err(error) => format!(
                                                "Quiet startup: {} · could not save: {}",
                                                on_off(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::DoubleEscape => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_double_escape_action();
                                    tabs[active_tab].app.double_escape_action = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_double_escape_action(value) {
                                            Ok(()) => {
                                                format!("Double-Escape action: {}", value.as_str())
                                            }
                                            Err(error) => format!(
                                                "Double-Escape action: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::TreeFilter => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_tree_filter_mode();
                                    tabs[active_tab].app.tree_filter_mode = value;
                                    tabs[active_tab].app.status =
                                        match preferences::set_tree_filter_mode(value) {
                                            Ok(()) => {
                                                format!("Tree filter: {}", value.label())
                                            }
                                            Err(error) => format!(
                                                "Tree filter: {} · could not save: {}",
                                                value.label(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::SkillCommands => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_enable_skill_commands();
                                    let app = &mut tabs[active_tab].app;
                                    app.enable_skill_commands = value;
                                    if let SessionMode::Local(local) = &mode {
                                        app.prompt_resource_items =
                                            prompt_resource_autocomplete_items(
                                                local.settings.prompt_templates.commands(),
                                                local.settings.skills.iter(),
                                                value,
                                            );
                                        app.prompt_resource_items
                                            .extend(global_plugin_prompt_autocomplete_items());
                                    }
                                    app.status = match preferences::set_enable_skill_commands(value)
                                    {
                                        Ok(()) => {
                                            format!("Skill commands: {}", on_off(value))
                                        }
                                        Err(error) => format!(
                                            "Skill commands: {} · could not save: {}",
                                            on_off(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::ShowImages => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_show_images();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_images = value;
                                    app.sync_image_preview_settings();
                                    app.status = match preferences::set_show_images(value) {
                                        Ok(()) => format!("Show images: {}", on_off(value)),
                                        Err(error) => format!(
                                            "Show images: {} · could not save: {}",
                                            on_off(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::ImageWidth => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_image_width_cells();
                                    let app = &mut tabs[active_tab].app;
                                    app.image_width_cells = value;
                                    app.sync_image_preview_settings();
                                    app.status = match preferences::set_image_width_cells(value) {
                                        Ok(()) => format!("Image width: {value}"),
                                        Err(error) => format!(
                                            "Image width: {value} · could not save: {}",
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::AutoResizeImages => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_auto_resize_images();
                                    let app = &mut tabs[active_tab].app;
                                    app.auto_resize_images = value;
                                    app.status = match preferences::set_auto_resize_images(value) {
                                        Ok(()) => {
                                            format!("Auto-resize images: {}", on_off(value))
                                        }
                                        Err(error) => format!(
                                            "Auto-resize images: {} · could not save: {}",
                                            on_off(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::BlockImages => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_block_images();
                                    let app = &mut tabs[active_tab].app;
                                    app.block_images = value;
                                    app.sync_image_preview_settings();
                                    app.status = match preferences::set_block_images(value) {
                                        Ok(()) => format!("Block images: {}", on_off(value)),
                                        Err(error) => format!(
                                            "Block images: {} · could not save: {}",
                                            on_off(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::HardwareCursor => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_show_hardware_cursor();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_hardware_cursor = value;
                                    app.status = match preferences::set_show_hardware_cursor(value)
                                    {
                                        Ok(()) => {
                                            format!("Hardware cursor: {}", on_off(value))
                                        }
                                        Err(error) => format!(
                                            "Hardware cursor: {} · could not save: {}",
                                            on_off(value),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::TerminalProgress => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_show_terminal_progress();
                                    let app = &mut tabs[active_tab].app;
                                    app.show_terminal_progress = value;
                                    app.status =
                                        match preferences::set_show_terminal_progress(value) {
                                            Ok(()) => {
                                                format!("Terminal progress: {}", on_off(value))
                                            }
                                            Err(error) => format!(
                                                "Terminal progress: {} · could not save: {}",
                                                on_off(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::Scrollbar => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_fullscreen_scrollbar();
                                    let app = &mut tabs[active_tab].app;
                                    app.scrollbar_mode = value;
                                    app.status = match preferences::set_fullscreen_scrollbar(value)
                                    {
                                        Ok(()) => {
                                            format!("Fullscreen scrollbar: {}", value.as_str())
                                        }
                                        Err(error) => format!(
                                            "Fullscreen scrollbar: {} · could not save: {}",
                                            value.as_str(),
                                            sanitize_terminal_text(&format!("{error:#}"))
                                        ),
                                    };
                                }
                                SettingsRow::CopyOnSelect => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_fullscreen_copy_on_select();
                                    let app = &mut tabs[active_tab].app;
                                    app.copy_on_select = value;
                                    app.status =
                                        match preferences::set_fullscreen_copy_on_select(value) {
                                            Ok(()) => {
                                                format!("Copy on select: {}", on_off(value))
                                            }
                                            Err(error) => format!(
                                                "Copy on select: {} · could not save: {}",
                                                on_off(value),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::WheelScroll => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_fullscreen_wheel_scroll_lines();
                                    let app = &mut tabs[active_tab].app;
                                    app.wheel_scroll_lines = value;
                                    let label = match value {
                                        Some(lines) => lines.to_string(),
                                        None => "auto".to_owned(),
                                    };
                                    app.status =
                                        match preferences::set_fullscreen_wheel_scroll_lines(value)
                                        {
                                            Ok(()) => format!("Wheel scroll lines: {label}"),
                                            Err(error) => format!(
                                                "Wheel scroll lines: {label} · could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::Mermaid => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_markdown_mermaid();
                                    tabs[active_tab].app.status =
                                        match preferences::set_markdown_mermaid(value) {
                                            Ok(()) => {
                                                format!("Mermaid diagrams: {}", value.as_str())
                                            }
                                            Err(error) => format!(
                                                "Mermaid diagrams: {} · could not save: {}",
                                                value.as_str(),
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                                SettingsRow::CodeIndent => {
                                    let value = app_tui_preferences(&tabs[active_tab].app)
                                        .next_markdown_code_block_indent();
                                    tabs[active_tab].app.status =
                                        match preferences::set_markdown_code_block_indent(value) {
                                            Ok(()) => format!(
                                                "Code block indent: {:?}",
                                                preferences::markdown_code_block_indent()
                                            ),
                                            Err(error) => format!(
                                                "Code block indent: could not save: {}",
                                                sanitize_terminal_text(&format!("{error:#}"))
                                            ),
                                        };
                                }
                            }
                        }
                        Action::SelectModel(value) => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            select_tui_model(&mut tabs[active_tab].app, &setting_tx, &value);
                        }
                        Action::PasteClipboard => {
                            let tab_id = tabs[active_tab].id;
                            request_clipboard_paste(&mut tabs[active_tab].app, tab_id, &event_tx);
                        }
                        Action::CycleThinkingLevel => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            cycle_tui_thinking_level(&mut tabs[active_tab].app, &setting_tx);
                        }
                        Action::ToggleProgressDetails => {
                            let app = &mut tabs[active_tab].app;
                            app.show_progress_details = !app.show_progress_details;
                            let key = app.keymap.current().display_keys(keymap::PROGRESS_TOGGLE);
                            app.status = if app.show_progress_details {
                                format!("Goal/TODO details shown · {key} to hide")
                            } else {
                                format!("Goal/TODO details hidden · {key} to show")
                            };
                        }
                        Action::ToggleToolDetails => {
                            tabs[active_tab].app.toggle_all_tool_details();
                        }
                        Action::ToggleThinkingBlocks => {
                            let app = &mut tabs[active_tab].app;
                            app.show_thinking_blocks = !app.show_thinking_blocks;
                            app.toggled_thinking_runs.clear();
                            let key = app.keymap.current().display_keys(keymap::THINKING_TOGGLE);
                            app.status = if app.show_thinking_blocks {
                                format!("Thinking blocks shown · {key} to hide")
                            } else {
                                format!("Thinking blocks hidden · {key} to show")
                            };
                        }
                        Action::SetThinking(selection) => {
                            tabs[active_tab].app.thinking_picker = None;
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            let command =
                                format!("/thinking {}", thinking_selection_label(selection));
                            request_thinking_selection(
                                &mut tabs[active_tab].app,
                                &setting_tx,
                                selection,
                                &command,
                            );
                        }
                        Action::SaveThinkingLevel => {
                            let app = &mut tabs[active_tab].app;
                            app.status = thinking_save_status(app, &theme::settings_path());
                        }
                        Action::QueueFollowUp => {
                            let queue_tx = tabs[active_tab].queue_tx.clone();
                            queue_follow_up_prompt(
                                &mut tabs[active_tab].app,
                                &queue_tx,
                                matches!(&mode, SessionMode::Remote(_)),
                            );
                        }
                        Action::Dequeue => {
                            let tab = &mut tabs[active_tab];
                            match tab.dequeue_tx.send(()) {
                                Ok(()) => {
                                    tab.app.status = "Restoring queued messages…".to_owned();
                                }
                                Err(_) => {
                                    tab.app.status =
                                        "Session unavailable · queued messages were not restored"
                                            .to_owned();
                                }
                            }
                        }
                        Action::ExternalEditor => {
                            run_external_editor(&mut tabs[active_tab].app, &session);
                        }
                        Action::FocusToolDetails => {
                            tabs[active_tab].app.focus_tool_details();
                        }
                        Action::ExitToolDetailFocus => {
                            tabs[active_tab].app.exit_tool_detail_focus();
                        }
                        Action::MoveToolDetailFocus(direction) => {
                            tabs[active_tab].app.move_tool_detail_focus(direction);
                        }
                        Action::ToggleFocusedToolDetail => {
                            tabs[active_tab].app.toggle_focused_tool_detail();
                        }
                        Action::ExpandFocusedToolDetail => {
                            tabs[active_tab].app.set_focused_tool_detail_expanded(true);
                        }
                        Action::CollapseFocusedToolDetail => {
                            tabs[active_tab].app.set_focused_tool_detail_expanded(false);
                        }
                        Action::ToggleAccess => match &mode {
                            SessionMode::Remote(remote) => {
                                let session_id = tabs[active_tab]
                                    .remote_session_id
                                    .clone()
                                    .context("remote tab has no session ID")?;
                                let panel = open_access_panel(
                                    &remote.client,
                                    remote.access.clone(),
                                    session_id,
                                )
                                .await;
                                tabs[active_tab].app.access_panel = Some(panel);
                            }
                            SessionMode::Local(_) => {
                                tabs[active_tab].app.status =
                                    "Sharing controls require --server mode".to_owned();
                            }
                        },
                        Action::Access(access_action) => match access_action {
                            AccessAction::Close => {
                                tabs[active_tab].app.access_panel = None;
                            }
                            action => match &mode {
                                SessionMode::Remote(remote) => {
                                    if let Some(panel) = tabs[active_tab].app.access_panel.as_mut()
                                    {
                                        handle_access_action(panel, action, &remote.client).await;
                                    }
                                }
                                SessionMode::Local(_) => {}
                            },
                        },
                        Action::ApplyScopedModels(models) => match &mode {
                            SessionMode::Local(_) => {
                                if tabs[active_tab]
                                    .setting_tx
                                    .send(SessionSettingRequest::ScopedModels(models))
                                    .is_err()
                                {
                                    tabs[active_tab].app.status =
                                        "Session unavailable · model scope was not applied"
                                            .to_owned();
                                }
                            }
                            SessionMode::Remote(_) => {
                                tabs[active_tab].app.status =
                                    "Model scope is server-side and unavailable from remote tabs"
                                        .to_owned();
                            }
                        },
                        Action::SaveScopedModels(save) => {
                            let result = match &save {
                                ScopedModelsSave::Clear => vanora_core::clear_enabled_models(),
                                ScopedModelsSave::Persist(patterns) => {
                                    vanora_core::persist_enabled_models(patterns)
                                }
                            };
                            match result {
                                Ok(()) => {
                                    if let Some(editor) =
                                        tabs[active_tab].app.scoped_models_editor.as_mut()
                                    {
                                        editor.dirty = false;
                                    }
                                    if let SessionMode::Local(local) = &mut mode {
                                        local.settings.scoped_models =
                                            tabs[active_tab].app.scoped_models.clone();
                                    }
                                    tabs[active_tab].app.status = match &save {
                                        ScopedModelsSave::Clear => {
                                            "Model scope cleared · all authenticated models are available"
                                                .to_owned()
                                        }
                                        ScopedModelsSave::Persist(patterns) => format!(
                                            "Model scope saved · {} pattern(s)",
                                            patterns.len()
                                        ),
                                    };
                                }
                                Err(error) => {
                                    tabs[active_tab].app.status = format!(
                                        "Could not save model scope: {}",
                                        sanitize_terminal_text(&format!("{error:#}"))
                                    );
                                }
                            }
                        }
                        Action::Durable(action) => match &mode {
                            SessionMode::Remote(remote)
                                if matches!(&remote.access, RemoteAccess::Owner) =>
                            {
                                let client = remote.client.clone();
                                match action {
                                    DurableAction::Refresh => request_durable_tasks(
                                        client,
                                        tabs[active_tab].id,
                                        event_tx.clone(),
                                    ),
                                    DurableAction::OpenDetail(task_id) => {
                                        request_durable_task_detail(
                                            client,
                                            tabs[active_tab].id,
                                            task_id,
                                            event_tx.clone(),
                                        );
                                    }
                                    DurableAction::LoadNextPage {
                                        task_id,
                                        conversation_id,
                                        after,
                                    } => request_durable_entries_page(
                                        client,
                                        tabs[active_tab].id,
                                        task_id,
                                        conversation_id,
                                        after,
                                        event_tx.clone(),
                                    ),
                                }
                            }
                            _ => {
                                tabs[active_tab].app.status =
                                    "Durable is owner/server-only · this tab cannot access it"
                                        .to_owned();
                            }
                        },
                        Action::None => {}
                    }
                    if let Some((source_id, point, prompt)) =
                        tabs[active_tab].app.pending_branch.take()
                    {
                        match mode
                            .create_branched_tab(next_tab_id, source_id, point, event_tx.clone())
                            .await
                        {
                            Ok(mut tab) => {
                                if let Some(prompt) = prompt {
                                    tab.app.set_prompt(prompt);
                                }
                                tabs.push(tab);
                                active_tab = tabs.len() - 1;
                                next_tab_id += 1;
                            }
                            Err(error) => {
                                tabs[active_tab].app.status =
                                    format!("Could not open branch: {error:#}");
                            }
                        }
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        // Every press drops the previous drag; a press in the transcript starts a
                        // new one, and a press without motion keeps today's click behaviour.
                        tabs[active_tab].app.transcript_selection = None;
                        // The tab strip is the pinned row above the transcript document.
                        if mouse.row == 0
                            && let Some((index, close)) = tab_hits
                                .iter()
                                .find(|hit| mouse.column >= hit.start && mouse.column <= hit.end)
                                .map(|hit| {
                                    (
                                        hit.index,
                                        mouse.column >= hit.close_start
                                            && mouse.column <= hit.close_end,
                                    )
                                })
                        {
                            if close {
                                if close_tab_at(
                                    index,
                                    &mut tabs,
                                    &mut active_tab,
                                    &mode,
                                    &event_tx,
                                    &mut event_rx,
                                    &mut deferred_events,
                                    &mut next_tab_id,
                                )
                                .await?
                                {
                                    break;
                                }
                            } else {
                                active_tab = index;
                                reset_double_key_timers(&mut tabs[active_tab].app);
                            }
                        } else if let Some(cell) = transcript_rows.cell(mouse.row, mouse.column) {
                            tabs[active_tab].app.transcript_selection = Some(TranscriptSelection {
                                anchor: cell,
                                cursor: cell,
                                dragged: false,
                                window_start: transcript_rows.first_line,
                            });
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        if let Some(selection) = tabs[active_tab].app.transcript_selection.as_mut()
                            && let Some(cell) =
                                transcript_rows.clamped_cell(mouse.row, mouse.column)
                            && cell != selection.cursor
                        {
                            selection.cursor = cell;
                            selection.dragged = true;
                        }
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        let keep_selection = !tabs[active_tab].app.copy_on_select
                            && tabs[active_tab]
                                .app
                                .transcript_selection
                                .is_some_and(|selection| selection.dragged);
                        if !keep_selection
                            && let Some(selection) =
                                tabs[active_tab].app.transcript_selection.take()
                        {
                            if selection.dragged {
                                if let Some(text) = transcript_rows.selected_text(&selection)
                                    && !text.trim().is_empty()
                                {
                                    tabs[active_tab].app.status =
                                        "Copying transcript selection…".to_owned();
                                    spawn_clipboard_copy(
                                        &event_tx,
                                        tabs[active_tab].id,
                                        text,
                                        false,
                                        ClipboardCopySource::TranscriptSelection,
                                    );
                                }
                            } else if let Some((detail_id, _)) = tool_detail_rows
                                .iter()
                                .find(|(_, row)| *row == selection.anchor.row)
                            {
                                tabs[active_tab].app.toggle_tool_detail_by_id(*detail_id);
                            } else if let Some((run, _)) = thinking_run_rows
                                .iter()
                                .find(|(_, row)| *row == selection.anchor.row)
                            {
                                tabs[active_tab].app.toggle_thinking_run(*run);
                            }
                        }
                    }
                    MouseEventKind::Down(MouseButton::Right) => {
                        // The press pastes, like Ctrl+V, and leaves a live transcript drag
                        // selection to the paste path: only a left press drops the selection.
                        let tab_id = tabs[active_tab].id;
                        request_clipboard_paste(&mut tabs[active_tab].app, tab_id, &event_tx);
                    }
                    MouseEventKind::ScrollUp => {
                        let lines = tabs[active_tab].app.wheel_scroll_lines.unwrap_or(3);
                        tabs[active_tab].app.transcript_selection = None;
                        tabs[active_tab].app.scroll_from_bottom = tabs[active_tab]
                            .app
                            .scroll_from_bottom
                            .saturating_add(lines);
                    }
                    MouseEventKind::ScrollDown => {
                        let lines = tabs[active_tab].app.wheel_scroll_lines.unwrap_or(3);
                        tabs[active_tab].app.transcript_selection = None;
                        tabs[active_tab].app.scroll_from_bottom = tabs[active_tab]
                            .app
                            .scroll_from_bottom
                            .saturating_sub(lines);
                    }
                    _ => {}
                },
                Event::Paste(text) => {
                    let inserted_prompt = route_bracketed_paste(&mut tabs[active_tab].app, &text);
                    if inserted_prompt {
                        let tab_id = tabs[active_tab].id;
                        let autocomplete_root = tabs[active_tab].autocomplete_root.clone();
                        schedule_prompt_autocomplete(
                            &mut tabs[active_tab].app,
                            tab_id,
                            autocomplete_root,
                            &event_tx,
                            false,
                        );
                    }
                }
                _ => {}
            }
        }

        if changed {
            dirty = true;
        }
        if terminal_io.generation() != seen_generation {
            // The terminal was left and re-entered (suspend, external editor), which
            // always follows a terminal event, so the frame is already due.
            dirty = true;
        }
        if dirty && clock.is_due(Instant::now()) {
            // Hold the terminal lock for the whole frame. `restore()` runs on the
            // signal thread and writes LeaveAlternateScreen, so letting it run between
            // ratatui's cells and its trailing flush would leave garbage in the shell.
            let mut terminal_state = terminal_io.lock();
            if terminal_state.restored {
                // The shell owns the terminal, so no frame may be written at all: an
                // all-blank frame would erase the shell. Stop looking due so the loop
                // sleeps, and let the generation check repaint once it is ours again.
                dirty = false;
            } else {
                // OSC 7501, the window title, and OSC 9;4 are out-of-band: they move
                // no cell, so writing them next to the frame cannot desynchronise
                // ratatui's buffer. Only a changed status, title, or progress state is
                // written, never a frame that would just repeat the previous report.
                let app = &tabs[active_tab].app;
                let mut program_sequences = terminal_state
                    .program_status
                    .update(app.program_status(), app.session_name.as_deref());
                program_sequences.extend(
                    terminal_state.program_status.update_progress(
                        app.terminal_progress_active(),
                        app.show_terminal_progress,
                    ),
                );
                if !program_sequences.is_empty() {
                    let mut stdout = io::stdout();
                    for sequence in program_sequences {
                        execute!(stdout, Print(sequence))
                            .context("write terminal program status")?;
                    }
                    stdout.flush().context("flush terminal program status")?;
                }
                if terminal_state.generation != seen_generation {
                    seen_generation = terminal_state.generation;
                    // ratatui still holds the previous frame, and the alternate screen
                    // it was drawn on is gone, so forget the buffers and repaint every
                    // cell. `Terminal::clear` would do that too, but it first
                    // round-trips a cursor position query that fails on terminals which
                    // do not answer it.
                    let area = Rect::from(terminal.size().context("read terminal size")?);
                    terminal
                        .resize(area)
                        .context("reset terminal after re-enter")?;
                    // The re-entered alternate screen shows no image of the screen that was
                    // left, so every preview is placed again on the next frame.
                    image_painter.forget();
                }
                terminal
                    .draw(|frame| {
                        last_rows = draw(
                            &tabs[active_tab].app,
                            &tabs,
                            active_tab,
                            frame,
                            image_protocol,
                        );
                    })
                    .context("draw TUI")?;
                // The frame dropped a selection whose transcript window moved (a scroll, or
                // streamed output while following) or whose overlay took the rows away.
                if last_rows.selection_expired {
                    tabs[active_tab].app.transcript_selection = None;
                }
                // The frame is where the transcript's size is known: remember the painted rows so
                // a page step scrolls a screenful, and keep the offset inside the document so the
                // status row counts rows the reader really moved past.
                {
                    let app = &mut tabs[active_tab].app;
                    let top = last_rows
                        .document_rows
                        .saturating_sub(last_rows.painted_rows);
                    app.transcript_rows = last_rows.painted_rows.max(1);
                    app.scroll_from_bottom = app.scroll_from_bottom.min(top);
                    // Replacing the rows truncates them when the document got shorter, so a
                    // search never matches a row the last frame no longer drew.
                    app.last_transcript_text = std::mem::take(&mut last_rows.transcript_text);
                    app.last_user_prompt_rows = std::mem::take(&mut last_rows.user_prompt_rows);
                }
                clock.mark(Instant::now());
                dirty = false;
                // The graphics sequences follow the frame, under the lock that makes the frame
                // atomic: they have to land on the rows ratatui just painted, and must not be
                // interleaved with its writes. A terminal that takes the sequence draws over the
                // blanked thumbnail cells; one that ignores it keeps the frame as drawn.
                let sequences = image_painter.frame(&last_rows.images);
                if !sequences.is_empty() {
                    let mut stdout = io::stdout();
                    let _ = stdout.write_all(&sequences);
                    let _ = stdout.flush();
                }
            }
        }
        let wake_at = if dirty {
            clock.deadline(Instant::now())
        } else {
            Instant::now() + TICK
        };

        tokio::select! {
            _ = time::sleep_until(wake_at.into()) => {
                // The frame deadline can wake the loop every 16 ms during an input
                // burst, so the spinner keeps its own 50 ms cadence.
                let now = Instant::now();
                if now.saturating_duration_since(last_animation) >= TICK
                    && widgets::tab_strip::frame_is_animated(&tabs, active_tab, usize::from(width.max(1)))
                {
                    last_animation = now;
                    tabs[active_tab].app.spinner_frame =
                        tabs[active_tab].app.spinner_frame.wrapping_add(1);
                    dirty = true;
                }
            }
            event = event_rx.recv() => {
                if let Some((tab_id, event)) = event {
                    dispatch_worker_event_with_notification(
                        &mut tabs,
                        tab_id,
                        event,
                        !terminal_io.is_terminal_focused(),
                    );
                    dirty = true;
                }
            }
        }
    }

    // Restore the user's terminal before waiting for background workers to
    // settle; graceful shutdown may take longer than a single event-loop tick.
    termination_listener.abort();
    // Hand the screen back before the session leaves the alternate screen so a
    // ratatui frame can never land on the restored terminal.
    terminal.show_cursor().context("show terminal cursor")?;
    drop(terminal);
    drop(session);
    for tab in tabs {
        shutdown_tab(tab, &mut event_rx, &mut deferred_events).await;
    }
    Ok(())
}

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

fn transcript_from_session(
    store: &vanora_core::SessionStore,
    id: vanora_core::SessionId,
) -> Result<Transcript> {
    let snapshot = store.load(id)?;
    transcript_from_snapshot(&snapshot)
}

fn transcript_from_snapshot(snapshot: &vanora_core::SessionSnapshot) -> Result<Transcript> {
    let mut transcript = Transcript::default();
    let mut tool_names = std::collections::HashMap::new();
    for entry in snapshot.active_branch()? {
        if entry.kind == COMPACTION_ENTRY_KIND {
            append_compaction_summary(&mut transcript, entry);
            continue;
        }
        if entry.kind == BRANCH_SUMMARY_ENTRY_KIND {
            append_branch_summary(&mut transcript, entry);
            continue;
        }
        if entry.kind != "message" {
            continue;
        }
        let Some(kind) = entry.data.get("type").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let payload = entry.data.get("payload");
        match kind {
            // `user_at` is the timed variant of `user`: its payload is
            // `{"text": …}` and it never carries images.
            "user" | "user_with_images" | "user_at" => {
                let text = payload.and_then(serde_json::Value::as_str).or_else(|| {
                    payload
                        .and_then(|value| value.get("text"))
                        .and_then(serde_json::Value::as_str)
                });
                let has_images = kind == "user_with_images"
                    && payload
                        .and_then(|value| value.get("images"))
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|images| !images.is_empty());
                if text.is_some() || has_images {
                    let text = text.map(sanitize_terminal_text).unwrap_or_default();
                    let image_marker = if has_images { " [image]" } else { "" };
                    append_user_transcript_message(&mut transcript, &text, image_marker);
                    if has_images && let Some(payload) = payload {
                        transcript.record_persisted_user_images(payload);
                    }
                }
            }
            "assistant" => {
                let Some(payload) = payload else {
                    continue;
                };
                append_assistant_content(&mut transcript, payload);
                if let Some(calls) = payload
                    .get("tool_calls")
                    .and_then(serde_json::Value::as_array)
                {
                    for call in calls {
                        let id = call
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let name = call
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("tool");
                        tool_names.insert(id.to_owned(), name.to_owned());
                        let input = call.get("input").cloned().unwrap_or_else(|| json!({}));
                        transcript.record_tool_start(id.to_owned(), name.to_owned(), input);
                    }
                }
                if payload
                    .get("stop_reason")
                    .and_then(serde_json::Value::as_str)
                    == Some("aborted")
                {
                    transcript.push_str("[interrupted]\n");
                }
                transcript.push('\n');
            }
            "tool_result" => {
                let Some(payload) = payload else {
                    continue;
                };
                let is_error = payload
                    .get("is_error")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let id = payload
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let name = tool_names.get(id).map(String::as_str).unwrap_or("tool");
                let content = payload
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let duration_ms = payload
                    .get("duration_ms")
                    .or_else(|| {
                        payload
                            .get("replay")
                            .and_then(|replay| replay.get("duration_ms"))
                    })
                    .and_then(serde_json::Value::as_u64);
                let result_details = payload
                    .get("replay")
                    .and_then(|replay| replay.get("details"))
                    .or_else(|| payload.get("details"))
                    .cloned();
                if !transcript.record_tool_end(
                    id,
                    content.to_owned(),
                    is_error,
                    duration_ms,
                    result_details,
                ) {
                    let label = if is_error {
                        "tool error"
                    } else {
                        "tool result"
                    };
                    transcript.push_str(&format!(
                        "[{label}: {}] {}\n",
                        sanitize_terminal_text(name),
                        sanitize_terminal_text(content)
                    ));
                }
                transcript.record_persisted_tool_result_images(payload);
            }
            _ => {}
        }
    }
    Ok(transcript)
}

/// Width of the dim rules that frame a summary card. The transcript is a text buffer without a
/// known terminal width, so a card uses a fixed rule instead of drawing to the live width.
const SUMMARY_CARD_RULE_WIDTH: usize = 60;

/// Appends a summary entry as a card: dim rule, coloured title, markdown summary, optional dim
/// details, dim rule.
fn append_summary_card(
    transcript: &mut Transcript,
    title: &str,
    title_color: &str,
    details: &str,
    summary: &str,
    empty_notice: &str,
) {
    if !transcript.is_empty() && !transcript.ends_with('\n') {
        transcript.push('\n');
    }
    transcript.push('\n');
    let rule = "─".repeat(SUMMARY_CARD_RULE_WIDTH);
    transcript.push_theme_style("dim", None, &rule);
    transcript.push('\n');
    transcript.push_theme_style(title_color, None, title);
    transcript.push('\n');
    if summary.trim().is_empty() {
        transcript.push_theme_style("dim", None, empty_notice);
        transcript.push('\n');
    } else {
        transcript.begin_markdown();
        transcript.push_str(&sanitize_terminal_text(summary));
        transcript.end_markdown();
        transcript.push('\n');
    }
    if !details.is_empty() {
        transcript.push_theme_style("dim", None, details);
        transcript.push('\n');
    }
    transcript.push_theme_style("dim", None, &rule);
    transcript.push('\n');
}

fn append_branch_summary(transcript: &mut Transcript, entry: &vanora_core::SessionEntry) {
    let Some(data) = BranchSummaryData::from_entry(entry) else {
        return;
    };
    let mut details = format!("from {}", sanitize_single_line(&data.from_id));
    if let Some(total_tokens) = data
        .usage
        .as_ref()
        .and_then(|usage| usage.get("total_tokens"))
        .and_then(serde_json::Value::as_u64)
        .filter(|tokens| *tokens > 0)
    {
        details.push_str(&format!(" · {total_tokens} tokens"));
    }
    append_summary_card(
        transcript,
        "[branch summary]",
        "warning",
        &details,
        &data.summary,
        "Branch summary with no text summary.",
    );
}

fn append_compaction_summary(transcript: &mut Transcript, entry: &vanora_core::SessionEntry) {
    let Some(data) = CompactionEntryData::from_entry(entry) else {
        return;
    };
    let details = if data.tokens_before > 0 {
        format!(
            "estimated context before compaction: {} tokens",
            data.tokens_before
        )
    } else {
        String::new()
    };
    append_summary_card(
        transcript,
        "[compaction summary]",
        "accent",
        &details,
        &data.summary,
        "Provider-native compaction with no text summary.",
    );
}

fn append_assistant_content(transcript: &mut Transcript, payload: &serde_json::Value) {
    transcript.begin_markdown();
    let replay_content = payload
        .get("replay")
        .and_then(|replay| replay.get("content"))
        .or_else(|| payload.get("content"))
        .and_then(serde_json::Value::as_array);
    if let Some(blocks) = replay_content.filter(|blocks| !blocks.is_empty()) {
        for block in blocks {
            match block.get("type").and_then(serde_json::Value::as_str) {
                Some("text") => {
                    if let Some(text) = block
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .filter(|text| !text.is_empty())
                    {
                        transcript.push_str(&sanitize_terminal_text(text));
                    }
                }
                Some("thinking") => {
                    if let Some(thinking) =
                        block.get("thinking").and_then(serde_json::Value::as_str)
                    {
                        append_thinking_block(transcript, thinking);
                    }
                }
                Some("image") => {
                    transcript.end_markdown();
                    transcript.record_inline_image_blocks(std::iter::once(block));
                    transcript.begin_markdown();
                }
                _ => {}
            }
        }
    } else if let Some(text) = payload
        .get("text")
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.is_empty())
    {
        transcript.push_str(&sanitize_terminal_text(text));
    }
    transcript.end_markdown();
    if !transcript.ends_with('\n') {
        transcript.push('\n');
    }
}

fn append_thinking_block(transcript: &mut Transcript, thinking: &str) {
    let thinking = sanitize_terminal_text(thinking);
    if thinking.trim().is_empty() {
        return;
    }
    transcript.end_markdown();
    if !transcript.is_empty() && !transcript.ends_with('\n') {
        transcript.push('\n');
    }
    transcript.begin_theme_style("thinkingText", None);
    transcript.begin_thinking();
    transcript.push_str(&thinking);
    if !transcript.ends_with('\n') {
        transcript.push('\n');
    }
    transcript.push('\n');
    transcript.end_thinking();
    transcript.end_theme_style();
    transcript.begin_markdown();
}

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

async fn shutdown_tab(
    tab: Tab,
    event_rx: &mut mpsc::UnboundedReceiver<(usize, UiEvent)>,
    deferred_events: &mut VecDeque<(usize, UiEvent)>,
) {
    let mut tab = tab;
    let tab_id = tab.id;
    tab.cancel_tx.send_replace(CancelCommand::Shutdown);
    tab.app.abandon_interactions();
    drop(tab.prompt_tx);
    drop(tab.queue_tx);
    drop(tab.setting_tx);
    drop(tab.cancel_tx);
    if let Some(worker) = tab.worker {
        let _ = worker.await;
    }
    if let Some(interaction_worker) = tab.interaction_worker {
        let _ = interaction_worker.await;
    }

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

async fn run_remote_session_worker(params: RemoteSessionWorkerParams) -> Result<()> {
    let RemoteSessionWorkerParams {
        tab_id,
        session_id,
        client,
        writer,
        reader,
        mut prompt_rx,
        mut queue_rx,
        mut dequeue_rx,
        mut setting_rx,
        mut interaction_rx,
        mut cancel_rx,
        event_tx,
    } = params;
    const INITIAL_RECONNECT_DELAY: Duration = Duration::from_millis(250);
    const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(5);

    let prompt_id_namespace = uuid::Uuid::new_v4().simple().to_string();
    let mut connection = Some((writer, reader));
    let mut next_command_id = 1_u64;
    let mut active_prompt = ActiveRemotePrompt::default();
    let mut interactions_open = true;
    let mut history_loaded_once = false;
    let mut abort_pending = false;
    let mut pending_abort_id: Option<String> = None;
    let mut clear_queue_pending = false;
    let mut pending_queue_clear_id: Option<String> = None;
    let mut queue_clear_reason = QueueRestoreReason::Interrupted;
    let mut queue_clear_uncertain = false;
    let mut cancel_event_reported = false;
    let mut ignored_prompt_settlements = HashSet::new();
    let mut pending_settlements = HashMap::<String, PendingRemoteSettlement>::new();
    let mut event_cursors = HashMap::<String, u64>::new();
    let mut pending_settings = HashMap::<String, SessionSettingRequest>::new();
    let mut tracked_queue_inputs = Vec::<QueuedInputRequest>::new();
    let mut pending_agent_settings_refreshes = HashSet::<u64>::new();
    let mut prompt_commands_refresh = false;
    let mut setting_channel_open = true;
    let mut queue_channel_open = true;
    let mut dequeue_channel_open = true;
    let mut reconnecting = false;
    let mut reconnect_delay = INITIAL_RECONNECT_DELAY;

    loop {
        let (writer, reader) = if let Some(connection) = connection.take() {
            connection
        } else {
            if reconnecting {
                let status = remote_reconnect_status(
                    &active_prompt,
                    format!("retrying in {:.1}s", reconnect_delay.as_secs_f32()),
                );
                let _ = event_tx.send((tab_id, UiEvent::RemoteReconnecting(status)));
                tokio::select! {
                    _ = time::sleep(reconnect_delay) => {}
                    command = cancel_rx.changed() => {
                        let command = if command.is_ok() {
                            *cancel_rx.borrow_and_update()
                        } else {
                            CancelCommand::Shutdown
                        };
                        match command {
                            CancelCommand::Shutdown => return Ok(()),
                            CancelCommand::User => {
                                drain_queued_remote_prompts(&mut prompt_rx);
                                if active_prompt.id.is_some() {
                                    active_prompt.cancelled = true;
                                }
                                clear_queue_pending = true;
                                queue_clear_reason = QueueRestoreReason::Interrupted;
                                abort_pending = true;
                                cancel_event_reported = false;
                            }
                            CancelCommand::Idle => {}
                        }
                    }
                }
            }

            let connect =
                client.connect_session_after(&session_id, event_cursors.get(&session_id).copied());
            tokio::pin!(connect);
            let connection = loop {
                tokio::select! {
                    result = &mut connect => break result,
                    command = cancel_rx.changed() => {
                        let command = if command.is_ok() {
                            *cancel_rx.borrow_and_update()
                        } else {
                            CancelCommand::Shutdown
                        };
                        match command {
                            CancelCommand::Shutdown => return Ok(()),
                            CancelCommand::User => {
                                drain_queued_remote_prompts(&mut prompt_rx);
                                if active_prompt.id.is_some() {
                                    active_prompt.cancelled = true;
                                }
                                clear_queue_pending = true;
                                queue_clear_reason = QueueRestoreReason::Interrupted;
                                abort_pending = true;
                                cancel_event_reported = false;
                            }
                            CancelCommand::Idle => {}
                        }
                    }
                }
            };
            match connection {
                Ok(connection) => {
                    if reconnecting {
                        let has_uncertain_prompt =
                            active_prompt.id.is_some() && !active_prompt.failure_reported;
                        let status = if has_uncertain_prompt {
                            if active_prompt.acknowledged {
                                "Turn state uncertain · active prompt was not resubmitted · Ctrl+C to abort/recover"
                            } else {
                                "Turn state uncertain · prompt delivery is unknown and it was not resubmitted · Ctrl+C to abort/recover"
                            }
                        } else {
                            "Connection restored · replaying missed session events…"
                        };
                        let _ = event_tx.send((
                            tab_id,
                            UiEvent::RemoteReconnected {
                                status: status.to_owned(),
                                active_prompt: has_uncertain_prompt,
                            },
                        ));
                    }
                    connection.into_parts()
                }
                Err(error) => {
                    let protocol_mismatch = is_remote_protocol_version_mismatch(&error);
                    if is_remote_authentication_failure(&error) || protocol_mismatch {
                        let message = format!("{error:#}");
                        let event = if protocol_mismatch {
                            UiEvent::RemoteProtocolMismatch(message)
                        } else {
                            UiEvent::RemoteAuthorizationFailed(message)
                        };
                        let _ = event_tx.send((tab_id, event));
                        loop {
                            let command = cancel_rx.changed().await;
                            let command = if command.is_ok() {
                                *cancel_rx.borrow_and_update()
                            } else {
                                CancelCommand::Shutdown
                            };
                            if command == CancelCommand::Shutdown {
                                return Ok(());
                            }
                        }
                    }
                    reconnecting = true;
                    let status = remote_reconnect_status(
                        &active_prompt,
                        format!(
                            "retrying in {:.1}s · {}",
                            reconnect_delay.as_secs_f32(),
                            sanitize_terminal_text(&format!("{error:#}"))
                        ),
                    );
                    let _ = event_tx.send((tab_id, UiEvent::RemoteReconnecting(status)));
                    reconnect_delay = reconnect_delay.saturating_mul(2).min(MAX_RECONNECT_DELAY);
                    continue;
                }
            }
        };

        match run_remote_session_connection(RemoteConnectionParams {
            tab_id,
            writer,
            reader,
            prompt_rx: &mut prompt_rx,
            setting_rx: &mut setting_rx,
            interaction_rx: &mut interaction_rx,
            cancel_rx: &mut cancel_rx,
            event_tx: &event_tx,
            active_prompt: &mut active_prompt,
            next_command_id: &mut next_command_id,
            interactions_open: &mut interactions_open,
            history_loaded_once: &mut history_loaded_once,
            abort_pending: &mut abort_pending,
            pending_abort_id: &mut pending_abort_id,
            clear_queue_pending: &mut clear_queue_pending,
            pending_queue_clear_id: &mut pending_queue_clear_id,
            queue_clear_reason: &mut queue_clear_reason,
            queue_clear_uncertain: &mut queue_clear_uncertain,
            cancel_event_reported: &mut cancel_event_reported,
            ignored_prompt_settlements: &mut ignored_prompt_settlements,
            pending_settlements: &mut pending_settlements,
            event_cursors: &mut event_cursors,
            pending_settings: &mut pending_settings,
            tracked_queue_inputs: &mut tracked_queue_inputs,
            pending_agent_settings_refreshes: &mut pending_agent_settings_refreshes,
            prompt_commands_refresh: &mut prompt_commands_refresh,
            queue_rx: &mut queue_rx,
            dequeue_rx: &mut dequeue_rx,
            queue_channel_open: &mut queue_channel_open,
            dequeue_channel_open: &mut dequeue_channel_open,
            setting_channel_open: &mut setting_channel_open,
            prompt_id_namespace: &prompt_id_namespace,
        })
        .await
        {
            Ok(()) => return Ok(()),
            Err(error) => {
                reconnecting = true;
                reconnect_delay = INITIAL_RECONNECT_DELAY;
                abort_pending |= pending_abort_id.is_some();
                if pending_queue_clear_id.take().is_some() {
                    queue_clear_uncertain = true;
                    clear_queue_pending = false;
                }
                for (_, request) in pending_settings.drain() {
                    match request {
                        SessionSettingRequest::RefreshAgentSettings { sync_id } => {
                            pending_agent_settings_refreshes.insert(sync_id);
                        }
                        SessionSettingRequest::Name(request) => {
                            let changed = request.name.is_some();
                            let action = if changed { "setting" } else { "reading" };
                            let _ = event_tx.send((tab_id, UiEvent::SessionNameFinished {
                                command: request.command,
                                name: None,
                                error: Some(format!(
                                    "connection was lost while {action} the session name; the current value will be refreshed after reconnect"
                                )),
                                uncertain: true,
                                changed,
                            }));
                        }
                        SessionSettingRequest::SessionInfo(request) => {
                            let _ = event_tx.send((tab_id, UiEvent::SessionInfoFinished {
                                session_name: request.session_name,
                                session_file: None,
                                stats: None,
                                error: Some(
                                    "connection was lost while reading session information; reconnect and request it again"
                                        .to_owned(),
                                ),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::Model(request) => {
                            let _ = event_tx.send((tab_id, UiEvent::ModelSwitchFinished {
                                command: request.command,
                                model_info: None,
                                error: Some(format!(
                                    "connection was lost while setting {}/{}; the session state will be refreshed after reconnect",
                                    request.provider, request.model_id
                                )),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::Thinking(request) => {
                            let _ = event_tx.send((tab_id, UiEvent::ThinkingLevelFinished {
                                command: request.command,
                                selection: None,
                                error: Some(format!(
                                    "connection was lost while setting thinking level to {}; the session state will be refreshed after reconnect",
                                    thinking_selection_label(request.selection)
                                )),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::CycleModel(_) => {
                            let _ = event_tx.send((tab_id, UiEvent::ModelCycleFinished {
                                model_info: None,
                                thinking_level: None,
                                error: Some(
                                    "connection was lost while cycling the model; the session state will be refreshed after reconnect"
                                        .to_owned(),
                                ),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::PromptCommands => {}
                        SessionSettingRequest::Goal(_) => {
                            let _ = event_tx.send((tab_id, UiEvent::GoalChangeFailed {
                                message: "connection was lost while changing the goal; the session state will be refreshed after reconnect"
                                    .to_owned(),
                            }));
                        }
                        SessionSettingRequest::Plan(_) => {
                            let _ = event_tx.send((tab_id, UiEvent::PlanChangeFailed {
                                message: "connection was lost while changing plan mode; the session state will be refreshed after reconnect"
                                    .to_owned(),
                            }));
                        }
                        SessionSettingRequest::CycleThinkingLevel => {
                            let _ = event_tx.send((tab_id, UiEvent::ThinkingCycleFinished {
                                level: None,
                                error: Some(
                                    "connection was lost while cycling the thinking level; the session state will be refreshed after reconnect"
                                        .to_owned(),
                                ),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::Agent(request) => {
                            let _ = event_tx.send((tab_id, UiEvent::AgentSettingFinished {
                                command: request.command,
                                sync_id: request.sync_id,
                                setting: request.setting,
                                enabled: None,
                                error: Some(format!(
                                    "connection was lost while changing {}; the session state will be refreshed after reconnect",
                                    request.setting.label()
                                )),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::Bash { command, .. } => {
                            let _ = event_tx.send((tab_id, UiEvent::BashFinished {
                                command,
                                result: None,
                                error: Some(
                                    "connection was lost while running the command; reconnect and run it again"
                                        .to_owned(),
                                ),
                            }));
                        }
                        SessionSettingRequest::Compact(request) => {
                            let _ = event_tx.send((tab_id, UiEvent::ManualCompactionFinished {
                                command: request.command,
                                result: None,
                                error: Some(
                                    "connection was lost while compacting; reconnect and press Ctrl+C to reconcile the session"
                                        .to_owned(),
                                ),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::QueueInput(request) => {
                            tracked_queue_inputs.push(request.clone());
                            let _ = event_tx.send((tab_id, UiEvent::QueueInputFinished {
                                request,
                                error: Some(
                                    "connection was lost while queueing; the input was not resent"
                                        .to_owned(),
                                ),
                                uncertain: true,
                            }));
                        }
                        SessionSettingRequest::QueueMode { .. } => {
                            let _ = event_tx.send((
                                tab_id,
                                UiEvent::QueueModesInfo {
                                    steering: None,
                                    follow_up: None,
                                    error: Some(
                                        "connection was lost while changing the queue mode"
                                            .to_owned(),
                                    ),
                                    announce: true,
                                },
                            ));
                        }
                        SessionSettingRequest::EntryLabel { target, .. } => {
                            let _ = event_tx.send((tab_id, UiEvent::EntryLabelFinished {
                                target,
                                label: None,
                                label_timestamp: None,
                                error: Some(
                                    "connection was lost while saving the label; reopen the tree and retry"
                                        .to_owned(),
                                ),
                            }));
                        }
                        SessionSettingRequest::NavigateTree { .. } => {
                            let _ = event_tx.send((tab_id, UiEvent::TreeNavigationFinished {
                                editor_text: None,
                                error: Some(
                                    "connection was lost while navigating the session tree; reconnect and retry"
                                        .to_owned(),
                                ),
                            }));
                        }
                        SessionSettingRequest::LoadTree => {
                            let _ = event_tx.send((tab_id, UiEvent::RemoteTreeLoaded {
                                tree: Vec::new(),
                                leaf_id: None,
                                error: Some(
                                    "connection was lost while loading the session tree; retry after reconnect"
                                        .to_owned(),
                                ),
                            }));
                        }
                        SessionSettingRequest::ReloadContext => {
                            let _ = event_tx.send((tab_id, UiEvent::ContextReloadFinished {
                                changed: false,
                                error: Some(
                                    "connection was lost while reloading context/instruction files"
                                        .to_owned(),
                                ),
                            }));
                        }
                        SessionSettingRequest::ReloadResources { .. }
                        | SessionSettingRequest::PromptCommandsRefresh
                        | SessionSettingRequest::ScopedModels(_) => {}
                    }
                }
                let status = remote_reconnect_status(
                    &active_prompt,
                    format!(
                        "retrying in {:.1}s · {}",
                        reconnect_delay.as_secs_f32(),
                        sanitize_terminal_text(&format!("{error:#}"))
                    ),
                );
                let _ = event_tx.send((tab_id, UiEvent::RemoteReconnecting(status)));
            }
        }
    }
}

fn remote_reconnect_status(active_prompt: &ActiveRemotePrompt, retry: String) -> String {
    if active_prompt.id.is_some() && !active_prompt.failure_reported {
        let delivery = if active_prompt.acknowledged {
            "active prompt will not be resubmitted"
        } else {
            "prompt delivery is uncertain; it will not be resubmitted"
        };
        format!("Connection lost · {delivery} · {retry}")
    } else {
        format!("Connection lost · reconnecting · {retry}")
    }
}

fn is_remote_authentication_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<tokio_tungstenite::tungstenite::Error>()
            .is_some_and(|error| match error {
                tokio_tungstenite::tungstenite::Error::Http(response) => {
                    matches!(response.status().as_u16(), 401 | 403)
                }
                _ => false,
            })
    })
}

fn is_remote_protocol_version_mismatch(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .to_string()
            .contains("Vanora protocol version mismatch")
    })
}

fn drain_queued_remote_prompts(prompt_rx: &mut mpsc::UnboundedReceiver<TuiPrompt>) {
    while prompt_rx.try_recv().is_ok() {}
}

fn rpc_image_values(images: &[RawImageContent]) -> Vec<Value> {
    images.iter().map(RawImageContent::to_rpc_value).collect()
}

fn remote_record_size_error(record: &RpcInputRecord) -> Option<String> {
    let size = match serialized_record_size(record) {
        Ok(size) => size,
        Err(error) => {
            return Some(format!(
                "Could not measure remote request size: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            ));
        }
    };
    if size > MAX_WEBSOCKET_MESSAGE_BYTES {
        Some(format!(
            "Remote request is {size} bytes; the WebSocket limit is {MAX_WEBSOCKET_MESSAGE_BYTES} bytes. Shorten the prompt or remove attachments."
        ))
    } else {
        None
    }
}

fn remote_prompt_size_error(message: &str, images: &[RawImageContent]) -> Option<String> {
    if message.len() > MAX_WEBSOCKET_MESSAGE_BYTES {
        return Some(format!(
            "Remote prompt exceeds the {} MiB WebSocket request limit; shorten the prompt or remove attachments.",
            MAX_WEBSOCKET_MESSAGE_BYTES / (1024 * 1024)
        ));
    }
    let record = RpcInputRecord::Command(RpcCommand::Prompt {
        id: Some("x".repeat(MAX_TUI_RPC_CORRELATION_ID_BYTES)),
        message: message.to_owned(),
        images: rpc_image_values(images),
        streaming_behavior: None,
    });
    remote_record_size_error(&record)
}

async fn request_remote_session_stats(
    tab_id: usize,
    writer: &mut RemoteSessionWriter,
    next_command_id: &mut u64,
    latest_stats_id: &mut Option<String>,
) -> Result<()> {
    let id = format!("t{tab_id}-stats-{}", *next_command_id);
    *next_command_id += 1;
    *latest_stats_id = Some(id.clone());
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetSessionStats {
            id: Some(id),
        }))
        .await?;
    Ok(())
}

async fn send_remote_queue_input(
    tab_id: usize,
    writer: &mut RemoteSessionWriter,
    next_command_id: &mut u64,
    pending_settings: &mut HashMap<String, SessionSettingRequest>,
    request: QueuedInputRequest,
) -> Result<()> {
    let id = format!("t{tab_id}-queue-{}", *next_command_id);
    *next_command_id += 1;
    let images = rpc_image_values(&request.images);
    let command = match request.mode {
        QueueInputMode::Steer => RpcCommand::Steer {
            id: Some(id.clone()),
            message: request.message.clone(),
            images,
        },
        QueueInputMode::FollowUp => RpcCommand::FollowUp {
            id: Some(id.clone()),
            message: request.message.clone(),
            images,
        },
    };
    pending_settings.insert(id, SessionSettingRequest::QueueInput(request));
    writer.send_record(RpcInputRecord::Command(command)).await?;
    Ok(())
}

async fn request_agent_settings_refresh(
    tab_id: usize,
    writer: &mut RemoteSessionWriter,
    next_command_id: &mut u64,
    sync_id: u64,
    pending_refreshes: &mut HashSet<u64>,
    refresh_state_ids: &mut HashMap<String, u64>,
) -> Result<()> {
    pending_refreshes.insert(sync_id);
    if refresh_state_ids
        .values()
        .any(|pending_sync_id| *pending_sync_id == sync_id)
    {
        return Ok(());
    }
    let id = format!("t{tab_id}-settings-refresh-{}", *next_command_id);
    *next_command_id += 1;
    refresh_state_ids.insert(id.clone(), sync_id);
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some(id),
        }))
        .await?;
    Ok(())
}

struct RemoteConnectionParams<'a> {
    tab_id: usize,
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

async fn run_remote_session_connection(params: RemoteConnectionParams<'_>) -> Result<()> {
    let RemoteConnectionParams {
        tab_id,
        mut writer,
        mut reader,
        prompt_rx,
        setting_rx,
        interaction_rx,
        cancel_rx,
        event_tx,
        active_prompt,
        next_command_id,
        interactions_open,
        history_loaded_once,
        abort_pending,
        pending_abort_id,
        clear_queue_pending,
        pending_queue_clear_id,
        queue_clear_reason,
        queue_clear_uncertain,
        cancel_event_reported,
        ignored_prompt_settlements,
        pending_settlements,
        event_cursors,
        pending_settings,
        tracked_queue_inputs,
        pending_agent_settings_refreshes,
        prompt_commands_refresh,
        queue_rx,
        dequeue_rx,
        queue_channel_open,
        dequeue_channel_open,
        setting_channel_open,
        prompt_id_namespace,
    } = params;
    let mut reconciling_after_reconnect = *history_loaded_once;
    let mut reconnect_prompt_id = reconciling_after_reconnect
        .then(|| active_prompt.id.clone())
        .flatten();
    let history_id = format!("t{tab_id}-history");
    let mut recovery_history_id: Option<String> = None;
    let mut recovery_prompt_id: Option<String> = None;
    let mut resync_history_id: Option<String> = None;
    let mut resync_state_id: Option<String> = None;
    let mut resync_in_progress = false;
    let mut latest_stats_id: Option<String> = None;
    let mut refresh_state_ids = HashMap::<String, u64>::new();
    if *clear_queue_pending {
        *queue_clear_reason = QueueRestoreReason::Interrupted;
        while let Ok(request) = queue_rx.try_recv() {
            send_remote_queue_input(
                tab_id,
                &mut writer,
                next_command_id,
                pending_settings,
                request,
            )
            .await?;
        }
        let id = format!("t{tab_id}-clear-{}", *next_command_id);
        *next_command_id += 1;
        *pending_queue_clear_id = Some(id.clone());
        *clear_queue_pending = false;
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::ClearQueue {
                id: Some(id.clone()),
            }))
            .await?;
    }
    if *abort_pending {
        if pending_abort_id.is_none() {
            *pending_abort_id = Some(format!("t{tab_id}-{}", *next_command_id));
            *next_command_id += 1;
        }
        let id = pending_abort_id
            .clone()
            .expect("abort ID is assigned before sending the command");
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::Abort { id: Some(id) }))
            .await?;
        *abort_pending = false;
    }
    if !reconciling_after_reconnect {
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
                id: Some(history_id.clone()),
            }))
            .await?;
    }
    let initial_state_id = format!("t{tab_id}-{}", *next_command_id);
    *next_command_id += 1;
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some(initial_state_id),
        }))
        .await?;
    for sync_id in pending_agent_settings_refreshes
        .iter()
        .copied()
        .collect::<Vec<_>>()
    {
        request_agent_settings_refresh(
            tab_id,
            &mut writer,
            next_command_id,
            sync_id,
            pending_agent_settings_refreshes,
            &mut refresh_state_ids,
        )
        .await?;
    }
    request_remote_session_stats(tab_id, &mut writer, next_command_id, &mut latest_stats_id)
        .await?;
    let mut history_loaded = false;

    loop {
        tokio::select! {
            command = cancel_rx.changed() => {
                let command = if command.is_ok() {
                    *cancel_rx.borrow_and_update()
                } else {
                    CancelCommand::Shutdown
                };
                match command {
                    CancelCommand::User => {
                        drain_queued_remote_prompts(prompt_rx);
                        if active_prompt.id.is_some() {
                            active_prompt.cancelled = true;
                        }
                        *cancel_event_reported = false;
                        while let Ok(request) = queue_rx.try_recv() {
                            send_remote_queue_input(
                                tab_id,
                                &mut writer,
                                next_command_id,
                                pending_settings,
                                request,
                            )
                            .await?;
                        }
                        let clear_id = format!("t{tab_id}-clear-{}", *next_command_id);
                        *next_command_id += 1;
                        *queue_clear_reason = QueueRestoreReason::Interrupted;
                        *pending_queue_clear_id = Some(clear_id.clone());
                        writer
                            .send_record(RpcInputRecord::Command(RpcCommand::ClearQueue {
                                id: Some(clear_id.clone()),
                            }))
                            .await?;
                        *clear_queue_pending = false;
                        *abort_pending = true;
                        if pending_abort_id.is_none() {
                            *pending_abort_id = Some(format!("t{tab_id}-{}", *next_command_id));
                            *next_command_id += 1;
                        }
                        let id = pending_abort_id
                            .clone()
                            .expect("abort ID is assigned before sending the command");
                        writer.send_record(RpcInputRecord::Command(RpcCommand::Abort {
                            id: Some(id),
                        })).await?;
                        *abort_pending = false;
                    }
                    CancelCommand::Shutdown => {
                        let _ = writer.close().await;
                        return Ok(());
                    }
                    CancelCommand::Idle => {}
                }
            }
            prompt = prompt_rx.recv(), if history_loaded => {
                let Some(prompt) = prompt else {
                    let _ = writer.close().await;
                    return Ok(());
                };
                let id = format!(
                    "{prompt_id_namespace}-t{tab_id}-{}",
                    *next_command_id
                );
                *next_command_id += 1;
                pending_settlements.clear();
                active_prompt.begin(id.clone());
                let images = rpc_image_values(&prompt.images);
                writer.send_record(RpcInputRecord::Command(RpcCommand::Prompt {
                    id: Some(id),
                    message: prompt.text,
                    images,
                    streaming_behavior: None,
                })).await?;
            }
            setting = setting_rx.recv(), if *setting_channel_open && history_loaded => {
                if let Some(setting) = setting {
                    let id = format!("t{tab_id}-set-{}", *next_command_id);
                    *next_command_id += 1;
                    match setting {
                        SessionSettingRequest::RefreshAgentSettings { sync_id } => {
                            request_agent_settings_refresh(
                                tab_id,
                                &mut writer,
                                next_command_id,
                                sync_id,
                                pending_agent_settings_refreshes,
                                &mut refresh_state_ids,
                            )
                            .await?;
                        }
                        SessionSettingRequest::Name(request) => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::Name(request.clone()));
                            let command = match request.name {
                                Some(name) => RpcCommand::SetSessionName {
                                    id: Some(id),
                                    name,
                                },
                                None => RpcCommand::GetState { id: Some(id) },
                            };
                            writer
                                .send_record(RpcInputRecord::Command(command))
                                .await?;
                        }
                        SessionSettingRequest::EntryLabel { target, .. } => {
                            let _ = event_tx.send((tab_id, UiEvent::EntryLabelFinished {
                                target,
                                label: None,
                                label_timestamp: None,
                                error: Some(
                                    "Label editing is not supported for remote sessions".to_owned(),
                                ),
                            }));
                        }
                        SessionSettingRequest::NavigateTree { .. } => {
                            let _ = event_tx.send((tab_id, UiEvent::TreeNavigationFinished {
                                editor_text: None,
                                error: Some(
                                    "Tree navigation with summary is local-only".to_owned(),
                                ),
                            }));
                        }
                        SessionSettingRequest::LoadTree => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::LoadTree);
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::GetTree {
                                    id: Some(id),
                                }))
                                .await?;
                        }
                        SessionSettingRequest::ReloadContext => {
                            let _ = event_tx.send((tab_id, UiEvent::QueueModesInfo {
                                steering: None,
                                follow_up: None,
                                error: Some(
                                    "local context reload is not available for remote tabs".to_owned(),
                                ),
                                announce: true,
                            }));
                        }
                        SessionSettingRequest::SessionInfo(request) => {
                            pending_settings.insert(
                                id.clone(),
                                SessionSettingRequest::SessionInfo(request.clone()),
                            );
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::GetSessionStats {
                                    id: Some(id),
                                }))
                                .await?;
                        }
                        SessionSettingRequest::Model(request) => {
                            pending_settings.insert(id.clone(), SessionSettingRequest::Model(request.clone()));
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::SetModel {
                                    id: Some(id),
                                    provider: request.provider,
                                    model_id: request.model_id,
                                }))
                                .await?;
                        }
                        SessionSettingRequest::Agent(request) => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::Agent(request.clone()));
                            let command = match request.setting {
                                AutoAgentSetting::Compaction => RpcCommand::SetAutoCompaction {
                                    id: Some(id),
                                    enabled: request.enabled,
                                },
                                AutoAgentSetting::Retry => RpcCommand::SetAutoRetry {
                                    id: Some(id),
                                    enabled: request.enabled,
                                },
                            };
                            writer
                                .send_record(RpcInputRecord::Command(command))
                                .await?;
                        }
                        SessionSettingRequest::Thinking(request) => {
                            let level = rpc_thinking_level(request.selection)
                                .context("TUI cannot set an unspecified thinking level")?;
                            pending_settings.insert(id.clone(), SessionSettingRequest::Thinking(request));
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::SetThinkingLevel {
                                    id: Some(id),
                                    level,
                                }))
                                .await?;
                        }
                        SessionSettingRequest::CycleModel(direction) => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::CycleModel(direction));
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::CycleModel {
                                    id: Some(id),
                                    direction: match direction {
                                        ModelCycleDirection::Forward => {
                                            RpcCycleDirection::Forward
                                        }
                                        ModelCycleDirection::Backward => {
                                            RpcCycleDirection::Backward
                                        }
                                    },
                                }))
                                .await?;
                        }
                        SessionSettingRequest::PromptCommands => {
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::GetCommands {
                                    id: Some(id),
                                }))
                                .await?;
                        }
                        SessionSettingRequest::PromptCommandsRefresh => {
                            *prompt_commands_refresh = true;
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::GetCommands {
                                    id: Some(id),
                                }))
                                .await?;
                        }
                        SessionSettingRequest::Goal(input) => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::Goal(input.clone()));
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::SetGoal {
                                    id: Some(id),
                                    input,
                                }))
                                .await?;
                        }
                        SessionSettingRequest::Plan(input) => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::Plan(input.clone()));
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::SetPlan {
                                    id: Some(id),
                                    input,
                                }))
                                .await?;
                        }
                        SessionSettingRequest::QueueMode { mode, value } => {
                            pending_settings.insert(
                                id.clone(),
                                SessionSettingRequest::QueueMode { mode, value },
                            );
                            let command = match mode {
                                QueueInputMode::Steer => RpcCommand::SetSteeringMode {
                                    id: Some(id),
                                    mode: rpc_queue_mode(value),
                                },
                                QueueInputMode::FollowUp => RpcCommand::SetFollowUpMode {
                                    id: Some(id),
                                    mode: rpc_queue_mode(value),
                                },
                            };
                            writer
                                .send_record(RpcInputRecord::Command(command))
                                .await?;
                        }
                        SessionSettingRequest::ReloadResources { .. } => {
                            let _ = event_tx.send((tab_id, UiEvent::QueueModesInfo {
                                steering: None,
                                follow_up: None,
                                error: Some(
                                    "local resource reload is not available for remote tabs".to_owned(),
                                ),
                                announce: true,
                            }));
                        }
                        SessionSettingRequest::ScopedModels(_) => {}
                        SessionSettingRequest::CycleThinkingLevel => {
                            pending_settings
                                .insert(id.clone(), SessionSettingRequest::CycleThinkingLevel);
                            writer
                                .send_record(RpcInputRecord::Command(
                                    RpcCommand::CycleThinkingLevel { id: Some(id) },
                                ))
                                .await?;
                        }
                        SessionSettingRequest::Bash { command, .. } => {
                            let _ = event_tx.send((tab_id, UiEvent::BashFinished {
                                command,
                                result: None,
                                error: Some("Bash mode is available for local tabs".to_owned()),
                            }));
                        }
                        SessionSettingRequest::Compact(request) => {
                            pending_settings.insert(
                                id.clone(),
                                SessionSettingRequest::Compact(request.clone()),
                            );
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::Compact {
                                    id: Some(id),
                                    custom_instructions: request.custom_instructions,
                                }))
                                .await?;
                        }
                        SessionSettingRequest::QueueInput(request) => {
                            let images = rpc_image_values(&request.images);
                            pending_settings.insert(
                                id.clone(),
                                SessionSettingRequest::QueueInput(request.clone()),
                            );
                            let command = match request.mode {
                                QueueInputMode::Steer => RpcCommand::Steer {
                                    id: Some(id),
                                    message: request.message,
                                    images,
                                },
                                QueueInputMode::FollowUp => RpcCommand::FollowUp {
                                    id: Some(id),
                                    message: request.message,
                                    images,
                                },
                            };
                            writer
                                .send_record(RpcInputRecord::Command(command))
                                .await?;
                        }
                    }
                } else {
                    *setting_channel_open = false;
                }
            }
            request = queue_rx.recv(), if *queue_channel_open && history_loaded => {
                if let Some(request) = request {
                    send_remote_queue_input(
                        tab_id,
                        &mut writer,
                        next_command_id,
                        pending_settings,
                        request,
                    )
                    .await?;
                } else {
                    *queue_channel_open = false;
                }
            }
            request = dequeue_rx.recv(), if *dequeue_channel_open => {
                if request.is_some() {
                    if pending_queue_clear_id.is_none() {
                        let id = format!("t{tab_id}-clear-{}", *next_command_id);
                        *next_command_id += 1;
                        *queue_clear_reason = QueueRestoreReason::Dequeue;
                        *pending_queue_clear_id = Some(id.clone());
                        writer
                            .send_record(RpcInputRecord::Command(RpcCommand::ClearQueue {
                                id: Some(id),
                            }))
                            .await?;
                    }
                } else {
                    *dequeue_channel_open = false;
                }
            }
            response = interaction_rx.recv(), if *interactions_open => {
                match response {
                    Some(response) => writer.send_record(RpcInputRecord::InteractionResponse(
                        InteractionResponseMessage {
                            message_type: InteractionResponseType::Response,
                            id: response.id,
                            response: response.response,
                        },
                    )).await?,
                    None => *interactions_open = false,
                }
            }
            record = reader.receive_record() => {
                let record = record
                    .context("remote server sent an invalid or unsupported protocol record")?;
                let Some(record) = record else {
                    bail!("remote session WebSocket closed");
                };
                let record = match record {
                    RpcOutputRecord::SessionEvent(envelope) => {
                        let previous = event_cursors.get(&envelope.session_id).copied();
                        let control_type = envelope
                            .event
                            .get("type")
                            .and_then(serde_json::Value::as_str);
                        let server_resync = control_type == Some("server_resync_required");
                        if control_type == Some("server_event_stream_ready") {
                            let cursor_regressed =
                                previous.is_some_and(|cursor| envelope.cursor < cursor);
                            event_cursors.insert(envelope.session_id, envelope.cursor);
                            if cursor_regressed {
                                RpcOutputRecord::Event(json!({
                                    "type": "server_resync_required"
                                }))
                            } else {
                                if reconciling_after_reconnect {
                                    history_loaded = true;
                                }
                                continue;
                            }
                        } else {
                        let cursor_reset = server_resync
                            && previous.is_some_and(|cursor| envelope.cursor < cursor);
                        if previous.is_some_and(|cursor| envelope.cursor <= cursor)
                            && !cursor_reset
                        {
                            continue;
                        }
                        let cursor_gap = previous.is_some_and(|cursor| {
                            envelope.cursor > cursor.saturating_add(1)
                        });
                        event_cursors.insert(envelope.session_id, envelope.cursor);
                        if (cursor_gap || cursor_reset) && !server_resync {
                            RpcOutputRecord::Event(json!({ "type": "server_resync_required" }))
                        } else {
                            RpcOutputRecord::Event(envelope.event)
                        }
                        }
                    }
                    record => record,
                };
                if matches!(
                    &record,
                    RpcOutputRecord::Event(event)
                        if event.get("type").and_then(serde_json::Value::as_str)
                            == Some("server_resync_required")
                ) {
                    if !resync_in_progress {
                        history_loaded = false;
                        let history_id = format!("t{tab_id}-resync-history-{}", *next_command_id);
                        *next_command_id += 1;
                        let state_id = format!("t{tab_id}-resync-state-{}", *next_command_id);
                        *next_command_id += 1;
                        writer
                            .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
                                id: Some(history_id.clone()),
                            }))
                            .await?;
                        writer
                            .send_record(RpcInputRecord::Command(RpcCommand::GetState {
                                id: Some(state_id.clone()),
                            }))
                            .await?;
                        request_remote_session_stats(
                            tab_id,
                            &mut writer,
                            next_command_id,
                            &mut latest_stats_id,
                        )
                        .await?;
                        resync_history_id = Some(history_id);
                        resync_state_id = Some(state_id);
                        resync_in_progress = true;
                        reconciling_after_reconnect = true;
                        reconnect_prompt_id = active_prompt
                            .id
                            .as_ref()
                            .filter(|_| !active_prompt.failure_reported)
                            .cloned();
                    }
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteEventsResyncing {
                                active_prompt: active_prompt.id.is_some()
                                    && !active_prompt.failure_reported,
                            },
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    continue;
                }
                match record {
                    RpcOutputRecord::Response(response)
                        if response.command == "get_messages"
                            && (response.id.as_deref() == Some(history_id.as_str())
                                || recovery_history_id.as_deref().is_some_and(|id| {
                                    response.id.as_deref() == Some(id)
                                })
                                || resync_history_id.as_deref().is_some_and(|id| {
                                    response.id.as_deref() == Some(id)
                                })) =>
                    {
                        let is_resync_history = resync_history_id
                            .as_deref()
                            .is_some_and(|id| response.id.as_deref() == Some(id));
                        let is_recovery_history = recovery_history_id
                            .as_deref()
                            .is_some_and(|id| response.id.as_deref() == Some(id));
                        if is_resync_history {
                            resync_history_id = None;
                        }
                        if is_recovery_history {
                            recovery_history_id = None;
                        }
                        if resync_history_id.is_none() && resync_state_id.is_none() {
                            resync_in_progress = false;
                        }
                        let history = if response.success {
                            response
                                .data
                                .as_ref()
                                .and_then(|data| data.get("messages"))
                                .and_then(serde_json::Value::as_array)
                                .map(|messages| {
                                    (
                                        remote_transcript_from_messages(messages),
                                        last_assistant_text_from_entries(messages),
                                    )
                                })
                                .ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "server returned an unsupported get_messages response"
                                    )
                                })
                        } else {
                            Err(anyhow::anyhow!(
                                "server could not load session history: {}",
                                response.error.unwrap_or_else(|| "unknown error".into())
                            ))
                        };
                        let recovery_history_succeeded = history.is_ok();
                        let (history_event, last_assistant_text) = match history {
                            Ok((history, last_assistant_text)) if *history_loaded_once => (
                                UiEvent::RemoteHistoryReloaded(history),
                                last_assistant_text,
                            ),
                            Ok((history, last_assistant_text)) => (
                                UiEvent::RemoteHistoryLoaded(history),
                                last_assistant_text,
                            ),
                            Err(error) => (
                                UiEvent::RemoteHistoryFailed(format!("{error:#}")),
                                None,
                            ),
                        };
                        event_tx
                            .send((tab_id, history_event))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        if let Some(last_assistant_text) = last_assistant_text {
                            event_tx
                                .send((tab_id, UiEvent::LastAssistantText(last_assistant_text)))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        request_remote_session_stats(
                            tab_id,
                            &mut writer,
                            next_command_id,
                            &mut latest_stats_id,
                        )
                        .await?;
                        history_loaded = true;
                        *history_loaded_once = true;
                        if is_recovery_history
                            && recovery_history_succeeded
                            && recovery_prompt_id
                                .as_deref()
                                .is_some_and(|id| active_prompt.id.as_deref() == Some(id))
                            && pending_abort_id.is_none()
                            && !*abort_pending
                        {
                            active_prompt.clear();
                            recovery_prompt_id = None;
                            event_tx
                                .send((tab_id, UiEvent::RemotePromptRecovered))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response) if response.command == "get_commands" => {
                        if response.success {
                            let items = response
                                .data
                                .as_ref()
                                .map(prompt_resource_commands_from_rpc_metadata)
                                .unwrap_or_default();
                            let reload = *prompt_commands_refresh;
                            event_tx
                                .send((tab_id, UiEvent::PromptCommandsLoaded { items, reload }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        } else if *prompt_commands_refresh {
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::CommandRefreshFailed(format!(
                                        "could not refresh remote commands: {}",
                                        response
                                            .error
                                            .unwrap_or_else(|| "unknown error".to_owned())
                                    )),
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        *prompt_commands_refresh = false;
                    }
                    RpcOutputRecord::Response(response) if response.command == "get_state" => {
                        let name_request = response.id.as_deref().and_then(|id| {
                            if matches!(
                                pending_settings.get(id),
                                Some(SessionSettingRequest::Name(_))
                            ) {
                                match pending_settings.remove(id) {
                                    Some(SessionSettingRequest::Name(request)) => Some(request),
                                    _ => None,
                                }
                            } else {
                                None
                            }
                        });
                        let refresh_sync_id = response
                            .id
                            .as_deref()
                            .and_then(|id| refresh_state_ids.get(id).copied());
                        if !response.success
                            && let Some(id) = response.id.as_deref()
                        {
                            refresh_state_ids.remove(id);
                            if let Some(sync_id) = refresh_sync_id {
                                event_tx
                                    .send((
                                        tab_id,
                                        UiEvent::AgentSettingsRefreshFailed { sync_id },
                                    ))
                                    .map_err(|_| {
                                        anyhow::anyhow!("TUI event receiver closed")
                                    })?;
                            }
                        }
                        let is_resync_state = resync_state_id
                            .as_deref()
                            .is_some_and(|id| response.id.as_deref() == Some(id));
                        if is_resync_state {
                            resync_state_id = None;
                        }
                        if resync_history_id.is_none() && resync_state_id.is_none() {
                            resync_in_progress = false;
                        }
                        if response.success {
                            let data = response.data.as_ref().context(
                                "server returned get_state without session state",
                            )?;
                            if data
                                .get("pendingMessageCount")
                                .and_then(serde_json::Value::as_u64)
                                == Some(0)
                            {
                                tracked_queue_inputs.clear();
                            }
                            let queued_texts = |key: &str| {
                                data.get(key)
                                    .and_then(serde_json::Value::as_array)
                                    .map(|items| {
                                        items
                                            .iter()
                                            .filter_map(serde_json::Value::as_str)
                                            .map(str::to_owned)
                                            .collect::<Vec<_>>()
                                    })
                                    .unwrap_or_default()
                            };
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::RemoteQueueTexts {
                                        steering: queued_texts("pendingSteering"),
                                        follow_up: queued_texts("pendingFollowUp"),
                                    },
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            let session_name = data
                                .get("sessionName")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned);
                            event_tx
                                .send((tab_id, UiEvent::SessionNameInfo(session_name.clone())))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            if let Some(request) = name_request {
                                event_tx
                                    .send((tab_id, UiEvent::SessionNameFinished {
                                        command: request.command,
                                        name: session_name,
                                        error: None,
                                        uncertain: false,
                                        changed: false,
                                    }))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                            if let Some(model_info) = data.get("model").cloned() {
                                event_tx
                                    .send((tab_id, UiEvent::ModelInfo(model_info)))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                            let thinking_level = match data.get("thinkingLevel") {
                                None | Some(serde_json::Value::Null) => None,
                                Some(level) => Some(
                                    serde_json::from_value::<RpcThinkingLevel>(level.clone())
                                        .context("decode remote session thinking level")?,
                                ),
                            };
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::ThinkingInfo(rpc_thinking_selection(thinking_level)),
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            let auto_compaction_enabled = data
                                .get("autoCompactionEnabled")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(true);
                            let auto_retry_enabled = data
                                .get("autoRetryEnabled")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(true);
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::AgentSettingsInfo {
                                        auto_compaction_enabled,
                                        auto_retry_enabled,
                                        refresh_sync_id: if response.success {
                                            refresh_sync_id
                                        } else {
                                            None
                                        },
                                    },
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            let steering = data
                                .get("steeringMode")
                                .filter(|value| !value.is_null())
                                .cloned()
                                .map(|value| {
                                    serde_json::from_value::<RpcQueueMode>(value)
                                        .map(queue_mode_from_rpc)
                                })
                                .transpose()
                                .context("decode remote steering mode")?;
                            let follow_up = data
                                .get("followUpMode")
                                .filter(|value| !value.is_null())
                                .cloned()
                                .map(|value| {
                                    serde_json::from_value::<RpcQueueMode>(value)
                                        .map(queue_mode_from_rpc)
                                })
                                .transpose()
                                .context("decode remote follow-up mode")?;
                            if steering.is_some() || follow_up.is_some() {
                                event_tx
                                    .send((tab_id, UiEvent::QueueModesInfo {
                                        steering,
                                        follow_up,
                                        error: None,
                                        announce: false,
                                    }))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                            if let (Some(sync_id), Some(id)) =
                                (refresh_sync_id, response.id.as_deref())
                            {
                                pending_agent_settings_refreshes.remove(&sync_id);
                                refresh_state_ids.remove(id);
                            }
                            let goal = serde_json::from_value(
                                data.get("goal")
                                    .cloned()
                                    .unwrap_or_else(|| serde_json::Value::Object(Default::default())),
                            )
                            .context("decode remote session goal state")?;
                            let todos = serde_json::from_value(
                                data.get("todos")
                                    .cloned()
                                    .unwrap_or_else(|| serde_json::Value::Object(Default::default())),
                            )
                            .context("decode remote session TODO state")?;
                            let plan_active = data
                                .get("plan")
                                .and_then(|plan| plan.get("active"))
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            event_tx
                                .send((tab_id, UiEvent::AgentState {
                                    goal,
                                    todos,
                                    plan_active,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            if reconciling_after_reconnect
                                && reconnect_prompt_id
                                    .as_deref()
                                    .is_some_and(|id| active_prompt.id.as_deref() == Some(id))
                                && recovery_history_id.is_none()
                                && pending_abort_id.is_none()
                                && !*abort_pending
                                && data.get("isBusy").and_then(serde_json::Value::as_bool)
                                    == Some(false)
                            {
                                let id = format!("t{tab_id}-recovery-history-{}", *next_command_id);
                                *next_command_id += 1;
                                recovery_history_id = Some(id.clone());
                                recovery_prompt_id = reconnect_prompt_id.clone();
                                writer
                                    .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
                                        id: Some(id),
                                    }))
                                    .await?;
                            }
                        } else {
                            let error = response
                                .error
                                .unwrap_or_else(|| "unknown error".into());
                            if let Some(request) = name_request {
                                event_tx
                                    .send((tab_id, UiEvent::SessionNameFinished {
                                        command: request.command,
                                        name: None,
                                        error: Some(error),
                                        uncertain: false,
                                        changed: false,
                                    }))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            } else {
                                event_tx
                                    .send((
                                        tab_id,
                                        UiEvent::RemoteProtocolError(format!(
                                            "server could not load session state: {error}"
                                        )),
                                    ))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            }
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if matches!(
                            response.command.as_str(),
                            "set_steering_mode" | "set_follow_up_mode"
                        ) =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::QueueMode { mode, value }) =
                                pending_settings.remove(id)
                        {
                            let expected = match mode {
                                QueueInputMode::Steer => "set_steering_mode",
                                QueueInputMode::FollowUp => "set_follow_up_mode",
                            };
                            let (steering, follow_up, error) = if response.command != expected {
                                (
                                    None,
                                    None,
                                    Some(format!(
                                        "server replied to {expected} with {}",
                                        response.command
                                    )),
                                )
                            } else if !response.success {
                                (
                                    None,
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote queue mode error".to_owned()
                                    })),
                                )
                            } else {
                                match mode {
                                    QueueInputMode::Steer => (Some(value), None, None),
                                    QueueInputMode::FollowUp => (None, Some(value), None),
                                }
                            };
                            event_tx
                                .send((tab_id, UiEvent::QueueModesInfo {
                                    steering,
                                    follow_up,
                                    error,
                                    announce: true,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "set_session_name" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Name(request)) =
                                pending_settings.remove(id)
                        {
                            let name = if response.success {
                                request.name.clone()
                            } else {
                                None
                            };
                            let error = (!response.success).then(|| {
                                response
                                    .error
                                    .unwrap_or_else(|| "unknown remote session name error".into())
                            });
                            event_tx
                                .send((tab_id, UiEvent::SessionNameFinished {
                                    command: request.command,
                                    name,
                                    error,
                                    uncertain: false,
                                    changed: true,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "set_goal" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Goal(_)) =
                                pending_settings.remove(id)
                        {
                            let event = if response.success {
                                let data = response
                                    .data
                                    .unwrap_or_else(|| json!({}));
                                match serde_json::from_value::<GoalState>(
                                    data.get("goal").cloned().unwrap_or_else(|| json!({})),
                                ) {
                                    Ok(goal) => UiEvent::GoalChanged {
                                        goal,
                                        message: data
                                            .get("message")
                                            .and_then(serde_json::Value::as_str)
                                            .unwrap_or("Goal updated")
                                            .to_owned(),
                                    },
                                    Err(error) => UiEvent::GoalChangeFailed {
                                        message: format!(
                                            "could not decode the updated goal state: {error}"
                                        ),
                                    },
                                }
                            } else {
                                UiEvent::GoalChangeFailed {
                                    message: response
                                        .error
                                        .unwrap_or_else(|| "unknown goal error".to_owned()),
                                }
                            };
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "set_plan" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Plan(_)) =
                                pending_settings.remove(id)
                        {
                            let event = if response.success {
                                let active = response
                                    .data
                                    .as_ref()
                                    .and_then(|data| data.get("active"))
                                    .and_then(serde_json::Value::as_bool)
                                    .unwrap_or(false);
                                UiEvent::PlanChanged {
                                    active,
                                    message: if active {
                                        "Plan mode on · read-only research".to_owned()
                                    } else {
                                        "Plan mode off".to_owned()
                                    },
                                }
                            } else {
                                UiEvent::PlanChangeFailed {
                                    message: response
                                        .error
                                        .unwrap_or_else(|| "unknown plan error".to_owned()),
                                }
                            };
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "set_model" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Model(request)) =
                                pending_settings.remove(id)
                        {
                            let (model_info, error) = if response.success {
                                match response.data {
                                    Some(model_info) => (Some(model_info), None),
                                    None => (
                                        None,
                                        Some("server returned no selected model".to_owned()),
                                    ),
                                }
                            } else {
                                (
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote model selection error".to_owned()
                                    })),
                                )
                            };
                            event_tx
                                .send((tab_id, UiEvent::ModelSwitchFinished {
                                    command: request.command,
                                    model_info,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "set_thinking_level" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Thinking(request)) =
                                pending_settings.remove(id)
                        {
                            let (selection, error) = if response.success {
                                (Some(request.selection), None)
                            } else {
                                (
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote thinking level error".to_owned()
                                    })),
                                )
                            };
                            event_tx
                                .send((tab_id, UiEvent::ThinkingLevelFinished {
                                    command: request.command,
                                    selection,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "cycle_model" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::CycleModel(_)) =
                                pending_settings.remove(id)
                        {
                            let (model_info, thinking_level, error) = if response.success {
                                match response.data {
                                    Some(data) => match data.get("model").cloned() {
                                        Some(model) => (
                                            Some(model),
                                            data.get("thinkingLevel")
                                                .and_then(serde_json::Value::as_str)
                                                .map(str::to_owned),
                                            None,
                                        ),
                                        None => (
                                            None,
                                            None,
                                            Some("server returned no cycled model".to_owned()),
                                        ),
                                    },
                                    None => (None, None, None),
                                }
                            } else {
                                (
                                    None,
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote model cycle error".to_owned()
                                    })),
                                )
                            };
                            event_tx
                                .send((tab_id, UiEvent::ModelCycleFinished {
                                    model_info,
                                    thinking_level,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "cycle_thinking_level" =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::CycleThinkingLevel) =
                                pending_settings.remove(id)
                        {
                            let (level, error) = if response.success {
                                match response.data {
                                    Some(data) => match data
                                        .get("level")
                                        .and_then(serde_json::Value::as_str)
                                        .map(str::to_owned)
                                    {
                                        Some(level) => (Some(level), None),
                                        None => (
                                            None,
                                            Some(
                                                "server returned no cycled thinking level"
                                                    .to_owned(),
                                            ),
                                        ),
                                    },
                                    None => (None, None),
                                }
                            } else {
                                (
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote thinking level cycle error".to_owned()
                                    })),
                                )
                            };
                            event_tx
                                .send((tab_id, UiEvent::ThinkingCycleFinished {
                                    level,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if matches!(response.command.as_str(), "set_auto_compaction" | "set_auto_retry") =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Agent(request)) =
                                pending_settings.remove(id)
                        {
                            let (enabled, error) = if response.success {
                                (Some(request.enabled), None)
                            } else {
                                (
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote session setting error".to_owned()
                                    })),
                                )
                            };
                            event_tx
                                .send((tab_id, UiEvent::AgentSettingFinished {
                                    command: request.command,
                                    sync_id: request.sync_id,
                                    setting: request.setting,
                                    enabled,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response) if response.command == "compact" => {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::Compact(request)) =
                                pending_settings.remove(id)
                        {
                            let (result, error) = if !response.success {
                                (
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote compaction error".to_owned()
                                    })),
                                )
                            } else {
                                match response.data {
                                    Some(data) => match serde_json::from_value::<CompactResult>(data) {
                                        Ok(result) => (Some(result), None),
                                        Err(error) => (
                                            None,
                                            Some(format!("decode remote compaction result: {error}")),
                                        ),
                                    },
                                    None => (
                                        None,
                                        Some("server returned no compaction result".to_owned()),
                                    ),
                                }
                            };
                            event_tx
                                .send((tab_id, UiEvent::ManualCompactionFinished {
                                    command: request.command,
                                    result,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            request_remote_session_stats(
                                tab_id,
                                &mut writer,
                                next_command_id,
                                &mut latest_stats_id,
                            )
                            .await?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "clear_queue"
                            && pending_queue_clear_id.as_deref() == response.id.as_deref() =>
                    {
                        *pending_queue_clear_id = None;
                        if !response.success {
                            *queue_clear_uncertain = true;
                        } else if let Some(data) = response.data {
                            let read_messages = |key: &str| {
                                data.get(key)
                                    .and_then(serde_json::Value::as_array)
                                    .map(|items| {
                                        items
                                            .iter()
                                            .filter_map(serde_json::Value::as_str)
                                            .map(str::to_owned)
                                            .collect::<Vec<_>>()
                                    })
                            };
                            let steering = read_messages("steering");
                            let follow_up = read_messages("followUp")
                                .or_else(|| read_messages("follow_up"));
                            if let (Some(steering), Some(follow_up)) = (steering, follow_up) {
                                let restore = restore_queue_draft(
                                    tracked_queue_inputs,
                                    &steering,
                                    &follow_up,
                                    *queue_clear_reason,
                                );
                                *queue_clear_uncertain = false;
                                let report_empty = restore.reason == QueueRestoreReason::Dequeue;
                                tracked_queue_inputs.clear();
                                if report_empty
                                    || !restore.messages.is_empty()
                                    || !restore.images.is_empty()
                                {
                                    event_tx
                                        .send((tab_id, UiEvent::QueueDraftRestored(restore)))
                                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                                }
                            } else {
                                *queue_clear_uncertain = true;
                            }
                        } else {
                            *queue_clear_uncertain = true;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if matches!(response.command.as_str(), "steer" | "follow_up") =>
                    {
                        if let Some(id) = response.id.as_deref()
                            && let Some(SessionSettingRequest::QueueInput(request)) =
                                pending_settings.remove(id)
                        {
                            if response.success {
                                tracked_queue_inputs.push(request.clone());
                            }
                            let expected_command = match request.mode {
                                QueueInputMode::Steer => "steer",
                                QueueInputMode::FollowUp => "follow_up",
                            };
                            let (error, uncertain) = if response.command != expected_command {
                                (
                                    Some(format!(
                                        "server replied to {expected_command} with {}",
                                        response.command
                                    )),
                                    true,
                                )
                            } else if !response.success {
                                (
                                    Some(response.error.unwrap_or_else(|| {
                                        "unknown remote queue request error".to_owned()
                                    })),
                                    false,
                                )
                            } else {
                                match response.data {
                                    Some(data) => match serde_json::from_value::<QueuedInputResult>(data) {
                                        Ok(_) => (None, false),
                                        Err(error) => (
                                            Some(format!(
                                                "decode remote queue result: {error}"
                                            )),
                                            true,
                                        ),
                                    },
                                    None => (
                                        Some("server returned no queue result".to_owned()),
                                        true,
                                    ),
                                }
                            };
                            event_tx
                                .send((tab_id, UiEvent::QueueInputFinished {
                                    request,
                                    error,
                                    uncertain,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "get_tree" =>
                    {
                        let requested = response.id.as_deref().is_some_and(|id| {
                            matches!(
                                pending_settings.remove(id),
                                Some(SessionSettingRequest::LoadTree)
                            )
                        });
                        if requested {
                            let (tree, leaf_id, error) = if response.success {
                                match response.data {
                                    Some(data) => {
                                        let tree = data
                                            .get("tree")
                                            .and_then(serde_json::Value::as_array)
                                            .cloned();
                                        let leaf_id = data
                                            .get("leafId")
                                            .and_then(serde_json::Value::as_str)
                                            .map(str::to_owned);
                                        match tree {
                                            Some(tree) => (tree, leaf_id, None),
                                            None => (
                                                Vec::new(),
                                                None,
                                                Some(
                                                    "server returned an unsupported get_tree response"
                                                        .to_owned(),
                                                ),
                                            ),
                                        }
                                    }
                                    None => (
                                        Vec::new(),
                                        None,
                                        Some("server returned an empty session tree".to_owned()),
                                    ),
                                }
                            } else {
                                (
                                    Vec::new(),
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "server could not read the session tree".to_owned()
                                    })),
                                )
                            };
                            event_tx
                                .send((tab_id, UiEvent::RemoteTreeLoaded {
                                    tree,
                                    leaf_id,
                                    error,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    RpcOutputRecord::Response(response)
                        if response.command == "get_session_stats" =>
                    {
                        let info_request = response.id.as_deref().and_then(|id| {
                            match pending_settings.remove(id) {
                                Some(SessionSettingRequest::SessionInfo(request)) => Some(request),
                                Some(other) => {
                                    pending_settings.insert(id.to_owned(), other);
                                    None
                                }
                                None => None,
                            }
                        });
                        if let Some(request) = info_request {
                            let (stats, error) = if response.success {
                                match response.data {
                                    Some(data) => match serde_json::from_value::<
                                        vanora_core::SessionStatsSnapshot,
                                    >(data) {
                                        Ok(stats) => (Some(stats), None),
                                        Err(error) => (
                                            None,
                                            Some(format!(
                                                "could not decode session statistics: {error}"
                                            )),
                                        ),
                                    },
                                    None => (
                                        None,
                                        Some("server returned no session statistics".to_owned()),
                                    ),
                                }
                            } else {
                                (
                                    None,
                                    Some(response.error.unwrap_or_else(|| {
                                        "server could not read session information".to_owned()
                                    })),
                                )
                            };
                            event_tx
                                .send((tab_id, UiEvent::SessionInfoFinished {
                                    session_name: request.session_name,
                                    session_file: None,
                                    stats,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        } else if response.id.as_deref() == latest_stats_id.as_deref()
                            && response.success
                            && let Some(data) = response.data
                            && let Ok(stats) = serde_json::from_value::<
                                vanora_core::SessionStatsSnapshot,
                            >(data)
                        {
                            event_tx
                                .send((tab_id, UiEvent::SessionStats(Some(stats))))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                    }
                    record => {
                        let refresh_state = matches!(
                            &record,
                            RpcOutputRecord::Event(event)
                                if event.get("type").and_then(serde_json::Value::as_str)
                                    == Some("session_settled")
                        );
                        if refresh_state {
                            let state_id = format!("t{tab_id}-{}", *next_command_id);
                            *next_command_id += 1;
                            writer
                                .send_record(RpcInputRecord::Command(RpcCommand::GetState {
                                    id: Some(state_id),
                                }))
                                .await?;
                            request_remote_session_stats(
                                tab_id,
                                &mut writer,
                                next_command_id,
                                &mut latest_stats_id,
                            )
                            .await?;
                        }
                        match record {
                            RpcOutputRecord::Response(response)
                                if response.command == "abort"
                                    && pending_abort_id.is_some()
                                    && response.id.as_deref() == pending_abort_id.as_deref() =>
                            {
                                if response.success {
                                    if let Some(prompt_id) = active_prompt.id.clone() {
                                        ignored_prompt_settlements.insert(prompt_id);
                                        active_prompt.clear();
                                    }
                                    if !*cancel_event_reported {
                                        event_tx
                                            .send((tab_id, UiEvent::RemoteTurnInterrupted))
                                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                                    }
                                } else {
                                    event_tx
                                        .send((
                                            tab_id,
                                            UiEvent::RemoteProtocolError(format!(
                                                "server could not abort the remote turn: {}",
                                                response.error.unwrap_or_else(|| "unknown error".into())
                                            )),
                                        ))
                                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                                }
                                if *queue_clear_uncertain {
                                    event_tx
                                        .send((tab_id, UiEvent::QueueClearUncertain))
                                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                                    *queue_clear_uncertain = false;
                                }
                                *pending_abort_id = None;
                                *abort_pending = false;
                                *cancel_event_reported = false;
                                let history_id = format!("t{tab_id}-history");
                                writer
                                    .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
                                        id: Some(history_id),
                                    }))
                                    .await?;
                                let state_id = format!("t{tab_id}-{}", *next_command_id);
                                *next_command_id += 1;
                                writer
                                    .send_record(RpcInputRecord::Command(RpcCommand::GetState {
                                        id: Some(state_id),
                                    }))
                                    .await?;
                                request_remote_session_stats(
                                    tab_id,
                                    &mut writer,
                                    next_command_id,
                                    &mut latest_stats_id,
                                )
                                .await?;
                            }
                            record => {
                                if matches!(
                                    &record,
                                    RpcOutputRecord::Event(event)
                                        if event.get("type").and_then(serde_json::Value::as_str)
                                            == Some("session_settled")
                                )
                                    && pending_abort_id.is_some()
                                    && active_prompt.id.as_deref().is_some_and(|active_id| {
                                        matches!(
                                            &record,
                                            RpcOutputRecord::Event(event)
                                                if event
                                                    .get("promptId")
                                                    .and_then(serde_json::Value::as_str)
                                                    == Some(active_id)
                                        )
                                    })
                                {
                                    *cancel_event_reported = true;
                                }
                                handle_remote_record(
                                    tab_id,
                                    record,
                                    active_prompt,
                                    event_tx,
                                    ignored_prompt_settlements,
                                    pending_settlements,
                                )?;
                            }
                        }
                    }
                }
            }
        }
    }
}

fn last_assistant_text_from_entries(messages: &[serde_json::Value]) -> Option<String> {
    let mut last_text = None;
    for message in messages {
        if message.get("type").and_then(serde_json::Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(payload) = message.get("payload") else {
            continue;
        };
        let text = payload
            .get("replay")
            .and_then(|replay| replay.get("content"))
            .or_else(|| payload.get("content"))
            .and_then(serde_json::Value::as_array)
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|block| {
                        block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                    })
                    .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .or_else(|| {
                payload
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            });
        if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
            last_text = Some(text);
        }
    }
    last_text
}

fn remote_transcript_from_messages(messages: &[serde_json::Value]) -> Transcript {
    let mut transcript = Transcript::default();
    let mut tool_names = std::collections::HashMap::new();
    for message in messages {
        let Some(kind) = message.get("type").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let payload = message.get("payload");
        match kind {
            "user" | "user_with_images" => {
                let text = payload.and_then(serde_json::Value::as_str).or_else(|| {
                    payload
                        .and_then(|value| value.get("text"))
                        .and_then(serde_json::Value::as_str)
                });
                let has_images = kind == "user_with_images"
                    && payload
                        .and_then(|value| value.get("images"))
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|images| !images.is_empty());
                if text.is_some() || has_images {
                    let text = text.map(sanitize_terminal_text).unwrap_or_default();
                    let image_marker = if has_images { " [image]" } else { "" };
                    append_user_transcript_message(&mut transcript, &text, image_marker);
                    if has_images && let Some(payload) = payload {
                        transcript.record_persisted_user_images(payload);
                    }
                }
            }
            "assistant" => {
                let Some(payload) = payload else {
                    continue;
                };
                append_assistant_content(&mut transcript, payload);
                if let Some(calls) = payload
                    .get("tool_calls")
                    .and_then(serde_json::Value::as_array)
                {
                    for call in calls {
                        let id = call
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let name = call
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("tool");
                        tool_names.insert(id.to_owned(), name.to_owned());
                        let input = call.get("input").cloned().unwrap_or_else(|| json!({}));
                        transcript.record_tool_start(id.to_owned(), name.to_owned(), input);
                    }
                }
                if payload
                    .get("stop_reason")
                    .and_then(serde_json::Value::as_str)
                    == Some("aborted")
                {
                    transcript.push_str("[interrupted]\n");
                }
                transcript.push('\n');
            }
            "tool_result" => {
                let Some(payload) = payload else {
                    continue;
                };
                let is_error = payload
                    .get("is_error")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let id = payload
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let name = tool_names.get(id).map(String::as_str).unwrap_or("tool");
                let content = payload
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let duration_ms = payload
                    .get("duration_ms")
                    .or_else(|| {
                        payload
                            .get("replay")
                            .and_then(|replay| replay.get("duration_ms"))
                    })
                    .and_then(serde_json::Value::as_u64);
                let result_details = payload
                    .get("replay")
                    .and_then(|replay| replay.get("details"))
                    .or_else(|| payload.get("details"))
                    .cloned();
                if !transcript.record_tool_end(
                    id,
                    content.to_owned(),
                    is_error,
                    duration_ms,
                    result_details,
                ) {
                    let label = if is_error {
                        "tool error"
                    } else {
                        "tool result"
                    };
                    transcript.push_str(&format!(
                        "[{label}: {}] {}\n",
                        sanitize_terminal_text(name),
                        sanitize_terminal_text(content)
                    ));
                }
                transcript.record_persisted_tool_result_images(payload);
            }
            _ => {}
        }
    }
    transcript
}

fn settle_active_remote_prompt(
    tab_id: usize,
    active_prompt: &mut ActiveRemotePrompt,
    success: bool,
    event_error: Option<String>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> Result<()> {
    let error = event_error.or_else(|| active_prompt.error.clone());
    let was_cancelled = active_prompt.cancelled;
    let failure_reported = active_prompt.failure_reported;
    active_prompt.clear();
    if failure_reported {
        return Ok(());
    }
    if success {
        event_tx
            .send((tab_id, UiEvent::RemotePromptSucceeded))
            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    } else if was_cancelled && error.is_none() {
        event_tx
            .send((tab_id, UiEvent::RemoteTurnInterrupted))
            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    } else {
        event_tx
            .send((
                tab_id,
                UiEvent::RemotePromptFailed(
                    error.unwrap_or_else(|| "remote session settled unsuccessfully".to_owned()),
                ),
            ))
            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    }
    Ok(())
}

fn handle_remote_record(
    tab_id: usize,
    record: RpcOutputRecord,
    active_prompt: &mut ActiveRemotePrompt,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ignored_prompt_settlements: &mut HashSet<String>,
    pending_settlements: &mut HashMap<String, PendingRemoteSettlement>,
) -> Result<()> {
    match record {
        RpcOutputRecord::Response(response) => {
            if response.command == "prompt" && response.id.as_ref() == active_prompt.id.as_ref() {
                let mut buffered_settlement = None;
                let response_run_id = response
                    .data
                    .as_ref()
                    .and_then(|data| data.get("runId"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                if let Some(run_id) = response_run_id {
                    if active_prompt
                        .run_id
                        .as_deref()
                        .is_some_and(|active_run_id| active_run_id != run_id)
                    {
                        event_tx
                            .send((
                                tab_id,
                                UiEvent::RemoteProtocolError(
                                    "prompt response runId did not match its runtime events"
                                        .to_owned(),
                                ),
                            ))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    } else {
                        active_prompt.run_id = Some(run_id.clone());
                        buffered_settlement = pending_settlements.remove(&run_id);
                    }
                }
                if response.success {
                    active_prompt.acknowledged = true;
                } else {
                    let message = response.error.unwrap_or_else(|| {
                        "server rejected the prompt without an error message".into()
                    });
                    active_prompt.error = Some(message.clone());
                    if !active_prompt.agent_started {
                        // A rejected command may not produce a settled event. Report
                        // the refusal now, but keep its id until settlement if one follows.
                        active_prompt.failure_reported = true;
                        event_tx
                            .send((tab_id, UiEvent::RemotePromptFailed(message)))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                }
                if let Some(settlement) = buffered_settlement {
                    settle_active_remote_prompt(
                        tab_id,
                        active_prompt,
                        settlement.success,
                        settlement.error,
                        event_tx,
                    )?;
                }
            } else if !response.success {
                let message = format!(
                    "server rejected {}: {}",
                    response.command,
                    response.error.unwrap_or_else(|| "unknown error".into())
                );
                event_tx
                    .send((tab_id, UiEvent::RemoteProtocolError(message)))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
            }
        }
        RpcOutputRecord::InteractionRequest(request) => {
            let kind = match request.kind {
                RpcInteractionKind::Question { question, choices } => {
                    InteractionKind::Question { question, choices }
                }
                RpcInteractionKind::Permission { tool_name, input } => {
                    InteractionKind::Permission { tool_name, input }
                }
                RpcInteractionKind::PlanApproval { plan } => InteractionKind::PlanApproval { plan },
            };
            event_tx
                .send((
                    tab_id,
                    UiEvent::Interaction(UiInteractionRequest::Remote {
                        id: request.id,
                        kind,
                    }),
                ))
                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
        }
        RpcOutputRecord::InteractionResolved(resolved) => {
            event_tx
                .send((tab_id, UiEvent::RemoteInteractionResolved(resolved.id)))
                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
        }
        RpcOutputRecord::SessionEvent(envelope) => {
            handle_remote_record(
                tab_id,
                RpcOutputRecord::Event(envelope.event),
                active_prompt,
                event_tx,
                ignored_prompt_settlements,
                pending_settlements,
            )?;
        }
        RpcOutputRecord::Event(event) => {
            let event_type = event
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            if event_type == "session_model_changed" {
                let model_info = event.get("model").filter(|model| {
                    model
                        .get("provider")
                        .and_then(serde_json::Value::as_str)
                        .is_some()
                        && model
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .is_some()
                });
                if let Some(model_info) = model_info {
                    event_tx
                        .send((tab_id, UiEvent::ModelInfo(model_info.clone())))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                } else {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteProtocolError(
                                "session_model_changed event is missing a model provider or id"
                                    .to_owned(),
                            ),
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                return Ok(());
            }
            if event_type == "session_thinking_level_changed" {
                let level = event.get("level").and_then(serde_json::Value::as_str);
                match level {
                    Some(level) => {
                        let level = serde_json::from_value::<RpcThinkingLevel>(
                            serde_json::Value::String(level.to_owned()),
                        )
                        .context("decode remote thinking level change")?;
                        event_tx
                            .send((
                                tab_id,
                                UiEvent::ThinkingInfo(rpc_thinking_selection(Some(level))),
                            ))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                    None => {
                        event_tx
                            .send((
                                tab_id,
                                UiEvent::RemoteProtocolError(
                                    "session_thinking_level_changed event is missing a level"
                                        .to_owned(),
                                ),
                            ))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                }
                return Ok(());
            }
            if event_type == "session_settled" {
                if event
                    .get("promptId")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|prompt_id| ignored_prompt_settlements.remove(prompt_id))
                {
                    return Ok(());
                }
                let Some(prompt_id_value) = event.get("promptId") else {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteProtocolError(
                                "session_settled event is missing promptId".to_owned(),
                            ),
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    return Ok(());
                };
                let prompt_id = prompt_id_value.as_str();
                if !prompt_id_value.is_null() && prompt_id.is_none() {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteProtocolError(
                                "session_settled promptId must be a string or null".to_owned(),
                            ),
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    return Ok(());
                }
                let Some(success) = event.get("success").and_then(serde_json::Value::as_bool)
                else {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteProtocolError(
                                "session_settled event is missing a boolean success".to_owned(),
                            ),
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    return Ok(());
                };
                let run_id_value = event.get("runId");
                let run_id = match run_id_value {
                    Some(value) => match value.as_str() {
                        Some(run_id) => Some(run_id.to_owned()),
                        None => {
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::RemoteProtocolError(
                                        "session_settled runId must be a string".to_owned(),
                                    ),
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            return Ok(());
                        }
                    },
                    None => None,
                };
                let prompt_matches = active_prompt
                    .id
                    .as_deref()
                    .is_some_and(|active_id| prompt_id == Some(active_id));
                let run_matches = match (active_prompt.run_id.as_deref(), run_id.as_deref()) {
                    (Some(active_run_id), Some(event_run_id)) => active_run_id == event_run_id,
                    (None, Some(_)) => prompt_matches,
                    (_, None) => prompt_matches,
                };
                let is_local_prompt = active_prompt.id.is_some() && run_matches;
                if !is_local_prompt {
                    if active_prompt.id.is_some()
                        && active_prompt.run_id.is_none()
                        && let Some(run_id) = run_id.as_ref()
                    {
                        // The settlement producer may win the race with the
                        // prompt response. Retain a bounded set so the response
                        // can bind this run and complete the local prompt.
                        if pending_settlements.len() >= 64
                            && !pending_settlements.contains_key(run_id)
                            && let Some(oldest_key) = pending_settlements.keys().next().cloned()
                        {
                            pending_settlements.remove(&oldest_key);
                        }
                        let error = event
                            .get("error")
                            .and_then(|value| {
                                value.as_str().or_else(|| {
                                    value.get("message").and_then(serde_json::Value::as_str)
                                })
                            })
                            .or_else(|| event.get("message").and_then(serde_json::Value::as_str))
                            .map(str::to_owned);
                        pending_settlements
                            .insert(run_id.clone(), PendingRemoteSettlement { success, error });
                    }
                    // Keep shared session observers informed without treating
                    // another client's settlement as this client's result.
                    event_tx
                        .send((tab_id, UiEvent::RemoteObservedSettlement { success }))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    return Ok(());
                }

                if active_prompt.run_id.is_none() {
                    active_prompt.run_id = run_id;
                }
                let event_error = event
                    .get("error")
                    .and_then(|value| {
                        value
                            .as_str()
                            .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
                    })
                    .or_else(|| event.get("message").and_then(serde_json::Value::as_str))
                    .map(str::to_owned);
                settle_active_remote_prompt(tab_id, active_prompt, success, event_error, event_tx)?;
                return Ok(());
            }
            if event_type == "server_resync_required" {
                let dropped = event
                    .get("droppedEvents")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default();
                event_tx
                    .send((
                        tab_id,
                        UiEvent::RemoteProtocolError(format!(
                            "server dropped {dropped} event(s); this TUI cannot resynchronize the transcript"
                        )),
                    ))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                return Ok(());
            }

            let event_prompt_id = if let Some(prompt_id_value) = event.get("promptId") {
                let prompt_id = prompt_id_value.as_str();
                if !prompt_id_value.is_null() && prompt_id.is_none() {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteProtocolError(format!(
                                "{event_type} promptId must be a string or null"
                            )),
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    return Ok(());
                }
                prompt_id
            } else {
                None
            };
            let event_run_id = if let Some(run_id_value) = event.get("runId") {
                match run_id_value.as_str() {
                    Some(run_id) => Some(run_id),
                    None => {
                        event_tx
                            .send((
                                tab_id,
                                UiEvent::RemoteProtocolError(format!(
                                    "{event_type} runId must be a string"
                                )),
                            ))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        return Ok(());
                    }
                }
            } else {
                None
            };
            let prompt_matches =
                event_prompt_id.is_some() && event_prompt_id == active_prompt.id.as_deref();
            let correlated_to_active_prompt = match (active_prompt.run_id.as_deref(), event_run_id)
            {
                (Some(active_run_id), Some(event_run_id)) => active_run_id == event_run_id,
                (None, Some(event_run_id)) if prompt_matches => {
                    active_prompt.run_id = Some(event_run_id.to_owned());
                    true
                }
                (_, None) => prompt_matches,
                _ => false,
            };

            match serde_json::from_value::<AgentEvent>(event) {
                Ok(AgentEvent::AgentEnd) => {
                    if correlated_to_active_prompt {
                        active_prompt.agent_started = true;
                    }
                    if event_tx
                        .send((tab_id, UiEvent::Agent(AgentEvent::AgentEnd)))
                        .is_err()
                        || event_tx.send((tab_id, UiEvent::RemotePassEnded)).is_err()
                    {
                        bail!("TUI event receiver closed");
                    }
                }
                Ok(AgentEvent::AgentCancelled) => {
                    if correlated_to_active_prompt {
                        active_prompt.agent_started = true;
                        active_prompt.cancelled = true;
                    }
                    event_tx
                        .send((tab_id, UiEvent::Agent(AgentEvent::AgentCancelled)))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                Ok(AgentEvent::AgentError { message }) => {
                    if correlated_to_active_prompt {
                        active_prompt.agent_started = true;
                        active_prompt.error = Some(message);
                    } else {
                        event_tx
                            .send((tab_id, UiEvent::Agent(AgentEvent::AgentError { message })))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    }
                }
                Ok(AgentEvent::AgentStart) => {
                    if correlated_to_active_prompt {
                        active_prompt.agent_started = true;
                    }
                    event_tx
                        .send((tab_id, UiEvent::Agent(AgentEvent::AgentStart)))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                Ok(event) => event_tx
                    .send((tab_id, UiEvent::Agent(event)))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?,
                Err(error) => {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::RemoteProtocolError(format!(
                                "unsupported event type {event_type:?}: {error}"
                            )),
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
            }
        }
    }
    Ok(())
}

fn compact_result_from_core(result: vanora_core::ManualCompactionResult) -> CompactResult {
    let usage = result.usage.map(|usage| {
        json!({
            "inputTokens": usage.input_tokens,
            "outputTokens": usage.output_tokens,
            "cacheReadTokens": usage.cache_read_tokens,
            "cacheWriteTokens": usage.cache_write_tokens,
            "totalTokens": usage.total_tokens,
            "cost": usage.cost,
            "cacheWrite1hTokens": usage.cache_write_1h_tokens,
            "reasoningTokens": usage.reasoning_tokens,
        })
    });
    CompactResult {
        summary: result.summary,
        tokens_before: result.tokens_before,
        estimated_tokens_after: result.estimated_tokens_after,
        first_kept_entry_id: result.first_kept_entry_id,
        retained_messages: result.retained_messages,
        usage,
    }
}

struct SessionWorkerParams {
    tab_id: usize,
    session: AgentSession,
    settings: SessionSettings,
    interaction_client: InteractionClient,
    prompt_rx: mpsc::UnboundedReceiver<TuiPrompt>,
    queue_rx: mpsc::UnboundedReceiver<QueuedInputRequest>,
    dequeue_rx: mpsc::UnboundedReceiver<()>,
    setting_rx: mpsc::UnboundedReceiver<SessionSettingRequest>,
    cancel_rx: tokio::sync::watch::Receiver<CancelCommand>,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
}

async fn run_session_worker(params: SessionWorkerParams) -> Result<()> {
    let SessionWorkerParams {
        tab_id,
        mut session,
        settings,
        interaction_client,
        mut prompt_rx,
        mut queue_rx,
        mut dequeue_rx,
        mut setting_rx,
        mut cancel_rx,
        event_tx,
    } = params;
    send_agent_state(tab_id, &session, &event_tx)?;
    let mut tracked_queue_inputs = Vec::<QueuedInputRequest>::new();
    let mut queue_channel_open = true;
    let mut dequeue_channel_open = true;
    let mut setting_channel_open = true;
    loop {
        let prompt = tokio::select! {
            prompt = prompt_rx.recv() => match prompt {
                Some(prompt) => Some(prompt),
                None => return Ok(()),
            },
            request = queue_rx.recv(), if queue_channel_open => {
                if let Some(request) = request {
                    let queue = session.queue_handle();
                    let event = queue_local_input(&queue, request).await;
                    track_successful_queue_input(&mut tracked_queue_inputs, &event);
                    event_tx
                        .send((tab_id, event))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                } else {
                    queue_channel_open = false;
                }
                None
            },
            request = dequeue_rx.recv(), if dequeue_channel_open => {
                if request.is_some() {
                    let restore = clear_local_queue(
                        &session.queue_handle(),
                        &mut tracked_queue_inputs,
                        QueueRestoreReason::Dequeue,
                    );
                    event_tx
                        .send((tab_id, UiEvent::QueueDraftRestored(restore)))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                } else {
                    dequeue_channel_open = false;
                }
                None
            },
            request = setting_rx.recv(), if setting_channel_open => {
                if let Some(request) = request {
                    match request {
                        SessionSettingRequest::Name(request) => {
                            let changed = request.name.is_some();
                            let result = if let Some(name) = request.name.as_deref() {
                                session
                                    .set_session_name(name)
                                    .map(|()| Some(name.to_owned()))
                            } else {
                                Ok(session.session_name())
                            };
                            let (name, error) = match result {
                                Ok(name) => (name, None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::SessionNameFinished {
                                    command: request.command,
                                    name,
                                    error,
                                    uncertain: false,
                                    changed,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Goal(input) => {
                            let event = match session.apply_goal_action(&input) {
                                Ok(result) => UiEvent::GoalChanged {
                                    goal: result.goal,
                                    message: result.message,
                                },
                                Err(error) => UiEvent::GoalChangeFailed {
                                    message: format!("{error:#}"),
                                },
                            };
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Plan(input) => {
                            let event = match session.apply_plan_action(&input) {
                                Ok(plan) => UiEvent::PlanChanged {
                                    active: plan.is_active(),
                                    message: if plan.is_active() {
                                        "Plan mode on · read-only research".to_owned()
                                    } else {
                                        "Plan mode off".to_owned()
                                    },
                                },
                                Err(error) => UiEvent::PlanChangeFailed {
                                    message: format!("{error:#}"),
                                },
                            };
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::EntryLabel { target, label } => {
                            let result = session.set_entry_label(target, label.clone());
                            let (stored_label, label_timestamp, error) = match result {
                                Ok(()) => {
                                    let labels = session
                                        .session_read_handle()
                                        .and_then(|reader| reader.load().ok())
                                        .map(|snapshot| snapshot.labels)
                                        .unwrap_or_default();
                                    let stored = labels.get(&target.to_string());
                                    (
                                        stored.map(|label| label.label.clone()).or(label),
                                        stored.and_then(|label| {
                                            vanora_core::pi_iso_timestamp(label.timestamp_ms)
                                        }),
                                        None,
                                    )
                                }
                                Err(error) => (None, None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::EntryLabelFinished {
                                    target,
                                    label: stored_label,
                                    label_timestamp,
                                    error,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::NavigateTree {
                            target,
                            summarize,
                            custom_instructions,
                        } => {
                            let result = session
                                .navigate_tree(
                                    target,
                                    NavigateTreeOptions {
                                        summarize,
                                        custom_instructions,
                                        ..NavigateTreeOptions::default()
                                    },
                                )
                                .await;
                            let (editor_text, error) = match result {
                                Ok(result) => (result.editor_text, None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            let succeeded = error.is_none();
                            event_tx
                                .send((tab_id, UiEvent::TreeNavigationFinished {
                                    editor_text,
                                    error,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            if succeeded {
                                send_agent_state(tab_id, &session, &event_tx)?;
                            }
                        }
                        SessionSettingRequest::LoadTree => {}
                        SessionSettingRequest::ReloadContext => {
                            let (changed, error) = match session.reload_context_files() {
                                Ok(changed) => (changed, None),
                                Err(error) => (false, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::ContextReloadFinished { changed, error }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::SessionInfo(_request) => {
                            let reader = session.session_read_handle();
                            let session_file = reader
                                .as_ref()
                                .and_then(|reader| reader.session_file());
                            let result = reader.map(|reader| reader.load()).unwrap_or_else(|| {
                                Err(anyhow::anyhow!("session reader is unavailable"))
                            });
                            let (session_name, stats, error) = match result {
                                Ok(snapshot) => {
                                    (snapshot.session_name, Some(session.session_stats()), None)
                                }
                                Err(error) => (None, None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::SessionInfoFinished {
                                    session_name,
                                    session_file,
                                    stats,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Model(request) => {
                            let command = request.command.clone();
                            let result = session.set_model(&request.provider, &request.model_id).await;
                            let (model_info, error) = match result {
                                Ok(model_info) => (Some(model_info), None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::ModelSwitchFinished {
                                    command,
                                    model_info,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Thinking(request) => {
                            let command = request.command.clone();
                            let selection = request.selection;
                            let result = session.set_thinking_selection(selection);
                            let (selection, error) = match result {
                                Ok(()) => (Some(session.thinking_selection()), None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::ThinkingLevelFinished {
                                    command,
                                    selection,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::CycleModel(direction) => {
                            let result = session.cycle_model_with_direction(direction).await;
                            let (model_info, thinking_level, error) = match result {
                                Ok(Some(value)) => (
                                    value.get("model").cloned(),
                                    value
                                        .get("thinkingLevel")
                                        .and_then(serde_json::Value::as_str)
                                        .map(str::to_owned),
                                    None,
                                ),
                                Ok(None) => (None, None, None),
                                Err(error) => (None, None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::ModelCycleFinished {
                                    model_info,
                                    thinking_level,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::PromptCommands => {}
                        SessionSettingRequest::CycleThinkingLevel => {
                            let result = session.cycle_thinking_level();
                            let (level, error) = match result {
                                Ok(Some(level)) => (Some(level), None),
                                Ok(None) => (None, None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::ThinkingCycleFinished {
                                    level,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Bash {
                            command,
                            exclude_from_context,
                        } => {
                            let mut on_output = |_chunk: &str| Ok(());
                            let mut sink = |event: AgentEvent| {
                                event_tx
                                    .send((tab_id, UiEvent::Agent(event)))
                                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))
                            };
                            let result = session
                                .execute_bash_rpc(
                                    &command,
                                    exclude_from_context,
                                    &mut on_output,
                                    &mut sink,
                                )
                                .await;
                            let (result, error) = match result {
                                Ok(result) => (Some(result), None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::BashFinished {
                                    command,
                                    result,
                                    error,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Agent(request) => {
                            let result = match request.setting {
                                AutoAgentSetting::Compaction => {
                                    session.set_auto_compaction_enabled(request.enabled)
                                }
                                AutoAgentSetting::Retry => {
                                    session.set_auto_retry_enabled(request.enabled)
                                }
                            };
                            let (enabled, error) = match result {
                                Ok(()) => (Some(request.enabled), None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::AgentSettingFinished {
                                    command: request.command,
                                    sync_id: request.sync_id,
                                    setting: request.setting,
                                    enabled,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::RefreshAgentSettings { sync_id } => {
                            event_tx
                                .send((
                                    tab_id,
                                    UiEvent::AgentSettingsInfo {
                                        auto_compaction_enabled: session
                                            .auto_compaction_enabled(),
                                        auto_retry_enabled: session.auto_retry_enabled(),
                                        refresh_sync_id: Some(sync_id),
                                    },
                                ))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::Compact(request) => {
                            let queue = session.queue_handle();
                            let mut compact_future =
                                Box::pin(session.compact(request.custom_instructions.as_deref()));
                            let result = loop {
                                tokio::select! {
                                    biased;
                                    result = &mut compact_future => break result,
                                    command = cancel_rx.changed() => {
                                        let command = if command.is_ok() {
                                            *cancel_rx.borrow_and_update()
                                        } else {
                                            CancelCommand::Shutdown
                                        };
                                        match command {
                                            CancelCommand::User => queue.abort(),
                                            CancelCommand::Shutdown => {
                                                queue.abort();
                                                let _ = compact_future.as_mut().await;
                                                return Ok(());
                                            }
                                            CancelCommand::Idle => {}
                                        }
                                    }
                                }
                            };
                            drop(compact_future);
                            let (result, error) = match result {
                                Ok(result) => (Some(compact_result_from_core(result)), None),
                                Err(error) => (None, Some(format!("{error:#}"))),
                            };
                            event_tx
                                .send((tab_id, UiEvent::ManualCompactionFinished {
                                    command: request.command,
                                    result,
                                    error,
                                    uncertain: false,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                            send_agent_state(tab_id, &session, &event_tx)?;
                        }
                        SessionSettingRequest::QueueInput(request) => {
                            let queue = session.queue_handle();
                            let event = queue_local_input(&queue, request).await;
                            track_successful_queue_input(&mut tracked_queue_inputs, &event);
                            event_tx
                                .send((tab_id, event))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::QueueMode { mode, value } => {
                            let queue = session.queue_handle();
                            match mode {
                                QueueInputMode::Steer => queue.set_steering_mode(value),
                                QueueInputMode::FollowUp => queue.set_follow_up_mode(value),
                            }
                            let status = queue.status();
                            event_tx
                                .send((tab_id, UiEvent::QueueModesInfo {
                                    steering: Some(status.steering_mode),
                                    follow_up: Some(status.follow_up_mode),
                                    error: None,
                                    announce: true,
                                }))
                                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                        }
                        SessionSettingRequest::ReloadResources { templates, skills } => {
                            session.set_prompt_templates(templates);
                            session.set_skill_catalog(skills);
                        }
                        SessionSettingRequest::PromptCommandsRefresh => {}
                        SessionSettingRequest::ScopedModels(models) => {
                            session.set_scoped_models(models);
                        }
                    }
                } else {
                    setting_channel_open = false;
                }
                None
            }
        };
        let Some(prompt) = prompt else {
            continue;
        };
        if *cancel_rx.borrow_and_update() == CancelCommand::Shutdown {
            return Ok(());
        }
        let sink_tx = event_tx.clone();
        let mut sink = move |event| {
            sink_tx
                .send((tab_id, UiEvent::Agent(event)))
                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))
        };
        let cancellation = CancellationToken::new();
        let prompt_queue = session.queue_handle();
        let mut prompt_future = Box::pin(session.prompt_with_raw_images_with_cancel(
            prompt.text,
            prompt.images,
            &cancellation,
            &mut sink,
        ));
        let mut queue_admissions = tokio::task::JoinSet::new();
        let mut user_cancelled = false;
        let result = loop {
            tokio::select! {
                result = &mut prompt_future => break Some(result),
                Some(admission) = queue_admissions.join_next(), if !queue_admissions.is_empty() => {
                    let (admission_tab_id, event) = admission
                        .context("queued image admission task failed")?;
                    track_successful_queue_input(&mut tracked_queue_inputs, &event);
                    event_tx
                        .send((admission_tab_id, event))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                request = queue_rx.recv(), if queue_channel_open => {
                    if let Some(request) = request {
                        let queue = prompt_queue.clone();
                        queue_admissions.spawn(async move {
                            let event = queue_local_input(&queue, request).await;
                            (tab_id, event)
                        });
                    } else {
                        queue_channel_open = false;
                    }
                }
                request = dequeue_rx.recv(), if dequeue_channel_open => {
                    if request.is_some() {
                        let restore = clear_local_queue(
                            &prompt_queue,
                            &mut tracked_queue_inputs,
                            QueueRestoreReason::Dequeue,
                        );
                        event_tx
                            .send((tab_id, UiEvent::QueueDraftRestored(restore)))
                            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                    } else {
                        dequeue_channel_open = false;
                    }
                }
                command = cancel_rx.changed() => {
                    let command = if command.is_ok() {
                        *cancel_rx.borrow_and_update()
                    } else {
                        CancelCommand::Shutdown
                    };
                    match command {
                        CancelCommand::User => {
                            user_cancelled = true;
                            cancellation.cancel();
                            break None;
                        }
                        CancelCommand::Shutdown => {
                            cancellation.cancel();
                            // Let the agent observe cancellation and persist its aborted turn
                            // before the tab drops the session.
                            let _ = prompt_future.as_mut().await;
                            return Ok(());
                        }
                        CancelCommand::Idle => {}
                    }
                }
            }
        };
        while let Some(admission) = queue_admissions.join_next().await {
            let (admission_tab_id, event) =
                admission.context("queued image admission task failed")?;
            track_successful_queue_input(&mut tracked_queue_inputs, &event);
            event_tx
                .send((admission_tab_id, event))
                .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
        }
        if user_cancelled {
            while let Ok(request) = queue_rx.try_recv() {
                let event = queue_local_input(&prompt_queue, request).await;
                track_successful_queue_input(&mut tracked_queue_inputs, &event);
                event_tx
                    .send((tab_id, event))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
            }
        }
        let outcome = match result {
            Some(result) => PromptOutcome::Finished(result),
            None => {
                let _ = prompt_future.as_mut().await;
                PromptOutcome::Interrupted
            }
        };
        drop(prompt_future);
        drop(sink);

        let queue_restore = if user_cancelled {
            let cleared = prompt_queue.clear_queue();
            Some(restore_queue_draft(
                &tracked_queue_inputs,
                &cleared.steering,
                &cleared.follow_up,
                QueueRestoreReason::Interrupted,
            ))
        } else {
            None
        };
        if !matches!(&outcome, PromptOutcome::Finished(Err(_))) {
            let snapshot = session.queue_handle().snapshot();
            if let Some(remaining) = retain_queue_inputs_for_snapshot(
                &tracked_queue_inputs,
                &snapshot.steering,
                &snapshot.follow_up,
            ) {
                tracked_queue_inputs = remaining;
            }
        }

        match outcome {
            PromptOutcome::Finished(Ok(())) => {
                event_tx
                    .send((
                        tab_id,
                        UiEvent::PromptFinished {
                            error: None,
                            previous_session_id: None,
                            session_id: None,
                        },
                    ))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
            }
            PromptOutcome::Finished(Err(error)) => {
                let message = format!("{error:#}");
                let previous_session_id = session.session_id().map(|id| id.to_string());
                let queue_snapshot = session.queue_handle().snapshot();
                let queued_to_preserve = retain_queue_inputs_for_snapshot(
                    &tracked_queue_inputs,
                    &queue_snapshot.steering,
                    &queue_snapshot.follow_up,
                );
                let id = reset_session(
                    tab_id,
                    &mut session,
                    &settings,
                    &interaction_client,
                    &event_tx,
                )?;
                let mut uncertain_queue_inputs = Vec::new();
                let mut preserved_queue_inputs = Vec::new();
                let mut failed_queue_inputs = Vec::new();
                if let Some(queued_to_preserve) = queued_to_preserve {
                    let queue = session.queue_handle();
                    for request in queued_to_preserve {
                        let result = match request.mode {
                            QueueInputMode::Steer => {
                                queue
                                    .steer_with_raw_images(
                                        request.message.clone(),
                                        request.images.clone(),
                                    )
                                    .await
                            }
                            QueueInputMode::FollowUp => {
                                queue
                                    .follow_up_with_raw_images(
                                        request.message.clone(),
                                        request.images.clone(),
                                    )
                                    .await
                            }
                        };
                        if let Err(error) = result {
                            failed_queue_inputs.push((request, format!("{error:#}")));
                        } else {
                            preserved_queue_inputs.push(request);
                        }
                    }
                    tracked_queue_inputs = preserved_queue_inputs.clone();
                } else {
                    uncertain_queue_inputs = std::mem::take(&mut tracked_queue_inputs);
                }
                event_tx
                    .send((
                        tab_id,
                        UiEvent::PromptFinished {
                            error: Some(message),
                            previous_session_id,
                            session_id: id,
                        },
                    ))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                for request in preserved_queue_inputs {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::QueueInputFinished {
                                request,
                                error: None,
                                uncertain: false,
                            },
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                for request in uncertain_queue_inputs {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::QueueInputFinished {
                                request,
                                error: Some(
                                    "the failed turn's remaining queue could not be reconciled"
                                        .to_owned(),
                                ),
                                uncertain: true,
                            },
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
                for (request, error) in failed_queue_inputs {
                    event_tx
                        .send((
                            tab_id,
                            UiEvent::QueueInputFinished {
                                request,
                                error: Some(format!("could not preserve queued input: {error}")),
                                uncertain: false,
                            },
                        ))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
            }
            PromptOutcome::Interrupted => {
                event_tx
                    .send((tab_id, UiEvent::Interrupted))
                    .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                if let Some(restore) = queue_restore
                    && (!restore.messages.is_empty() || !restore.images.is_empty())
                {
                    event_tx
                        .send((tab_id, UiEvent::QueueDraftRestored(restore)))
                        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
                }
            }
        }
        send_agent_state(tab_id, &session, &event_tx)?;
    }
}

async fn queue_local_input(queue: &AgentQueueHandle, request: QueuedInputRequest) -> UiEvent {
    let result = match request.mode {
        QueueInputMode::Steer => queue
            .steer_with_raw_images(request.message.clone(), request.images.clone())
            .await
            .map(|_| ()),
        QueueInputMode::FollowUp => queue
            .follow_up_with_raw_images(request.message.clone(), request.images.clone())
            .await
            .map(|_| ()),
    };
    UiEvent::QueueInputFinished {
        request,
        error: result.err().map(|error| format!("{error:#}")),
        uncertain: false,
    }
}

fn track_successful_queue_input(tracked: &mut Vec<QueuedInputRequest>, event: &UiEvent) {
    if let UiEvent::QueueInputFinished {
        request,
        error: None,
        ..
    } = event
    {
        tracked.push(request.clone());
    }
}

fn retain_queue_inputs_for_snapshot(
    tracked: &[QueuedInputRequest],
    steering: &[String],
    follow_up: &[String],
) -> Option<Vec<QueuedInputRequest>> {
    fn retain_mode(
        tracked: &[QueuedInputRequest],
        mode: QueueInputMode,
        pending: &[String],
    ) -> Option<Vec<QueuedInputRequest>> {
        let inputs = tracked
            .iter()
            .filter(|request| request.mode == mode)
            .collect::<Vec<_>>();
        if pending.len() > inputs.len() {
            return None;
        }
        let suffix = &inputs[inputs.len().saturating_sub(pending.len())..];
        if suffix
            .iter()
            .zip(pending)
            .any(|(request, message)| request.message.as_str() != message.as_str())
        {
            return None;
        }
        Some(suffix.iter().map(|request| (**request).clone()).collect())
    }

    let mut retained = retain_mode(tracked, QueueInputMode::Steer, steering)?;
    retained.extend(retain_mode(tracked, QueueInputMode::FollowUp, follow_up)?);
    Some(retained)
}

fn restore_queue_draft(
    tracked: &[QueuedInputRequest],
    steering: &[String],
    follow_up: &[String],
    reason: QueueRestoreReason,
) -> QueueDraftRestore {
    fn match_mode(
        tracked: &[QueuedInputRequest],
        mode: QueueInputMode,
        messages: &[String],
    ) -> Vec<Option<QueuedInputRequest>> {
        let inputs = tracked
            .iter()
            .filter(|request| request.mode == mode)
            .collect::<Vec<_>>();
        let start = inputs.len().saturating_sub(messages.len());
        let suffix = &inputs[start..];
        if messages.len() > inputs.len()
            || suffix
                .iter()
                .zip(messages)
                .any(|(request, message)| request.message.as_str() != message.as_str())
        {
            return vec![None; messages.len()];
        }
        suffix
            .iter()
            .map(|request| Some((**request).clone()))
            .collect()
    }

    let steering_inputs = match_mode(tracked, QueueInputMode::Steer, steering);
    let follow_up_inputs = match_mode(tracked, QueueInputMode::FollowUp, follow_up);
    let unmatched_messages = steering_inputs
        .iter()
        .chain(&follow_up_inputs)
        .filter(|input| input.is_none())
        .count();
    let matched_requests = steering_inputs
        .iter()
        .chain(&follow_up_inputs)
        .flatten()
        .cloned()
        .collect::<Vec<_>>();
    let mut images = Vec::new();
    let mut image_source_bytes = 0usize;
    for request in &matched_requests {
        images.extend(request.images.clone());
        image_source_bytes = image_source_bytes.saturating_add(request.image_source_bytes);
    }
    QueueDraftRestore {
        messages: steering.iter().chain(follow_up).cloned().collect(),
        matched_requests,
        images,
        image_source_bytes,
        unmatched_messages,
        reason,
    }
}

fn clear_local_queue(
    queue: &AgentQueueHandle,
    tracked: &mut Vec<QueuedInputRequest>,
    reason: QueueRestoreReason,
) -> QueueDraftRestore {
    let cleared = queue.clear_queue();
    let restore = restore_queue_draft(tracked, &cleared.steering, &cleared.follow_up, reason);
    tracked.clear();
    restore
}

fn send_agent_state(
    tab_id: usize,
    session: &AgentSession,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> Result<()> {
    event_tx
        .send((
            tab_id,
            UiEvent::AgentState {
                goal: session.goal_state().clone(),
                todos: session.todo_state().clone(),
                plan_active: session.plan_state().is_active(),
            },
        ))
        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    if let Ok(model_info) = session.model_info() {
        event_tx
            .send((tab_id, UiEvent::ModelInfo(model_info)))
            .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))?;
    }
    let stats = Some(session.session_stats());
    event_tx
        .send((tab_id, UiEvent::SessionStats(stats)))
        .map_err(|_| anyhow::anyhow!("TUI event receiver closed"))
}

enum PromptOutcome {
    Finished(Result<()>),
    Interrupted,
}

fn reset_session(
    tab_id: usize,
    session: &mut AgentSession,
    settings: &SessionSettings,
    interaction_client: &InteractionClient,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> Result<Option<String>> {
    let previous_session_id = session.session_id().map(|id| id.to_string());
    match settings.create_session() {
        Ok(fresh) => {
            let id = fresh.session_id().map(|id| id.to_string());
            let mut fresh = fresh;
            fresh.set_interaction_client(interaction_client.clone());
            *session = fresh;
            Ok(id)
        }
        Err(error) => {
            let message = format!("{error:#}");
            let _ = event_tx.send((
                tab_id,
                UiEvent::SessionUnavailable {
                    message,
                    previous_session_id,
                },
            ));
            Err(error)
        }
    }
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

fn prompt_word_cursor_left(graphemes: &[&str], cursor: usize, line_start: usize) -> usize {
    let cursor = cursor.min(graphemes.len());
    let line_start = line_start.min(cursor);
    let text_before_cursor = graphemes[line_start..cursor].concat();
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

fn prompt_word_cursor_right(graphemes: &[&str], cursor: usize, line_end: usize) -> usize {
    let cursor = cursor.min(line_end).min(graphemes.len());
    let line_end = line_end.min(graphemes.len());
    let text_after_cursor = graphemes[cursor..line_end].concat();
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
        transcript.begin_theme_style("muted", None);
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
    } else if stats.session_id.is_none() {
        line(transcript, "File:", "In-memory");
    } else {
        line(transcript, "Storage:", "Vanora session store");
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
            "Cached:",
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
            "Uncached:",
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
            GoalStatus::Active => theme::foreground("accent", "active"),
            GoalStatus::Paused => theme::foreground("warning", "paused"),
            GoalStatus::Completed => theme::foreground("success", "completed"),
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
            GoalStatus::Paused => "/goal edit, /goal resume, /goal clear",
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
            shutdown_tab(tab, event_rx, deferred_events).await;
            return Ok(true);
        }
        match mode.create_tab(*next_tab_id, event_tx.clone()).await {
            Ok(replacement) => {
                let old_tab = tabs.remove(*active_tab);
                shutdown_tab(old_tab, event_rx, deferred_events).await;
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
        shutdown_tab(tab, event_rx, deferred_events).await;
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
    /// The screen rectangle and painted cells of every visible image preview.
    images: Vec<ImagePlacement>,
    tabs: Vec<TabHit>,
    /// The selectable transcript rows and their geometry, empty when nothing was selectable.
    transcript: TranscriptRows,
    /// The transcript rows the frame had room for.
    painted_rows: usize,
    /// The document rows the painted transcript rows were cut from.
    document_rows: usize,
    /// The plain text of every transcript document row the frame drew from.
    transcript_text: Vec<String>,
    /// The document row that starts each user prompt the frame drew from.
    user_prompt_rows: Vec<usize>,
    /// A selection that a frame had to drop because its window or overlay changed.
    selection_expired: bool,
}

/// What one transcript paint reports: the click targets, the selectable rows a drag selection can
/// cover, and the image previews it painted.
#[derive(Default)]
struct TranscriptHitRows {
    tool_details: Vec<(u64, u16)>,
    thinking_runs: Vec<(usize, u16)>,
    /// Every visible image preview the frame left for the graphics protocol to draw.
    images: Vec<ImagePlacement>,
    /// The selectable transcript rows and their geometry, empty when nothing was selectable.
    transcript: TranscriptRows,
    /// The document rows the painted window was cut from.
    document_rows: usize,
    /// The plain text of every document row the paint covered, indexed by document row.
    document_text: Vec<String>,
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

/// One transcript cell in terminal coordinates, as reported by a mouse event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TranscriptCell {
    row: u16,
    column: u16,
}

/// A drag selection over the transcript: the press cell, the latest pointer cell, and the top
/// transcript line the window showed when the drag started.
///
/// The selection is painted with the `selectedBg` token and is dropped as soon as the transcript
/// window scrolls, so a stale window start is the signal that it must go.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TranscriptSelection {
    anchor: TranscriptCell,
    cursor: TranscriptCell,
    /// Set once the pointer moved to a different cell, so a click without movement keeps its
    /// tool/thinking toggle behaviour.
    dragged: bool,
    window_start: usize,
}

impl TranscriptSelection {
    /// The two ends ordered top-to-bottom, left-to-right.
    fn ordered(&self) -> (TranscriptCell, TranscriptCell) {
        if (self.anchor.row, self.anchor.column) <= (self.cursor.row, self.cursor.column) {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }
}

/// The visible transcript rows of the last painted frame, with the geometry that maps a screen
/// cell back to the text a selection copies.
#[derive(Default)]
struct TranscriptRows {
    /// Screen row of the first entry in `rows`.
    first_row: u16,
    /// Transcript line index that `first_row` shows; a changed window start invalidates a drag.
    first_line: usize,
    /// Columns of left output padding before the first text column.
    left_pad: u16,
    /// Text width between the paddings.
    width: u16,
    /// Text of every painted row, escape sequences dropped, indexed from `first_row`.
    rows: Vec<String>,
    /// Blank columns in front of each entry of `rows`, indexed from `first_row`. A row without an
    /// entry here is padded like the whole window; the document's opening rows carry their own
    /// margins instead.
    pads: Vec<u16>,
}

impl TranscriptRows {
    /// The cell under a press, or `None` when the press lands outside the painted transcript rows.
    fn cell(&self, row: u16, column: u16) -> Option<TranscriptCell> {
        if self.rows.is_empty() || row < self.first_row {
            return None;
        }
        let last_row = self
            .first_row
            .saturating_add(self.rows.len().saturating_sub(1) as u16);
        (row <= last_row).then(|| TranscriptCell {
            row,
            column: self.column(row, column),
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
        let row = row.clamp(self.first_row, last_row);
        Some(TranscriptCell {
            row,
            column: self.column(row, column),
        })
    }

    fn column(&self, row: u16, column: u16) -> u16 {
        let pad = self.pad(row);
        column.clamp(pad, pad.saturating_add(self.width.saturating_sub(1)))
    }

    /// The blank columns in front of the row painted on screen row `row`.
    fn pad(&self, row: u16) -> u16 {
        self.pad_at(usize::from(row.saturating_sub(self.first_row)))
    }

    fn pad_at(&self, index: usize) -> u16 {
        self.pads.get(index).copied().unwrap_or(self.left_pad)
    }

    /// The selected text: each covered row sliced to the selected columns, trailing spaces
    /// stripped, and the rows joined with newlines.
    fn selected_text(&self, selection: &TranscriptSelection) -> Option<String> {
        let (first, last) = selection.ordered();
        if self.rows.is_empty() || first.row < self.first_row {
            return None;
        }
        let first_index = usize::from(first.row - self.first_row);
        let last_index = usize::from(last.row - self.first_row);
        if last_index >= self.rows.len() {
            return None;
        }
        let last_pad = usize::from(self.pad_at(last_index));
        let last_column = last_pad + usize::from(self.width).saturating_sub(1);
        let mut selected = Vec::with_capacity(last_index - first_index + 1);
        for index in first_index..=last_index {
            let start = if index == first_index {
                usize::from(first.column)
            } else {
                usize::from(self.pad_at(index))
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
}

/// The visible text of `line`, dropping the zero-width terminal sequences a span may carry.
fn line_text(line: &Line<'_>) -> String {
    let mut text = String::new();
    for span in &line.spans {
        let mut rest = span.content.as_ref();
        while !rest.is_empty() {
            if let Some(len) = terminal_escape_sequence_len(rest) {
                rest = &rest[len..];
                continue;
            }
            let grapheme = rest
                .graphemes(true)
                .next()
                .expect("a non-empty string has a grapheme");
            text.push_str(grapheme);
            rest = &rest[grapheme.len()..];
        }
    }
    text
}

/// The text of `text` that covers the display-column cells `start..=end`.
fn slice_display_columns(text: &str, start: usize, end: usize) -> String {
    let mut selected = String::new();
    let mut column = 0usize;
    for grapheme in text.graphemes(true) {
        let width = grapheme_width(grapheme);
        if width == 0 {
            continue;
        }
        if column > end {
            break;
        }
        if column + width > start {
            selected.push_str(grapheme);
        }
        column += width;
    }
    selected
}

/// Restyles the cells of `line` in `start..=end` with the `selectedBg` token, leaving every other
/// cell untouched.
///
/// Spans that embed a terminal escape sequence (an OSC 8 hyperlink) are kept whole so splitting
/// them cannot break the sequence; they simply keep their own background.
fn highlight_selection_columns(line: Line<'static>, start: usize, end: usize) -> Line<'static> {
    let background = theme::bg("selectedBg");
    let mut spans = Vec::new();
    let mut column = 0usize;
    for span in line.spans {
        if span.content.contains('\x1b') {
            column += display_width(&span.content);
            spans.push(span);
            continue;
        }
        let mut run = String::new();
        let mut run_selected = false;
        for grapheme in span.content.graphemes(true) {
            let width = grapheme_width(grapheme);
            let selected = width > 0 && column <= end && column + width > start;
            if !run.is_empty() && selected != run_selected {
                let style = if run_selected {
                    span.style.patch(background)
                } else {
                    span.style
                };
                spans.push(text::span(style, std::mem::take(&mut run)));
            }
            if run.is_empty() {
                run_selected = selected;
            }
            run.push_str(grapheme);
            column += width;
        }
        if !run.is_empty() {
            let style = if run_selected {
                span.style.patch(background)
            } else {
                span.style
            };
            spans.push(text::span(style, run));
        }
    }
    Line::from(spans).style(line.style)
}

/// Restyles a transcript row the open search matched: every span keeps its text and takes the
/// `searchMatchText` foreground on the `searchMatchBg` background, and the current match adds
/// bold and underline so it stands out from the other matches.
///
/// The spans are patched whole rather than split, so a span that embeds a terminal escape
/// sequence (an OSC 8 hyperlink) stays intact.
fn highlight_search_match_row(line: Line<'static>, current: bool) -> Line<'static> {
    let mut style = theme::style(Some("searchMatchText"), Some("searchMatchBg"));
    if current {
        style = style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    }
    let spans: Vec<Span<'static>> = line
        .spans
        .into_iter()
        .map(|span| text::span(span.style.patch(style), span.content))
        .collect();
    Line::from(spans).style(line.style)
}

/// The display-column range a selection covers on one screen row, or `None` when the row lies
/// outside the drag.
fn selection_columns(
    selection: &TranscriptSelection,
    row: u16,
    left_pad: usize,
    width: usize,
) -> Option<(usize, usize)> {
    let (first, last) = selection.ordered();
    if row < first.row || row > last.row {
        return None;
    }
    let last_column = left_pad.saturating_add(width).saturating_sub(1);
    let start = if row == first.row {
        usize::from(first.column)
    } else {
        left_pad
    };
    let end = if row == last.row {
        usize::from(last.column)
    } else {
        last_column
    };
    Some((start.min(last_column), end.min(last_column)))
}

/// Paints one screen row built from ratatui render units into the frame buffer.
fn paint_line(frame: &mut Frame, row: usize, line: Line<'static>) {
    let area = frame.area();
    let row = row.min(usize::from(u16::MAX)) as u16;
    if row >= area.height {
        return;
    }
    paint::paint_text_line(frame.buffer_mut(), row, &line);
}

/// The border-coloured rule that separates the transcript from the chrome rows.
fn rule_row(width: usize) -> Line<'static> {
    widgets::text::line(vec![widgets::text::span(
        theme::fg("border"),
        "─".repeat(width),
    )])
}

/// Wrapped transcript rows for the chat area: the rows that open the document (the header line and
/// the progress summary), the cached transcript lines, and the text appended after them (streamed
/// tool calls, interaction prompts, pickers, the login panel).
///
/// The three parts scroll as one document, so the opening rows count towards the line count that
/// the transcript window, the scrollbar, and the scroll state work with.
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

/// Wraps the rows appended after the transcript body so they join the cached lines exactly as
/// wrapping the concatenation would.
///
/// The cached transcript already ends on the line boundary where the overlay starts (including the
/// phantom trailing line when it ends with a newline), so the separator blank row the overlay opens
/// with is dropped and the rest wraps on its own.
///
/// This is the one transcript row source that is wrapped and ingested on every frame, because the
/// overlay is rebuilt from live state; the cached transcript rows are not re-parsed.
fn overlay_lines(lines: &[Line<'static>], width: usize) -> Vec<Line<'static>> {
    let body = match lines.split_first() {
        None => return Vec::new(),
        Some((first, rest)) if widgets::text::line_width(first) == 0 => rest,
        Some(_) => lines,
    };
    widgets::text::wrap_lines(body, width)
}

/// Paints one transcript line into its screen row, with the output padding in front of it.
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

/// Paints the visible transcript window and reports the screen row of every visible tool block and
/// every visible row of a thinking run.
///
/// When `selectable` is set, the painted rows are also reported as the text and geometry a mouse
/// drag selection covers, and a live selection is highlighted with the `selectedBg` token.
///
/// The window's right margin carries the scrollbar while the rows overflow the area.
fn draw_transcript_lines(
    frame: &mut Frame,
    app: &App,
    lines: &TranscriptLines<'_>,
    rendered: Option<&RenderedTranscript<'_>>,
    window: TranscriptWindow,
) -> TranscriptHitRows {
    let total = lines.line_count();
    let output_rows = window.rows;
    let left_pad = window.left_pad;
    let transcript_start = window.start_row;
    let selectable = window.selectable;
    let scroll_from_bottom = if app.durable_panel.is_some() {
        app.scroll_from_bottom
    } else if app.show_todos {
        app.todos_scroll_from_bottom
            .min(total.saturating_sub(output_rows))
    } else if app.show_goal {
        app.goal_scroll_from_bottom
            .min(total.saturating_sub(output_rows))
    } else {
        app.scroll_from_bottom
    };
    let mut end = total.saturating_sub(scroll_from_bottom);
    let mut start = end.saturating_sub(output_rows);
    if app.reveal_focused_tool_detail
        && let Some(focused_line) = rendered
            .and_then(|rendered| rendered.focused_line())
            .map(|line| lines.document_line(line))
        && (focused_line < start || focused_line >= end)
    {
        start = focused_line;
        end = (start + output_rows).min(total);
    }
    let mut hits = TranscriptHitRows::default();
    let selection = app
        .transcript_selection
        .filter(|selection| selectable && selection.window_start == start);
    hits.selection_expired = app.transcript_selection.is_some() && selection.is_none();
    hits.document_rows = total;
    hits.document_text = (0..total)
        .map(|index| line_text(lines.line(index)))
        .collect();
    // The open search highlights the document rows it matched, with the current match strongest.
    // The rows are restyled on the way to the screen only; the cached lines keep their spans.
    let search_matches = app
        .search
        .as_ref()
        .filter(|search| !search.matches.is_empty())
        .map(|search| {
            (
                search.matches.as_slice(),
                search.matches.get(search.current).copied(),
            )
        });
    if selectable {
        hits.transcript.first_row = transcript_start.min(usize::from(u16::MAX)) as u16;
        hits.transcript.first_line = start;
        hits.transcript.left_pad = left_pad.min(usize::from(u16::MAX)) as u16;
        hits.transcript.width = usize::from(frame.area().width)
            .saturating_sub(left_pad.saturating_mul(2))
            .min(usize::from(u16::MAX)) as u16;
    }
    if let Some(rendered) = rendered {
        // A prompt jump walks the whole document, not just the rows this window painted, so a
        // prompt above or below the window is still reachable. The band paints every row of a
        // user message, and only the row that opens a run of band rows is a prompt start.
        let mut in_prompt = false;
        for cached_line in 0..rendered.line_count() {
            let band = rendered.line_is_band(cached_line);
            if band && !in_prompt {
                hits.user_prompts.push(lines.document_line(cached_line));
            }
            in_prompt = band;
        }
        for (detail_id, line) in rendered.tool_detail_lines() {
            let line = lines.document_line(*line);
            if line >= start && line < end {
                let row = transcript_start.saturating_add(line.saturating_sub(start));
                hits.tool_details
                    .push((*detail_id, row.min(usize::from(u16::MAX)) as u16));
            }
        }
        for (run, line) in rendered.thinking_hit_lines() {
            let line = lines.document_line(*line);
            if line >= start && line < end {
                let row = transcript_start.saturating_add(line.saturating_sub(start));
                hits.thinking_runs
                    .push((*run, row.min(usize::from(u16::MAX)) as u16));
            }
        }
    }
    let visible = end.saturating_sub(start).min(output_rows);
    let mut row = 0;
    while row < visible {
        let preview = window
            .image_protocol
            .is_enabled()
            .then(|| preview_run(lines, start, row, visible))
            .flatten()
            .and_then(|run| {
                let area = preview_area(&run, transcript_start + row, left_pad);
                let fits = area.x.saturating_add(area.width) <= frame.area().width;
                fits.then_some((run, area))
            });
        if let Some((run, area)) = preview {
            for offset in 0..run.rows {
                paint_transcript_row(
                    frame,
                    lines,
                    start + row + offset,
                    area.y.saturating_add(offset as u16),
                    left_pad,
                );
                blank_preview_cells(frame, area, offset as u16);
            }
            hits.images.push(ImagePlacement {
                area,
                cells: run.cells,
            });
            row += run.rows;
            continue;
        }
        let document_line = start + row;
        let pad = lines.row_pad(document_line, left_pad);
        let mut line = lines.line(document_line).clone();
        if pad > 0 {
            line.spans
                .insert(0, text::span(Style::default(), " ".repeat(pad)));
        }
        let screen_row = transcript_start + row;
        if let Some(selection) = selection
            && let Some((start_column, end_column)) = selection_columns(
                &selection,
                screen_row.min(usize::from(u16::MAX)) as u16,
                pad,
                usize::from(hits.transcript.width),
            )
        {
            line = highlight_selection_columns(line, start_column, end_column);
        }
        if let Some((matches, current)) = search_matches
            && matches.binary_search(&document_line).is_ok()
        {
            line = highlight_search_match_row(line, current == Some(document_line));
        }
        if selectable {
            hits.transcript.rows.push(line_text(&line));
            hits.transcript
                .pads
                .push(pad.min(usize::from(u16::MAX)) as u16);
        }
        paint_line(frame, screen_row, line);
        if let Some(rendered) = rendered
            && let Some(cached_line) = document_line.checked_sub(lines.prefix.len())
            && cached_line < rendered.line_count()
            && rendered.line_is_band(cached_line)
        {
            let first = cached_line == 0 || !rendered.line_is_band(cached_line - 1);
            let last =
                cached_line + 1 >= rendered.line_count() || !rendered.line_is_band(cached_line + 1);
            let mut markers = String::new();
            if first {
                markers.push_str(OSC133_ZONE_START);
            }
            if last {
                markers.push_str(OSC133_ZONE_END);
                markers.push_str(OSC133_ZONE_FINAL);
            }
            if !markers.is_empty() {
                paint::prepend_cell_prefix(
                    frame.buffer_mut(),
                    screen_row.min(usize::from(u16::MAX)) as u16,
                    0,
                    &markers,
                );
            }
        }
        row += 1;
    }
    if let Some(column) = widgets::scrollbar::transcript_column(frame.area().width, left_pad) {
        widgets::scrollbar::paint(
            frame.buffer_mut(),
            transcript_start,
            column,
            output_rows,
            total,
            start,
            app.scrollbar_mode,
        );
    }
    hits
}

fn draw(
    app: &App,
    tabs: &[Tab],
    active_tab: usize,
    frame: &mut Frame,
    image_protocol: ImageProtocol,
) -> DrawnRows {
    let area = frame.area();
    let (width, height) = (area.width, area.height);
    let safe_width = usize::from(width.max(1));
    let safe_height = height.max(1);
    let editing_prompt = matches!(app.state, RunState::Editing | RunState::Running)
        && app.access_panel.is_none()
        && app.login.is_none()
        && app.model_picker.is_none()
        && app.theme_picker.is_none()
        && app.session_picker.is_none()
        && app.settings_picker.is_none()
        && app.branch_picker.is_none()
        && app.scoped_models_editor.is_none()
        && app.durable_panel.is_none()
        && !app.show_todos
        && !app.show_goal
        && !app.is_view_only()
        && !app.has_pending_session_operation();
    let editor_padding = app.editor_padding_x.min(3);
    let output_padding = app.output_pad.min(1);
    let output_width = safe_width.saturating_sub(output_padding * 2).max(1);
    let prompt_input_width = safe_width.saturating_sub(editor_padding * 2).max(1);
    let interaction_label_width = display_width("? ");
    let interaction_input_width = safe_width
        .saturating_sub(interaction_label_width + editor_padding * 2)
        .max(1);
    let prompt_layout =
        editing_prompt.then(|| layout_prompt_input(&app.prompt, app.cursor, prompt_input_width));
    let interaction_layout = (app.state == RunState::AwaitingInteraction
        && app.access_panel.is_none()
        && app.login.is_none()
        && app.model_picker.is_none()
        && app.theme_picker.is_none()
        && app.session_picker.is_none()
        && app.settings_picker.is_none()
        && app.branch_picker.is_none()
        && app.scoped_models_editor.is_none()
        && app.durable_panel.is_none()
        && !app.show_todos
        && !app.show_goal
        && !app.is_view_only()
        && app
            .current_interaction()
            .is_some_and(|request| matches!(request.kind(), InteractionKind::Question { .. })))
    .then(|| {
        layout_prompt_input(
            &app.interaction_input,
            app.interaction_cursor,
            interaction_input_width,
        )
    });
    let footer_rows = if safe_height >= 16 {
        2
    } else if safe_height >= 12 {
        1
    } else {
        0
    };
    let footer_start_row = usize::from(safe_height).saturating_sub(footer_rows);
    let editor_bottom_row = footer_start_row.saturating_sub(1);
    let max_editor_content = usize::from(safe_height)
        .saturating_sub(4 + 1 + 2 + footer_rows + 3)
        .max(1);
    let max_input_rows = (usize::from(safe_height) / 3).max(1);
    let requested_input_rows = prompt_layout
        .as_ref()
        .or(interaction_layout.as_ref())
        .map_or(1, |layout| layout.lines.len());
    let input_rows = requested_input_rows
        .min(max_input_rows)
        .min(max_editor_content);
    let (_prompt_scroll, hidden_above, hidden_below) =
        prompt_layout.as_ref().map_or((0, 0, 0), |layout| {
            let scroll = layout
                .cursor_row
                .saturating_sub(input_rows.saturating_sub(1));
            (
                scroll,
                scroll,
                layout.lines.len().saturating_sub(scroll + input_rows),
            )
        });
    let requested_autocomplete_rows = if editing_prompt {
        app.prompt_autocomplete_menu.as_ref().map_or(0, |menu| {
            let visible_items = menu.items.len().min(app.autocomplete_max_visible.max(1));
            let scroll_row = usize::from(menu.items.len() > visible_items);
            visible_items + scroll_row
        })
    } else {
        0
    };
    let autocomplete_rows =
        requested_autocomplete_rows.min(max_editor_content.saturating_sub(input_rows));
    // The queued-message area sits between the status row and the editor's top border, so its rows
    // come out of the transcript the same way the input and autocomplete rows do.
    let pending_lines = tabs
        .get(active_tab)
        .and_then(|tab| tab.queue_control.as_ref())
        .map(|queue| queue.snapshot())
        .map_or_else(
            || {
                widgets::composer::pending_rows(
                    app,
                    &app.remote_queue_steering,
                    &app.remote_queue_follow_up,
                    safe_width,
                )
            },
            |queued| {
                widgets::composer::pending_rows(
                    app,
                    &queued.steering,
                    &queued.follow_up,
                    safe_width,
                )
            },
        );
    let pending_rows = pending_lines.len();
    let editor_top_row =
        editor_bottom_row.saturating_sub(input_rows + autocomplete_rows + 1 + pending_rows);
    let pending_start_row = editor_top_row.saturating_sub(pending_rows);
    let editor_content_start = editor_top_row.saturating_add(1);
    let status_row = pending_start_row.saturating_sub(1);
    let chat_bottom_row = status_row.saturating_sub(1);
    // The tab strip is the only pinned row. Everything between it and the dock is one document
    // that scrolls, so the header rows and the progress summary scroll away with the history.
    let transcript_start = 1usize;
    let keymap = app.keymap.current();
    let (tab_strip, tab_hits) =
        widgets::tab_strip::tab_strip(tabs, active_tab, safe_width, app.spinner_frame);
    paint_line(frame, 0, tab_strip);
    let mut document_prefix = widgets::header::header(app);
    document_prefix.push(widgets::progress::progress_summary(app));
    if app.show_progress_details && !app.show_todos && !app.show_goal {
        let panel_lines = widgets::progress::progress_panel(app);
        if !panel_lines.is_empty() {
            document_prefix.extend(panel_lines);
            document_prefix.push(rule_row(safe_width));
        }
    }
    let output_rows = chat_bottom_row.saturating_sub(transcript_start).max(1);

    let base_lines = if let Some(panel) = &app.durable_panel {
        Some(render_durable_panel(panel))
    } else {
        app.access_panel.as_ref().map(render_access_panel)
    };
    let overlay =
        widgets::overlays::transcript_overlay(app, output_width.min(usize::from(u16::MAX)) as u16);
    // An open access or durable panel takes precedence over the TODO panel; input handling keeps
    // both combinations unreachable today.
    let todos_body = app.show_todos && app.durable_panel.is_none();
    let goal_body = app.show_goal && app.durable_panel.is_none() && !todos_body;
    let hits = if let Some(base_lines) = base_lines {
        let mut content = base_lines;
        widgets::text::append_rows(&mut content, &overlay);
        let lines = TranscriptLines::from_text(
            document_prefix,
            widgets::text::wrap_lines(&content, output_width),
        );
        draw_transcript_lines(
            frame,
            app,
            &lines,
            None,
            TranscriptWindow {
                start_row: transcript_start,
                rows: output_rows,
                left_pad: output_padding,
                image_protocol,
                selectable: false,
            },
        )
    } else if todos_body {
        let lines = TranscriptLines::from_text(
            document_prefix,
            widgets::text::wrap_lines(&render_todos_panel(app), output_width),
        );
        draw_transcript_lines(
            frame,
            app,
            &lines,
            None,
            TranscriptWindow {
                start_row: transcript_start,
                rows: output_rows,
                left_pad: output_padding,
                image_protocol,
                selectable: false,
            },
        )
    } else if goal_body {
        let lines = TranscriptLines::from_text(
            document_prefix,
            widgets::text::wrap_lines(&render_goal_panel(app), output_width),
        );
        draw_transcript_lines(
            frame,
            app,
            &lines,
            None,
            TranscriptWindow {
                start_row: transcript_start,
                rows: output_rows,
                left_pad: output_padding,
                image_protocol,
                selectable: false,
            },
        )
    } else {
        let tool_details_key = keymap.display_keys(keymap::TOOLS_EXPAND);
        let request = TranscriptRenderRequest {
            expanded: &app.expanded_tool_details,
            all_tool_details_expanded: app.all_tool_details_expanded,
            focused: app.focused_tool_detail_id(),
            width: output_width,
            workspace_root: app.workspace_root.as_deref(),
            hide_thinking: !app.show_thinking_blocks,
            toggled_thinking: &app.toggled_thinking_runs,
            tool_details_key: &tool_details_key,
        };
        let mut rows = TranscriptHitRows::default();
        app.transcript.with_rendered(&request, |rendered| {
            let overlay_lines = overlay_lines(&overlay, output_width);
            let lines = TranscriptLines::with_cached(document_prefix, rendered, overlay_lines);
            rows = draw_transcript_lines(
                frame,
                app,
                &lines,
                Some(rendered),
                TranscriptWindow {
                    start_row: transcript_start,
                    rows: output_rows,
                    left_pad: output_padding,
                    image_protocol,
                    selectable: !app.transcript_overlay_blocks_selection(),
                },
            );
        });
        rows
    };
    let tool_detail_rows = hits.tool_details;
    let thinking_run_rows = hits.thinking_runs;
    let images = hits.images;
    let transcript_rows = hits.transcript;
    let transcript_text = hits.document_text;
    let user_prompt_rows = hits.user_prompts;
    let selection_expired = hits.selection_expired;
    if chat_bottom_row > transcript_start {
        paint_line(frame, chat_bottom_row, rule_row(safe_width));
    }

    if status_row > transcript_start {
        paint_line(
            frame,
            status_row,
            widgets::status::status_line(app, tabs, active_tab, safe_width),
        );
    }

    for (offset, line) in pending_lines.into_iter().enumerate() {
        paint_line(frame, pending_start_row.saturating_add(offset), line);
    }

    paint_line(
        frame,
        editor_top_row,
        widgets::composer::editor_top_border(app, safe_width, hidden_above),
    );
    paint_line(
        frame,
        editor_bottom_row,
        widgets::composer::editor_bottom_border(app, safe_width, hidden_below),
    );

    let input_row = editor_content_start;
    for row in 0..input_rows {
        paint_line(
            frame,
            editor_content_start.saturating_add(row),
            widgets::text::EMPTY_LINE.clone(),
        );
    }
    if let Some(hint) = widgets::composer::hint_row(app) {
        paint_line(frame, input_row, hint);
    } else {
        match app.state {
            RunState::Editing | RunState::Running => {
                if let Some(layout) = &prompt_layout {
                    let rows =
                        widgets::composer::prompt_rows(layout, input_rows, prompt_input_width);
                    for (offset, line) in widgets::composer::pad_rows_left(rows, editor_padding)
                        .into_iter()
                        .enumerate()
                    {
                        paint_line(frame, editor_content_start.saturating_add(offset), line);
                    }
                }
            }
            RunState::AwaitingInteraction => {
                if let Some(layout) = &interaction_layout {
                    let rows = widgets::composer::interaction_rows(
                        layout,
                        input_rows,
                        interaction_input_width,
                    );
                    for (offset, line) in widgets::composer::pad_rows_left(rows, editor_padding)
                        .into_iter()
                        .enumerate()
                    {
                        paint_line(frame, editor_content_start.saturating_add(offset), line);
                    }
                }
            }
            _ => {}
        }
    }
    for (offset, line) in widgets::composer::autocomplete_rows(app, autocomplete_rows, safe_width)
        .into_iter()
        .enumerate()
    {
        paint_line(
            frame,
            editor_content_start
                .saturating_add(input_rows)
                .saturating_add(offset),
            line,
        );
    }
    if footer_rows > 0 {
        let lines = widgets::footer::footer_lines(app, tabs, active_tab, safe_width);
        let first_visible = lines.len().saturating_sub(footer_rows);
        for (offset, line) in lines.into_iter().skip(first_visible).enumerate() {
            paint_line(frame, footer_start_row.saturating_add(offset), line);
        }
    }
    DrawnRows {
        tool_details: tool_detail_rows,
        thinking_runs: thinking_run_rows,
        images,
        tabs: tab_hits,
        transcript: transcript_rows,
        painted_rows: output_rows,
        document_rows: hits.document_rows,
        transcript_text,
        user_prompt_rows,
        selection_expired,
    }
}

#[derive(Clone, Copy)]
enum TranscriptMarkerKind {
    Tool,
    Image,
    MarkdownStart,
    MarkdownEnd,
    ThemeStyle,
    ThinkingStart,
    ThinkingEnd,
}

/// Appends one transcript segment to the atom being parsed.
///
/// A markdown segment renders its rows here; the surrounding theme-style markers carry the colours
/// the block adds to them.
fn append_transcript_segment(
    atom: &mut TranscriptAtom,
    text: &str,
    markdown_enabled: bool,
    layout: &mut MarkdownLayout,
    width: usize,
) {
    if markdown_enabled {
        let rows = widgets::markdown::markdown_lines(text, layout, width);
        let mut content = rows.lines;
        if rows.ends_with_newline {
            if content.is_empty() {
                content.push(Line::default());
            }
            content.push(Line::default());
        }
        atom.append(&content);
    } else {
        atom.append(&widgets::text::raw_rows(text));
    }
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
    ModelPicker,
    Prompt,
    Interaction,
    Ignored,
}

fn bracketed_paste_target(app: &App) -> BracketedPasteTarget {
    if app.login.is_some() {
        return BracketedPasteTarget::Login;
    }
    if app.model_picker.is_some() {
        return BracketedPasteTarget::ModelPicker;
    }
    if app.access_panel.is_some()
        || app.theme_picker.is_some()
        || app.thinking_picker.is_some()
        || app.session_picker.is_some()
        || app.settings_picker.is_some()
        || app.branch_picker.is_some()
        || app.scoped_models_editor.is_some()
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
        BracketedPasteTarget::ModelPicker => {
            let pasted = normalize_bracketed_paste(text).replace('\n', " ");
            if let Some(picker) = app.model_picker.as_mut() {
                picker.query.push_str(&pasted);
                picker.selected = 0;
            }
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
    store: &SessionStore,
    id: SessionId,
) -> Result<()> {
    if args.provider.is_some()
        || args.model.is_some()
        || args.api.is_some()
        || env::var_os("VANORA_PROVIDER").is_some()
    {
        return Ok(());
    }

    let snapshot = store
        .load(id)
        .with_context(|| format!("load session {id} model selection"))?;
    let Some(selection) = vanora_core::persisted_model_selection(&snapshot)? else {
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
mod tests {
    use super::*;

    fn bash_detail(command: &str) -> ToolCallDetails {
        ToolCallDetails {
            name: "bash".to_owned(),
            input: json!({ "command": command }),
            output: None,
            preview_details: None,
            result_details: None,
            finished: true,
            output_truncated: false,
            image_previews: Vec::new(),
            is_error: false,
            duration_ms: None,
        }
    }

    #[test]
    fn default_model_setting_splits_provider_and_model() {
        assert_eq!(
            default_model_identity("openai/gpt-6.1-sol"),
            Some((Some("openai"), "gpt-6.1-sol"))
        );
        assert_eq!(
            default_model_identity("openrouter/moonshotai/kimi-k2.7-code"),
            Some((Some("openrouter"), "moonshotai/kimi-k2.7-code")),
            "the provider is only the part before the first slash"
        );
        assert_eq!(
            default_model_identity("gpt-6.1-sol"),
            Some((None, "gpt-6.1-sol")),
            "a bare model ID keeps Pi's provider choice"
        );
        assert_eq!(default_model_identity("  "), None);
        assert_eq!(default_model_identity("openai/"), None);
        assert_eq!(default_model_identity("/gpt-6.1-sol"), None);
    }

    #[test]
    fn model_scope_patterns_split_on_commas_and_trim() {
        assert_eq!(
            split_model_patterns(" openai/gpt-5 , anthropic/*,,"),
            vec!["openai/gpt-5".to_owned(), "anthropic/*".to_owned()]
        );
        assert!(split_model_patterns(" , ").is_empty());
    }

    #[test]
    fn bash_call_summary_uses_dollar_prompt() {
        let detail = bash_detail("printf 'hello'");

        assert_eq!(tool_call_summary(&detail, None), "$ printf 'hello'");
    }

    fn init_test_theme() {
        use std::sync::Once;
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            let _ = theme::initialize(Some("dark"));
        });
    }

    fn strip_terminal_sequences(text: &str) -> String {
        let mut stripped = String::new();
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
            stripped.push_str(grapheme);
            cursor += grapheme.len();
        }
        stripped
    }

    #[test]
    fn wrap_text_uses_word_boundaries_and_drops_wrap_spaces() {
        assert_eq!(wrap_text("alpha beta gamma", 10), ["alpha beta", "gamma"]);
        assert_eq!(wrap_text("one two three", 7), ["one two", "three"]);
        assert!(
            wrap_text("alpha beta gamma", 10)
                .iter()
                .all(|line| !line.ends_with(' '))
        );
    }

    #[test]
    fn wrap_text_breaks_cjk_graphemes_within_width() {
        let wrapped = wrap_text("日本語の文章です", 5);
        for line in &wrapped {
            assert!(display_width(line) <= 5, "line {line:?} exceeds width");
        }
        assert_eq!(wrapped.concat(), "日本語の文章です");
    }

    #[test]
    fn wrap_text_reopens_ansi_styles_on_continuation_lines() {
        let wrapped = wrap_text("\x1b[31mhello world\x1b[0m", 6);
        assert_eq!(wrapped.len(), 2);
        assert_eq!(wrapped[0], "\x1b[31mhello");
        assert_eq!(wrapped[1], "\x1b[31mworld\x1b[0m");
    }

    #[test]
    fn wrap_text_closes_and_reopens_osc8_links() {
        let link = "\x1b]8;;https://example.com\x1b\\click here\x1b]8;;\x1b\\";
        let wrapped = wrap_text(link, 6);
        assert_eq!(wrapped.len(), 2);
        assert!(wrapped[0].starts_with("\x1b]8;;https://example.com\x1b\\click"));
        assert!(wrapped[0].ends_with("\x1b]8;;\x1b\\"));
        assert!(wrapped[1].starts_with("\x1b]8;;https://example.com\x1b\\here"));
        assert!(wrapped[1].ends_with("\x1b]8;;\x1b\\"));
    }

    #[test]
    fn truncate_to_width_preserves_ansi_and_adds_ellipsis() {
        let truncated = truncate_to_width("\x1b[31mabcdef\x1b[0m", 4, "…", false);
        assert_eq!(display_width(&truncated), 4);
        assert_eq!(strip_terminal_sequences(&truncated), "abc…");
    }

    #[test]
    fn visible_width_handles_ansi_cjk_tabs_and_emoji() {
        assert_eq!(display_width("\x1b[31m日本\x1b[0m"), 4);
        assert_eq!(display_width("a\tb"), 5);
        assert_eq!(display_width("😀"), 2);
        assert_eq!(
            display_width("\x1b]8;;https://example.com\x1b\\x\x1b]8;;\x1b\\"),
            1
        );
    }

    fn tool_detail(name: &str, input: Value) -> ToolCallDetails {
        ToolCallDetails {
            name: name.to_owned(),
            input,
            output: None,
            preview_details: None,
            result_details: None,
            finished: true,
            output_truncated: false,
            image_previews: Vec::new(),
            is_error: false,
            duration_ms: None,
        }
    }

    #[test]
    fn pi_tool_call_summaries_render_paths_patterns_and_limits() {
        assert_eq!(
            tool_call_summary(
                &tool_detail(
                    "find",
                    json!({"pattern": "*.rs", "path": "src", "limit": 20})
                ),
                None
            ),
            "find *.rs in src (limit 20)"
        );
        assert_eq!(
            tool_call_summary(&tool_detail("find", json!({"pattern": "*.rs"})), None),
            "find *.rs in ."
        );
        assert_eq!(
            tool_call_summary(
                &tool_detail(
                    "grep",
                    json!({"pattern": "fn main", "path": "crates", "glob": "*.rs", "limit": 10})
                ),
                None
            ),
            "grep /fn main/ in crates (*.rs) limit 10"
        );
        assert_eq!(
            tool_call_summary(
                &tool_detail("ls", json!({"path": "docs", "limit": 50})),
                None
            ),
            "ls docs (limit 50)"
        );
        assert_eq!(
            tool_call_summary(
                &tool_detail("write", json!({"path": "out.txt", "content": "hi"})),
                None
            ),
            "write out.txt"
        );
    }

    #[test]
    fn remapped_shortcuts_dispatch_through_the_keymap() {
        let mut app = test_app();
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('o'), KeyModifiers::CONTROL), 80),
            Action::ToggleToolDetails
        ));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('t'), KeyModifiers::CONTROL), 80),
            Action::ToggleThinkingBlocks
        ));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('x'), KeyModifiers::CONTROL), 80),
            Action::CopyLastMessage
        ));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('s'), KeyModifiers::CONTROL), 80),
            Action::SaveThinkingLevel
        ));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('g'), KeyModifiers::CONTROL), 80),
            Action::ExternalEditor
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                key(
                    KeyCode::Char('A'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                80
            ),
            Action::ToggleAccess
        ));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('o'), KeyModifiers::ALT), 80),
            Action::ToggleProgressDetails
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                key(
                    KeyCode::Char('N'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                80
            ),
            Action::NewTab
        ));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Tab, KeyModifiers::CONTROL), 80),
            Action::NextTab
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                key(
                    KeyCode::BackTab,
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                80
            ),
            Action::PreviousTab
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                key(
                    KeyCode::Char('W'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                80
            ),
            Action::CloseTab
        ));
    }

    #[test]
    fn alt_screen_scroll_actions_step_by_the_painted_transcript_rows() {
        let mut app = test_app();
        app.transcript_rows = 12;
        let key = |code, modifiers| KeyEvent::new(code, modifiers);

        assert!(matches!(
            handle_key(&mut app, key(KeyCode::PageUp, KeyModifiers::NONE), 80),
            Action::None
        ));
        assert_eq!(
            app.scroll_from_bottom, 12,
            "a page step scrolls one screenful"
        );
        handle_key(&mut app, key(KeyCode::PageDown, KeyModifiers::NONE), 80);
        assert_eq!(app.scroll_from_bottom, 0);
        handle_key(&mut app, key(KeyCode::PageDown, KeyModifiers::NONE), 80);
        assert_eq!(
            app.scroll_from_bottom, 0,
            "scrolling below the latest row stays at the bottom"
        );

        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Home, KeyModifiers::CONTROL), 80),
            Action::None
        ));
        assert_eq!(app.scroll_from_bottom, usize::MAX);
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::End, KeyModifiers::CONTROL), 80),
            Action::None
        ));
        assert_eq!(app.scroll_from_bottom, 0);
    }

    #[test]
    fn transcript_prompt_rows_mark_the_first_band_row_of_each_user_message() {
        init_test_theme();
        let width = 20u16;
        let mut transcript = Transcript::default();
        append_user_transcript_message(
            &mut transcript,
            "first prompt long enough to wrap across several transcript rows",
            "",
        );
        transcript.begin_markdown();
        transcript.push_str("first reply\n");
        transcript.end_markdown();
        append_user_transcript_message(&mut transcript, "second prompt", "");
        transcript.begin_markdown();
        transcript.push_str("second reply\n");
        transcript.end_markdown();

        let app = test_app();
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, 40)).expect("test terminal");
        let mut frame = terminal.get_frame();
        let request = TranscriptRenderRequest {
            expanded: &app.expanded_tool_details,
            all_tool_details_expanded: app.all_tool_details_expanded,
            focused: None,
            width: usize::from(width),
            workspace_root: None,
            hide_thinking: false,
            toggled_thinking: &app.toggled_thinking_runs,
            tool_details_key: "Ctrl+O",
        };
        let (bands, rows, hits) = transcript.with_rendered(&request, |rendered| {
            let bands = (0..rendered.line_count())
                .map(|index| rendered.line_is_band(index))
                .collect::<Vec<_>>();
            let rows = (0..rendered.line_count())
                .map(|index| line_text(rendered.line(index)))
                .collect::<Vec<_>>();
            let lines = TranscriptLines::with_cached(
                vec![text::line(vec![text::plain("header")])],
                rendered,
                Vec::new(),
            );
            let hits = draw_transcript_lines(
                &mut frame,
                &app,
                &lines,
                Some(rendered),
                TranscriptWindow {
                    start_row: 0,
                    rows: 40,
                    left_pad: 0,
                    image_protocol: ImageProtocol::Off,
                    selectable: true,
                },
            );
            (bands, rows, hits)
        });

        // The window opens on one document row of its own, so a prompt row is that row past the
        // cached line the band starts on.
        let message_row = |needle: &str| {
            rows.iter()
                .position(|row| row.contains(needle))
                .expect("the message row is rendered")
        };
        let first = message_row("first prompt");
        let second = message_row("second prompt");
        assert_eq!(
            hits.user_prompts,
            vec![first, second],
            "one prompt row per user message starts on its top padding row, in document rows"
        );
        assert!(
            bands[first - 1] && bands[second - 1],
            "both messages open with a blank band row above the text"
        );
        assert!(
            bands[first + 1..second].iter().any(|band| *band),
            "the first message's band covers more rows than the row it reports"
        );
        assert!(
            !bands[second - 2],
            "the reply between the messages is out of the band"
        );
    }

    #[test]
    fn alt_screen_prompt_jumps_centre_the_previous_and_next_prompt() {
        let mut app = test_app();
        app.transcript_rows = 10;
        app.last_transcript_text = (0..40).map(|row| format!("row {row}")).collect();
        app.last_user_prompt_rows = vec![2, 15, 28];
        let up = || KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL);
        let down = || KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL);

        assert!(matches!(handle_key(&mut app, up(), 80), Action::None));
        assert_eq!(
            app.scroll_from_bottom, 6,
            "the prompt above the window middle (row 34) is row 28, centred"
        );
        assert!(matches!(handle_key(&mut app, down(), 80), Action::None));
        assert_eq!(
            app.scroll_from_bottom, 6,
            "the last prompt has no successor, so the offset stays"
        );
        handle_key(&mut app, up(), 80);
        assert_eq!(app.scroll_from_bottom, 19, "row 15 is the prompt above");
        handle_key(&mut app, down(), 80);
        assert_eq!(app.scroll_from_bottom, 6, "row 28 is the prompt below");
        handle_key(&mut app, up(), 80);
        handle_key(&mut app, up(), 80);
        assert_eq!(
            app.scroll_from_bottom, 32,
            "row 2 cannot be centred, so the window stops at the document start"
        );
        handle_key(&mut app, up(), 80);
        assert_eq!(
            app.scroll_from_bottom, 32,
            "the first prompt has no predecessor, so the offset stays"
        );
        handle_key(&mut app, down(), 80);
        assert_eq!(app.scroll_from_bottom, 19, "the walk turns around");
    }

    #[test]
    fn an_open_interaction_keeps_prompt_jump_keys_off_the_transcript() {
        let mut app = test_app();
        app.transcript_rows = 10;
        app.last_transcript_text = (0..40).map(|row| format!("row {row}")).collect();
        app.last_user_prompt_rows = vec![2, 15, 28];
        app.scroll_from_bottom = 4;
        app.state = RunState::AwaitingInteraction;
        app.pending_interactions.push_back(question_interaction());

        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL),
                80
            ),
            Action::None
        ));
        assert_eq!(
            app.scroll_from_bottom, 4,
            "the interaction owns Ctrl+Up, not the transcript"
        );
    }

    #[test]
    fn alt_screen_line_and_half_page_steps_follow_user_bindings() {
        let path = std::env::temp_dir().join(format!(
            "vanora-tui-alt-screen-scroll-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(
            &path,
            r#"{"tui.altScreen.lineUp":"alt+k","tui.altScreen.halfPageDown":"alt+j"}"#,
        )
        .unwrap();
        let mut app = test_app();
        app.keymap = keymap::KeymapCell::new(Some(path.clone()));
        app.transcript_rows = 9;
        app.scroll_from_bottom = 5;

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::ALT),
            80,
        );
        assert_eq!(app.scroll_from_bottom, 6, "a line step moves one row");
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT),
            80,
        );
        assert_eq!(
            app.scroll_from_bottom, 2,
            "a half page step moves half the painted rows"
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn open_panels_and_interactions_keep_page_keys_off_the_transcript() {
        let page_up = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);

        let mut todos = test_app();
        todos.transcript_rows = 12;
        todos.show_todos = true;
        handle_key(&mut todos, page_up, 80);
        assert_eq!(todos.scroll_from_bottom, 0, "the TODO panel owns PageUp");
        assert_eq!(todos.todos_scroll_from_bottom, 5);

        let mut interaction = test_app();
        interaction.transcript_rows = 12;
        interaction.state = RunState::AwaitingInteraction;
        handle_key(&mut interaction, page_up, 80);
        assert_eq!(
            interaction.scroll_from_bottom, 0,
            "an open interaction owns PageUp"
        );
    }

    #[test]
    fn alt_enter_and_alt_up_use_queue_actions_while_running() {
        let mut app = test_app();
        app.state = RunState::Running;
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
                80
            ),
            Action::QueueFollowUp
        ));
        assert!(matches!(
            handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), 80),
            Action::Dequeue
        ));
    }

    #[test]
    fn user_keybinding_override_changes_dispatch() {
        let path = std::env::temp_dir().join(format!(
            "vanora-tui-keymap-dispatch-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, r#"{"app.tools.expand":"ctrl+n"}"#).unwrap();
        let mut app = test_app();
        app.keymap = keymap::KeymapCell::new(Some(path.clone()));
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
                80
            ),
            Action::ToggleToolDetails
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
                80
            ),
            Action::None
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn retry_status_counts_down_and_clears_at_the_deadline() {
        let mut app = test_app();
        app.start_retry_status(2, 3, 2_500);
        let retry = app.retry_status.expect("the retry countdown is tracked");
        assert_eq!(app.status, "Retrying (2/3) in 3s… · Esc cancel");

        assert!(app.refresh_retry_status(retry.deadline - Duration::from_millis(2_000)));
        assert_eq!(app.status, "Retrying (2/3) in 1s… · Esc cancel");
        assert!(
            !app.refresh_retry_status(retry.deadline - Duration::from_millis(1_900)),
            "the status row is only repainted when the remaining second changes"
        );

        assert!(app.refresh_retry_status(retry.deadline));
        assert!(
            app.retry_status.is_none(),
            "the countdown is dropped at zero"
        );
        assert_eq!(app.status, "Retrying (2/3)…");

        app.start_retry_status(1, 3, 1_000);
        app.clear_retry_status();
        assert!(app.retry_status.is_none());
    }

    #[test]
    fn ctrl_o_expands_all_tool_output_and_collapses_it_again() {
        init_test_theme();
        let mut app = test_app();
        let mut transcript = Transcript::default();
        push_tool_call(
            &mut transcript,
            "call-1",
            "one",
            "line one\nline two\nline three\nfourth output line\n",
        );
        push_tool_call(&mut transcript, "call-2", "two", "second tool output\n");
        app.transcript = transcript;

        app.toggle_all_tool_details();
        assert!(app.all_tool_details_expanded);
        assert_eq!(
            app.status,
            "Tool output: expanded · Ctrl+O to collapse · F4 browse calls"
        );
        let expanded_request = TranscriptRenderRequest {
            expanded: &app.expanded_tool_details,
            all_tool_details_expanded: app.all_tool_details_expanded,
            focused: None,
            width: 80,
            workspace_root: None,
            hide_thinking: false,
            toggled_thinking: &app.toggled_thinking_runs,
            tool_details_key: "Ctrl+O",
        };
        let expanded = app.transcript.with_rendered(&expanded_request, |rendered| {
            (0..rendered.line_count())
                .map(|index| line_text(rendered.line(index)))
                .collect::<Vec<_>>()
                .join("\n")
        });
        assert!(expanded.contains("fourth output line"));

        app.toggle_all_tool_details();
        assert!(!app.all_tool_details_expanded);
        assert_eq!(
            app.status,
            "Tool output: collapsed · Ctrl+O to expand · F4 browse calls"
        );
        let collapsed_request = TranscriptRenderRequest {
            expanded: &app.expanded_tool_details,
            all_tool_details_expanded: app.all_tool_details_expanded,
            focused: None,
            width: 80,
            workspace_root: None,
            hide_thinking: false,
            toggled_thinking: &app.toggled_thinking_runs,
            tool_details_key: "Ctrl+O",
        };
        let collapsed = app
            .transcript
            .with_rendered(&collapsed_request, |rendered| {
                (0..rendered.line_count())
                    .map(|index| line_text(rendered.line(index)))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        assert!(!collapsed.contains("fourth output line"));
    }

    #[test]
    fn thinking_blocks_can_be_hidden_in_the_rendered_transcript() {
        init_test_theme();
        let mut transcript = Transcript::default();
        transcript.push_str("before\n");
        transcript.begin_theme_style("thinkingText", None);
        transcript.begin_thinking();
        transcript.push_str("private reasoning\n");
        transcript.end_thinking();
        transcript.end_theme_style();
        transcript.push_str("after\n");

        let expanded = HashSet::new();
        let toggled = HashSet::new();
        let (shown, _, _) = transcript.render(&expanded, None, 80, None, false, &toggled, "Ctrl+O");
        assert!(shown.contains("private reasoning"));
        assert!(!shown.contains("Thinking…"));
        assert!(!shown.contains("[thinking]"));
        assert!(!shown.contains("[/thinking]"));
        assert!(shown.contains("before"));
        assert!(shown.contains("after"));

        let (hidden, _, _) = transcript.render(&expanded, None, 80, None, true, &toggled, "Ctrl+O");
        assert!(!hidden.contains("private reasoning"));
        assert!(!hidden.contains("[thinking]"));
        assert!(!hidden.contains("[/thinking]"));
        assert!(hidden.contains("Thinking…"));
        assert!(hidden.contains("before"));
        assert!(hidden.contains("after"));
    }

    fn push_thinking_run(transcript: &mut Transcript, reasoning: &str) {
        transcript.begin_theme_style("thinkingText", None);
        transcript.begin_thinking();
        transcript.push_str(reasoning);
        transcript.push_str("\n\n");
        transcript.end_thinking();
        transcript.end_theme_style();
    }

    #[test]
    fn clicking_a_thinking_run_flips_it_against_the_global_default() {
        init_test_theme();
        let mut transcript = Transcript::default();
        transcript.push_str("before\n");
        push_thinking_run(&mut transcript, "first reasoning");
        push_thinking_run(&mut transcript, "second reasoning");
        transcript.push_str("after\n");

        let expanded = HashSet::new();
        let mut toggled = HashSet::new();
        toggled.insert(0usize);

        // Shown by default: the toggled run is the only collapsed one.
        let (shown, _, _) = transcript.render(&expanded, None, 80, None, false, &toggled, "Ctrl+O");
        assert_eq!(shown.matches("Thinking…").count(), 1);
        assert!(!shown.contains("first reasoning"));
        assert!(shown.contains("second reasoning"));
        let (rows, collapsed_hits) = thinking_rows(&transcript, false, &toggled);
        assert_eq!(
            collapsed_hits.iter().filter(|(run, _)| *run == 0).count(),
            1,
            "a collapsed run is one clickable row"
        );
        assert_eq!(
            collapsed_hits.iter().filter(|(run, _)| *run == 1).count(),
            2,
            "an expanded run reports its content row and the blank row the previous theme reset \
             joins it to"
        );
        let label = rows
            .iter()
            .find(|row| {
                row.spans
                    .iter()
                    .any(|span| span.content.as_ref() == "Thinking…")
            })
            .expect("the collapsed run paints its label");
        let label_style = label
            .spans
            .last()
            .expect("the collapsed row carries its label span")
            .style;
        assert!(
            label_style
                .add_modifier
                .contains(ratatui::style::Modifier::ITALIC),
            "the collapsed label is italic"
        );
        assert_eq!(
            label_style.fg,
            crate::theme::style(Some("thinkingText"), None).fg,
            "the collapsed label keeps the thinkingText colour"
        );

        // Hidden by default: the same toggle expands the run instead.
        let (hidden, _, _) = transcript.render(&expanded, None, 80, None, true, &toggled, "Ctrl+O");
        assert_eq!(hidden.matches("Thinking…").count(), 1);
        assert!(hidden.contains("first reasoning"));
        assert!(!hidden.contains("second reasoning"));
    }

    /// The painted rows and the thinking click targets of `transcript` for one thinking key.
    fn thinking_rows(
        transcript: &Transcript,
        hide_thinking: bool,
        toggled: &HashSet<usize>,
    ) -> (Vec<Line<'static>>, Vec<(usize, usize)>) {
        transcript.with_rendered(
            &TranscriptRenderRequest {
                expanded: &HashSet::new(),
                all_tool_details_expanded: false,
                focused: None,
                width: 80,
                workspace_root: None,
                hide_thinking,
                toggled_thinking: toggled,
                tool_details_key: "Ctrl+O",
            },
            |rendered| {
                let rows = (0..rendered.line_count())
                    .map(|index| rendered.line(index).clone())
                    .collect::<Vec<_>>();
                (rows, rendered.thinking_hit_lines().to_vec())
            },
        )
    }

    /// The ANSI predecessor of `append_transcript_segment`; only this oracle renders strings.
    fn legacy_append_transcript_segment(
        rendered: &mut String,
        text: &str,
        markdown_enabled: bool,
        layout: &mut MarkdownLayout,
        width: usize,
    ) {
        if markdown_enabled {
            let rows = widgets::markdown::markdown_lines(text, layout, width);
            rendered.push_str(&crate::widgets::text::to_ansi(&rows.lines));
            if rows.ends_with_newline {
                rendered.push('\n');
            }
        } else {
            rendered.push_str(text);
        }
    }

    /// The ANSI predecessor of `append_markdown_closer`; only this oracle renders strings.
    fn legacy_append_markdown_closer(
        rendered: &mut String,
        layout: &MarkdownLayout,
        accumulated_ends_with_newline: bool,
    ) {
        let mut lines = Vec::new();
        widgets::markdown::close_layout(&mut lines, layout, accumulated_ends_with_newline);
        rendered.push_str(&crate::widgets::text::to_ansi(&lines));
    }

    /// The ANSI predecessor of the collapsed reasoning row: the label plus its newline.
    fn legacy_collapsed_thinking_row() -> String {
        let mut row = crate::widgets::text::to_ansi(&[crate::widgets::text::thinking_label()]);
        row.push('\n');
        row
    }

    /// The ANSI predecessor of the block band flags: the byte ranges of `rendered` the band paints.
    fn legacy_push_band_range(ranges: &mut Vec<std::ops::Range<usize>>, start: usize, end: usize) {
        match ranges.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => ranges.push(start..end),
        }
    }

    /// Whether the logical line at `start..start + len` of `rendered` is in the band.
    ///
    /// The range is widened by one byte so a blank line still counts: it belongs to the band when
    /// the band painted the newline that opened it.
    fn legacy_paints_band(ranges: &[std::ops::Range<usize>], start: usize, len: usize) -> bool {
        let end = start + len.max(1);
        ranges
            .iter()
            .any(|range| range.start < end && start < range.end)
    }

    /// What the pre-cache single-pass renderer produces.
    struct LegacyRender {
        rendered: String,
        focused_detail_offset: Option<usize>,
        tool_detail_offsets: Vec<(u64, usize)>,
        /// Byte ranges of `rendered` that the user message band paints.
        band_ranges: Vec<std::ops::Range<usize>>,
    }

    impl LegacyRender {
        /// The rows the rendered text wraps into, with the user message band painted.
        ///
        /// The rows are wrapped one logical line at a time with the carried style, like the block
        /// renderer wraps them, so every row keeps the line's band.
        fn rows(&self, width: usize) -> Vec<String> {
            let width = width.max(1);
            let band = theme::style_start(None, Some(USER_MESSAGE_BACKGROUND_TOKEN));
            let normalized = self.rendered.replace("\r\n", "\n").replace('\r', "\n");
            let mut rows = Vec::new();
            let mut tracker = AnsiStyleTracker::default();
            let mut line_start = 0;
            for line in normalized.split('\n') {
                let prefix = if rows.is_empty() {
                    String::new()
                } else {
                    tracker.active_codes()
                };
                let in_band = legacy_paints_band(&self.band_ranges, line_start, line.len());
                for row in wrap_text(&format!("{prefix}{line}"), width) {
                    rows.push(match (&band, in_band) {
                        (Some(sequence), true) => band_row_ansi(&row, sequence, width),
                        _ => row,
                    });
                }
                update_style_tracker_from_text(line, &mut tracker);
                line_start += line.len() + 1;
            }
            rows
        }
    }

    /// The pre-cache single-pass renderer, kept as the reference the block cache must match.
    #[allow(clippy::too_many_arguments)] // Mirrors the renderer's inputs; test-only oracle.
    fn legacy_render_transcript(
        transcript: &Transcript,
        expanded_details: &HashSet<u64>,
        focused_detail: Option<u64>,
        width: usize,
        workspace_root: Option<&Path>,
        hide_thinking: bool,
        toggled_thinking: &HashSet<usize>,
        tool_details_key: &str,
    ) -> LegacyRender {
        let mut thinking_run = 0usize;
        let mut rendered = String::with_capacity(transcript.text.len());
        let mut focused_detail_offset = None;
        let mut tool_detail_offsets = Vec::new();
        let mut band_ranges = Vec::new();
        let mut band_start = None;
        let mut markdown = MarkdownLayout::default();
        let mut in_markdown = false;
        let mut rest = transcript.text.as_str();
        loop {
            let mut next_position = None;
            for (marker, kind) in [
                (TOOL_DETAIL_MARKER_PREFIX, TranscriptMarkerKind::Tool),
                (MARKDOWN_START_MARKER, TranscriptMarkerKind::MarkdownStart),
                (MARKDOWN_END_MARKER, TranscriptMarkerKind::MarkdownEnd),
                (TRANSCRIPT_IMAGE_MARKER_PREFIX, TranscriptMarkerKind::Image),
                (
                    TRANSCRIPT_THEME_STYLE_MARKER_PREFIX,
                    TranscriptMarkerKind::ThemeStyle,
                ),
                (THINKING_START_MARKER, TranscriptMarkerKind::ThinkingStart),
                (THINKING_END_MARKER, TranscriptMarkerKind::ThinkingEnd),
            ] {
                if let Some(position) = rest.find(marker)
                    && next_position.is_none_or(|(best, _)| position < best)
                {
                    next_position = Some((position, kind));
                }
            }
            let Some((marker_start, marker_kind)) = next_position else {
                legacy_append_transcript_segment(
                    &mut rendered,
                    rest,
                    in_markdown,
                    &mut markdown,
                    width,
                );
                break;
            };

            legacy_append_transcript_segment(
                &mut rendered,
                &rest[..marker_start],
                in_markdown,
                &mut markdown,
                width,
            );
            rest = &rest[marker_start..];

            match marker_kind {
                TranscriptMarkerKind::MarkdownStart => {
                    let accumulated_ends_with_newline = rendered.ends_with('\n');
                    legacy_append_markdown_closer(
                        &mut rendered,
                        &markdown,
                        accumulated_ends_with_newline,
                    );
                    markdown = MarkdownLayout::default();
                    in_markdown = true;
                    rest = &rest[MARKDOWN_START_MARKER.len()..];
                }
                TranscriptMarkerKind::MarkdownEnd => {
                    let accumulated_ends_with_newline = rendered.ends_with('\n');
                    legacy_append_markdown_closer(
                        &mut rendered,
                        &markdown,
                        accumulated_ends_with_newline,
                    );
                    markdown = MarkdownLayout::default();
                    in_markdown = false;
                    rest = &rest[MARKDOWN_END_MARKER.len()..];
                }
                TranscriptMarkerKind::Tool => {
                    let marker_body = &rest[TOOL_DETAIL_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        legacy_append_transcript_segment(
                            &mut rendered,
                            rest,
                            in_markdown,
                            &mut markdown,
                            width,
                        );
                        break;
                    };
                    let marker_id = &marker_body[..marker_end];
                    let detail_id = marker_id.parse::<u64>();
                    if let Ok(detail_id) = detail_id {
                        if let Some(detail) = transcript.tool_details.get(&detail_id) {
                            tool_detail_offsets.push((detail_id, rendered.len()));
                            if focused_detail == Some(detail_id) {
                                focused_detail_offset = Some(rendered.len());
                            }
                            rendered.push_str(&crate::widgets::text::to_ansi(
                                &crate::widgets::tool_card::render(
                                    detail,
                                    expanded_details.contains(&detail_id),
                                    focused_detail == Some(detail_id),
                                    width,
                                    workspace_root,
                                    tool_details_key,
                                ),
                            ));
                        } else {
                            rendered.push_str("[tool details unavailable]");
                        }
                    } else {
                        rendered.push_str("[invalid tool details marker]");
                    }
                    rest = &marker_body[marker_end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
                }
                TranscriptMarkerKind::Image => {
                    let marker_body = &rest[TRANSCRIPT_IMAGE_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        legacy_append_transcript_segment(
                            &mut rendered,
                            rest,
                            in_markdown,
                            &mut markdown,
                            width,
                        );
                        break;
                    };
                    let preview = marker_body[..marker_end]
                        .parse::<usize>()
                        .ok()
                        .and_then(|index| transcript.inline_previews.get(index));
                    match preview {
                        Some(preview) => rendered.push_str(&crate::widgets::text::to_ansi(preview)),
                        None => rendered.push_str("[image preview unavailable]"),
                    }
                    rest = &marker_body[marker_end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
                }
                TranscriptMarkerKind::ThinkingStart => {
                    let hidden = !hide_thinking == toggled_thinking.contains(&thinking_run);
                    thinking_run += 1;
                    if hidden {
                        rendered.push_str(&legacy_collapsed_thinking_row());
                        let after_start = &rest[THINKING_START_MARKER.len()..];
                        let Some(end) = after_start.find(THINKING_END_MARKER) else {
                            break;
                        };
                        rest = &after_start[end + THINKING_END_MARKER.len()..];
                    } else {
                        rest = &rest[THINKING_START_MARKER.len()..];
                    }
                }
                TranscriptMarkerKind::ThinkingEnd => {
                    rest = &rest[THINKING_END_MARKER.len()..];
                }
                TranscriptMarkerKind::ThemeStyle => {
                    if rest.starts_with(TRANSCRIPT_THEME_STYLE_END_MARKER) {
                        if let Some(start) = band_start.take() {
                            legacy_push_band_range(&mut band_ranges, start, rendered.len());
                        }
                        rendered.push_str("\x1b[0m");
                        rest = &rest[TRANSCRIPT_THEME_STYLE_END_MARKER.len()..];
                        continue;
                    }
                    let marker_body = &rest[TRANSCRIPT_THEME_STYLE_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        legacy_append_transcript_segment(
                            &mut rendered,
                            rest,
                            in_markdown,
                            &mut markdown,
                            width,
                        );
                        break;
                    };
                    if let Some(styles) = marker_body[..marker_end].strip_prefix("start:")
                        && let Some((foreground, background)) = styles.split_once(':')
                    {
                        if background == USER_MESSAGE_BACKGROUND_TOKEN {
                            band_start = Some(rendered.len());
                        }
                        if let Some(sequence) = theme::style_start(
                            Some(foreground),
                            (!background.is_empty()).then_some(background),
                        ) {
                            rendered.push_str(&sequence);
                        }
                    }
                    rest = &marker_body[marker_end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
                }
            }
        }
        if in_markdown {
            let accumulated_ends_with_newline = rendered.ends_with('\n');
            legacy_append_markdown_closer(&mut rendered, &markdown, accumulated_ends_with_newline);
        }
        if let Some(start) = band_start.take() {
            legacy_push_band_range(&mut band_ranges, start, rendered.len());
        }
        LegacyRender {
            rendered,
            focused_detail_offset,
            tool_detail_offsets,
            band_ranges,
        }
    }

    /// `row` painted as one full row of the user message band: the background is re-opened after
    /// every reset the row closes a span with, so the cells a span left to the terminal default are
    /// filled too, and the padding after the text takes the same background.
    ///
    /// Only the background is painted, the way the line painter fills the band: a span keeps its
    /// own foreground, and the padding is a run of its own so that a style a wrapped row left open
    /// does not reach it.
    fn band_row_ansi(row: &str, band_sequence: &str, width: usize) -> String {
        let padding = width.saturating_sub(display_width(row));
        let reopened = row.replace("\x1b[0m", &format!("\x1b[0m{band_sequence}"));
        format!(
            "{band_sequence}{reopened}\x1b[0m{band_sequence}{}\x1b[0m",
            " ".repeat(padding)
        )
    }

    /// The cells one painted row holds: `(symbol, fg, bg)` per column.
    fn painted_cells(
        line: &Line<'static>,
        width: u16,
    ) -> Vec<(String, ratatui::style::Color, ratatui::style::Color)> {
        let buffer = widgets::equivalence::buffer_from_line(line, width);
        (0..width)
            .map(|column| {
                let cell = &buffer[(column, 0)];
                (cell.symbol().to_string(), cell.fg, cell.bg)
            })
            .collect()
    }

    #[test]
    fn user_message_rows_paint_a_full_width_band() {
        init_test_theme();
        let band = theme::color("userMessageBg").expect("the test theme paints the band");
        let width = 28u16;
        let expanded = HashSet::new();
        for (text, image_marker) in [
            ("a short message", ""),
            (
                "a user message long enough to wrap well past the terminal width",
                " [image]",
            ),
        ] {
            let mut transcript = Transcript::default();
            append_user_transcript_message(&mut transcript, text, image_marker);
            transcript.begin_markdown();
            transcript.push_str("assistant reply\n");
            transcript.end_markdown();
            let rows = transcript.with_rendered(
                &TranscriptRenderRequest {
                    expanded: &expanded,
                    all_tool_details_expanded: false,
                    focused: None,
                    width: usize::from(width),
                    workspace_root: None,
                    hide_thinking: false,
                    toggled_thinking: &HashSet::new(),
                    tool_details_key: "Ctrl+O",
                },
                |rendered| {
                    (0..rendered.line_count())
                        .map(|index| rendered.line(index).clone())
                        .collect::<Vec<_>>()
                },
            );
            let reply = rows
                .iter()
                .position(|row| {
                    row.spans
                        .iter()
                        .any(|span| span.content.contains("assistant reply"))
                })
                .expect("the reply row is rendered");
            assert!(reply > 1, "{text:?}: the message owns the rows before it");
            for (index, row) in rows[..reply].iter().enumerate() {
                for (column, (symbol, _fg, background)) in
                    painted_cells(row, width).iter().enumerate()
                {
                    assert_eq!(
                        *background, band,
                        "{text:?} row {index} column {column} ({symbol:?}) is not the band"
                    );
                }
            }
            let opens_with_padding = rows[0]
                .spans
                .iter()
                .all(|span| span.content.trim().is_empty());
            assert!(
                opens_with_padding,
                "{text:?}: the message opens with a blank band row"
            );
            let last_message_row = rows[reply - 1]
                .spans
                .iter()
                .all(|span| span.content.trim().is_empty());
            assert!(
                last_message_row,
                "{text:?}: the message keeps its trailing blank row"
            );
            for (column, (_symbol, _fg, background)) in
                painted_cells(&rows[reply], width).iter().enumerate()
            {
                assert_ne!(
                    *background, band,
                    "{text:?}: the reply keeps column {column} out of the band"
                );
            }
        }
    }

    /// The row index of the byte `offset` of a rendered ANSI string.
    ///
    /// The cache carries rows, so a position is a line index; the escapes the frozen renderer emits
    /// contain no newline, which makes the count of newlines before `offset` the row it lands on.
    fn line_of_offset(text: &str, offset: usize) -> usize {
        text[..offset.min(text.len())].matches('\n').count()
    }

    /// Panics unless the block cache reproduces the frozen renderer's output exactly.
    ///
    /// The cache carries styled rows, so the text is compared with the styles stripped and a tool
    /// position is compared as the row the frozen renderer's byte offset lands on. The painted
    /// cells are compared row by row by the callers.
    #[track_caller]
    fn assert_matches_legacy_render(
        label: &str,
        cached: &(String, Option<usize>, Vec<(u64, usize)>),
        legacy: &LegacyRender,
    ) {
        assert_eq!(
            strip_ansi(&cached.0),
            strip_ansi(&legacy.rendered),
            "{label}: rendered text"
        );
        assert_eq!(
            cached.1,
            legacy
                .focused_detail_offset
                .map(|offset| line_of_offset(&legacy.rendered, offset)),
            "{label}: focused detail offset"
        );
        assert_eq!(
            cached.2,
            legacy
                .tool_detail_offsets
                .iter()
                .map(|(id, offset)| (*id, line_of_offset(&legacy.rendered, *offset)))
                .collect::<Vec<_>>(),
            "{label}: tool detail offsets"
        );
    }

    fn render_cache_assert_matches_legacy(
        transcript: &Transcript,
        expanded: &HashSet<u64>,
        focused: Option<u64>,
        width: usize,
        hide_thinking: bool,
    ) {
        let legacy = legacy_render_transcript(
            transcript,
            expanded,
            focused,
            width,
            None,
            hide_thinking,
            &HashSet::new(),
            "Ctrl+O",
        );
        let cached = transcript.render(
            expanded,
            focused,
            width,
            None,
            hide_thinking,
            &HashSet::new(),
            "Ctrl+O",
        );
        assert_matches_legacy_render(
            "cached render against the legacy renderer",
            &cached,
            &legacy,
        );
        let expected_lines = legacy.rows(width);
        let cached_lines = transcript.with_rendered(
            &TranscriptRenderRequest {
                expanded,
                all_tool_details_expanded: false,
                focused,
                width,
                workspace_root: None,
                hide_thinking,
                toggled_thinking: &HashSet::new(),
                tool_details_key: "Ctrl+O",
            },
            |rendered| {
                (0..rendered.line_count())
                    .map(|index| rendered.line(index).clone())
                    .collect::<Vec<_>>()
            },
        );
        widgets::equivalence::assert_same_rows(
            "cached lines against wrap_text of the legacy render",
            &cached_lines,
            &expected_lines,
            width.min(usize::from(u16::MAX)) as u16,
        );
    }

    fn push_tool_call(transcript: &mut Transcript, call_id: &str, command: &str, output: &str) {
        transcript.record_tool_start(
            call_id.to_owned(),
            "bash".to_owned(),
            json!({ "command": command }),
        );
        transcript.record_tool_end(call_id, output.to_owned(), false, Some(120), None);
    }

    fn test_png_base64() -> String {
        use image::ImageEncoder;
        let mut buffer = image::RgbaImage::new(6, 4);
        for (x, y, pixel) in buffer.enumerate_pixels_mut() {
            *pixel = image::Rgba([(x * 40) as u8, (y * 60) as u8, 128, 255]);
        }
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(buffer.as_raw(), 6, 4, image::ExtendedColorType::Rgba8)
            .expect("encode test png");
        STANDARD.encode(bytes)
    }

    fn render_cache_fixtures() -> Vec<(&'static str, Transcript)> {
        let mut fixtures = Vec::new();

        let mut markdown = Transcript::default();
        markdown.push_str("leading paragraph without a trailing newline");
        markdown.begin_markdown();
        for step in 0..3 {
            markdown.push_str(&format!(
                "### Step {step}\n\nThe agent keeps working on the transcript render path and reports progress on wrapping.\n\n- item one\n- item two\n\n> quoted text that wraps a little further than the line\n\n```rust\nfn main() {{\n    println!(\"step {step}\");\n}}\n```\n\n| column a | column b |\n| --- | --- |\n| value {step} | other |\n\n"
            ));
        }
        markdown.end_markdown();
        fixtures.push(("markdown", markdown));

        let mut tools = Transcript::default();
        let mut large_output = String::new();
        for line in 0..2_000 {
            large_output.push_str(&format!(
                "test line {line}: ok with enough words to wrap in a narrow terminal\n"
            ));
        }
        tools.begin_markdown();
        tools.push_str("running the test suite\n");
        tools.end_markdown();
        push_tool_call(
            &mut tools,
            "call-1",
            "cargo test -p vanora-tui",
            &large_output,
        );
        push_tool_call(&mut tools, "call-2", "cargo fmt --check", "clean\n");
        tools.begin_markdown();
        tools.push_str("all done\n");
        tools.end_markdown();
        fixtures.push(("tools", tools));

        let mut thinking = Transcript::default();
        thinking.push_str("before\n");
        thinking.begin_theme_style("thinkingText", None);
        thinking.begin_thinking();
        thinking.push_str("private reasoning that wraps when narrow\n");
        thinking.end_thinking();
        thinking.end_theme_style();
        thinking.push_str("after\n");
        fixtures.push(("thinking", thinking));

        let mut styled = Transcript::default();
        append_user_transcript_message(&mut styled, "first user message", "");
        append_user_transcript_message(&mut styled, "second user message", " [image]");
        styled.push_str("trailing partial line without a newline");
        fixtures.push(("theme styles", styled));

        let mut images = Transcript::default();
        let png = test_png_base64();
        images.begin_markdown();
        images.push_str("about to show images\n");
        images.end_markdown();
        push_tool_call(&mut images, "image-call", "screenshot", "saved\n");
        images.record_tool_result_images(
            "image-call",
            &[json!({ "type": "image", "mimeType": "image/png", "data": png })],
        );
        images.end_markdown();
        images.record_inline_image_blocks(std::iter::once(&json!({
            "type": "image",
            "mimeType": "image/png",
            "data": png,
        })));
        images.begin_markdown();
        images.push_str("images done\n");
        images.end_markdown();
        fixtures.push(("images", images));

        let mut unterminated = Transcript::default();
        unterminated.begin_markdown();
        unterminated.push_str("intro\n\n```rust\nfn main() {}\n");
        unterminated.end_markdown();
        fixtures.push(("unterminated fence", unterminated));

        let mut streaming_fence = Transcript::default();
        streaming_fence.begin_markdown();
        streaming_fence.push_str("```rust\nfn main() {}\n");
        fixtures.push(("streaming fence", streaming_fence));

        fixtures
    }

    fn render_cache_option_sets(transcript: &Transcript) -> (Vec<HashSet<u64>>, Vec<Option<u64>>) {
        let ids = transcript.tool_detail_ids_in_order().to_vec();
        let mut expanded_sets = vec![HashSet::new()];
        let mut focused = vec![None];
        if !ids.is_empty() {
            expanded_sets.push(ids.iter().copied().collect::<HashSet<_>>());
            focused.push(ids.first().copied());
            focused.push(ids.last().copied());
        }
        (expanded_sets, focused)
    }

    #[test]
    fn cached_render_matches_the_legacy_renderer_for_every_key() {
        init_test_theme();
        for (label, transcript) in render_cache_fixtures() {
            let (expanded_sets, focused_options) = render_cache_option_sets(&transcript);
            for width in [24usize, 40, 80, 120] {
                for hide_thinking in [false, true] {
                    for expanded in &expanded_sets {
                        for focused in &focused_options {
                            let legacy = legacy_render_transcript(
                                &transcript,
                                expanded,
                                *focused,
                                width,
                                None,
                                hide_thinking,
                                &HashSet::new(),
                                "Ctrl+O",
                            );
                            let cached = transcript.render(
                                expanded,
                                *focused,
                                width,
                                None,
                                hide_thinking,
                                &HashSet::new(),
                                "Ctrl+O",
                            );
                            assert_matches_legacy_render(
                                &format!(
                                    "{label} width {width} hide_thinking {hide_thinking} \
                                     expanded {expanded:?} focused {focused:?}"
                                ),
                                &cached,
                                &legacy,
                            );
                            let lines = transcript.with_rendered(
                                &TranscriptRenderRequest {
                                    expanded,
                                    all_tool_details_expanded: false,
                                    focused: *focused,
                                    width,
                                    workspace_root: None,
                                    hide_thinking,
                                    toggled_thinking: &HashSet::new(),
                                    tool_details_key: "Ctrl+O",
                                },
                                |rendered| {
                                    (0..rendered.line_count())
                                        .map(|index| rendered.line(index).clone())
                                        .collect::<Vec<_>>()
                                },
                            );
                            widgets::equivalence::assert_same_rows(
                                &format!(
                                    "{label} width {width} hide_thinking {hide_thinking} \
                                     expanded {expanded:?} focused {focused:?}"
                                ),
                                &lines,
                                &legacy.rows(width),
                                width.min(usize::from(u16::MAX)) as u16,
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn cached_lines_match_wrapping_the_legacy_render() {
        init_test_theme();
        for (label, transcript) in render_cache_fixtures() {
            let (expanded_sets, focused_options) = render_cache_option_sets(&transcript);
            for width in [24usize, 40, 80, 120] {
                for hide_thinking in [false, true] {
                    for expanded in &expanded_sets {
                        for focused in &focused_options {
                            let legacy = legacy_render_transcript(
                                &transcript,
                                expanded,
                                *focused,
                                width,
                                None,
                                hide_thinking,
                                &HashSet::new(),
                                "Ctrl+O",
                            );
                            let expected = legacy.rows(width);
                            let cached = transcript.with_rendered(
                                &TranscriptRenderRequest {
                                    expanded,
                                    all_tool_details_expanded: false,
                                    focused: *focused,
                                    width,
                                    workspace_root: None,
                                    hide_thinking,
                                    toggled_thinking: &HashSet::new(),
                                    tool_details_key: "Ctrl+O",
                                },
                                |rendered| {
                                    (0..rendered.line_count())
                                        .map(|index| rendered.line(index).clone())
                                        .collect::<Vec<_>>()
                                },
                            );
                            widgets::equivalence::assert_same_rows(
                                &format!(
                                    "{label} width {width} hide_thinking {hide_thinking} \
                                     expanded {expanded:?} focused {focused:?}"
                                ),
                                &cached,
                                &expected,
                                width.min(usize::from(u16::MAX)) as u16,
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn streaming_text_and_tool_output_only_extend_the_cached_tail() {
        init_test_theme();
        let expanded = HashSet::new();
        let mut transcript = Transcript::default();
        transcript.push_str("header line\n\n");
        transcript.begin_markdown();
        for chunk in [
            "streamed ",
            "markdown ",
            "text that keeps arriving\n",
            "- a list item that is long enough to wrap around\n",
            "## heading\n",
        ] {
            transcript.push_str(chunk);
            render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);
        }
        transcript.end_markdown();
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);

        transcript.record_tool_start(
            "stream-call".to_owned(),
            "bash".to_owned(),
            json!({ "command": "make" }),
        );
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);
        for line in 0..40 {
            transcript.record_tool_output(
                "stream-call",
                &format!("build line {line} with some extra words\n"),
                false,
            );
            render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);
        }
        transcript.record_tool_end("stream-call", "done\n".to_owned(), false, Some(9), None);
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);
    }

    #[test]
    fn touching_one_tool_detail_rerenders_that_block() {
        init_test_theme();
        let mut transcript = Transcript::default();
        transcript.begin_markdown();
        transcript.push_str("first message\n");
        transcript.end_markdown();
        transcript.record_tool_start(
            "edit-1".to_owned(),
            "edit".to_owned(),
            json!({ "path": "src/lib.rs" }),
        );
        transcript.begin_markdown();
        transcript.push_str("second message\n");
        transcript.end_markdown();
        push_tool_call(&mut transcript, "call-2", "make", "clean\n");

        let expanded = HashSet::from([1_u64]);
        render_cache_assert_matches_legacy(&transcript, &expanded, Some(1), 60, false);
        assert!(transcript.record_tool_preview("edit-1", json!({ "diff": "-old\n+new\n" })));
        render_cache_assert_matches_legacy(&transcript, &expanded, Some(1), 60, false);
        assert!(transcript.record_tool_end("edit-1", "applied".to_owned(), false, Some(12), None));
        render_cache_assert_matches_legacy(&transcript, &expanded, Some(1), 60, false);
        render_cache_assert_matches_legacy(&transcript, &HashSet::new(), None, 60, false);
        render_cache_assert_matches_legacy(&transcript, &expanded, Some(2), 60, true);
    }

    #[test]
    fn cached_render_recovers_when_streamed_text_is_truncated() {
        init_test_theme();
        let expanded = HashSet::new();
        let mut transcript = Transcript::default();
        transcript.begin_markdown();
        transcript.push_str("kept text\n");
        let mark = transcript.text.len();
        transcript.push_str("attempt one that will be rolled back\n");
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);

        // The retry path truncates the streamed text directly on the field.
        transcript.text.truncate(mark);
        transcript.push_str("attempt two\n");
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);

        transcript.text.clear();
        transcript.push_str("rebuilt from scratch\n");
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);
        transcript.end_markdown();
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 60, false);
    }

    #[test]
    fn truncation_without_a_following_append_keeps_the_final_line() {
        init_test_theme();
        let expanded = HashSet::new();
        let mut transcript = Transcript::default();
        transcript.push_str("alpha\n");
        // The markdown marker gives the tail its own block, so `consumed` sits at the truncation
        // point and the tail re-parse is empty.
        transcript.begin_markdown();
        transcript.push_str("beta");
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 40, false);

        // Truncating exactly at the open tail's start leaves nothing to re-parse, so the retained
        // block becomes the transcript's final line and must be re-wrapped as such.
        transcript.text.truncate("alpha\n".len());
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 40, false);
    }

    #[test]
    fn empty_delta_keeps_the_synthesized_closing_fence() {
        init_test_theme();
        let expanded = HashSet::new();
        let mut transcript = Transcript::default();
        transcript.begin_markdown();
        transcript.push_str("```rust\nfn main() {}\n");
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 40, false);

        transcript.push_str("");
        render_cache_assert_matches_legacy(&transcript, &expanded, None, 40, false);
    }

    fn strip_ansi(text: &str) -> String {
        let mut visible = String::new();
        let mut rest = text;
        while !rest.is_empty() {
            if let Some(length) = terminal_escape_sequence_len(rest) {
                rest = &rest[length..];
                continue;
            }
            let grapheme = rest
                .graphemes(true)
                .next()
                .expect("non-empty text has a grapheme");
            visible.push_str(grapheme);
            rest = &rest[grapheme.len()..];
        }
        visible
    }

    #[test]
    fn transcript_view_lines_match_wrapping_the_concatenated_body() {
        init_test_theme();
        let overlays = [
            String::new(),
            "\n── Agent interaction ──\nWhat now?\n".to_owned(),
            "\n── Login ──\n› ChatGPT · current\n".to_owned(),
            theme::foreground("accent", "\n── Thinking level ──\n"),
        ];
        for (label, transcript) in render_cache_fixtures() {
            for width in [40usize, 80, 120] {
                let expanded = HashSet::new();
                let body = legacy_render_transcript(
                    &transcript,
                    &expanded,
                    None,
                    width,
                    None,
                    false,
                    &HashSet::new(),
                    "Ctrl+O",
                )
                .rows(width);
                let request = TranscriptRenderRequest {
                    expanded: &expanded,
                    all_tool_details_expanded: false,
                    focused: None,
                    width,
                    workspace_root: None,
                    hide_thinking: false,
                    toggled_thinking: &HashSet::new(),
                    tool_details_key: "Ctrl+O",
                };
                for overlay in &overlays {
                    // The body rows are already wrapped, so re-wrapping the concatenation only has
                    // to place the overlay rows after them.
                    let expected = wrap_text(&format!("{}{overlay}", body.join("\n")), width);
                    // An empty overlay appended no rows at all, not the one blank row of empty text.
                    let rows = if overlay.is_empty() {
                        Vec::new()
                    } else {
                        widgets::text::from_ansi(overlay)
                    };
                    transcript.with_rendered(&request, |cached| {
                        let view = TranscriptLines::with_cached(
                            Vec::new(),
                            cached,
                            overlay_lines(&rows, width),
                        );
                        let lines = (0..view.line_count())
                            .map(|index| view.line(index).clone())
                            .collect::<Vec<_>>();
                        widgets::equivalence::assert_same_rows(
                            &format!(
                                "transcript view fixture {label} width {width} overlay \
                                 {overlay:?}"
                            ),
                            &lines,
                            &expected,
                            width.min(usize::from(u16::MAX)) as u16,
                        );
                    });
                }
            }
        }
    }

    #[test]
    fn cached_tool_detail_lines_follow_transcript_order() {
        init_test_theme();
        let mut transcript = Transcript::default();
        for index in 0..3_u64 {
            let call_id = format!("call-{index}");
            push_tool_call(
                &mut transcript,
                &call_id,
                &format!("make target-{index}"),
                &format!("output {index}\n"),
            );
            transcript.begin_markdown();
            transcript.push_str(&format!("message {index}\n\n"));
            transcript.end_markdown();
        }
        assert_eq!(transcript.tool_detail_ids_in_order(), [1, 2, 3]);

        let expanded = HashSet::new();
        let width = 60;
        let expected = legacy_render_transcript(
            &transcript,
            &expanded,
            Some(2),
            width,
            None,
            false,
            &HashSet::new(),
            "Ctrl+O",
        )
        .rows(width);
        let (tool_lines, focused_line) = transcript.with_rendered(
            &TranscriptRenderRequest {
                expanded: &expanded,
                all_tool_details_expanded: false,
                focused: Some(2),
                width,
                workspace_root: None,
                hide_thinking: false,
                toggled_thinking: &HashSet::new(),
                tool_details_key: "Ctrl+O",
            },
            |rendered| {
                (
                    rendered.tool_detail_lines().to_vec(),
                    rendered.focused_line(),
                )
            },
        );
        assert_eq!(tool_lines.len(), 3);
        for (detail_id, line) in &tool_lines {
            assert!(expected[*line].contains(&format!("make target-{}", detail_id - 1)));
        }
        assert_eq!(
            focused_line,
            tool_lines
                .iter()
                .find(|(detail_id, _)| *detail_id == 2)
                .map(|(_, line)| *line)
        );
    }

    #[test]
    fn tool_detail_order_is_rebuilt_when_history_is_merged_in() {
        init_test_theme();
        let mut transcript = Transcript::default();
        transcript.push_str("session header\n\n");
        let mut history = Transcript::default();
        push_tool_call(&mut history, "old-call", "old command", "old output\n");
        transcript.merge_history_after_header(history);
        push_tool_call(&mut transcript, "new-call", "new command", "new output\n");
        // The merged history detail is renumbered and lands after the header, so it precedes the
        // tool call recorded afterwards.
        assert_eq!(transcript.tool_detail_ids_in_order(), [1, 2]);
        render_cache_assert_matches_legacy(&transcript, &HashSet::new(), None, 60, false);
    }

    #[test]
    fn model_cycle_shortcuts_are_dispatched_through_the_keymap() {
        let mut app = test_app();
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
                80
            ),
            Action::CycleModel(ModelCycleDirection::Forward)
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(
                    KeyCode::Char('P'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                80
            ),
            Action::CycleModel(ModelCycleDirection::Backward)
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('P'), KeyModifiers::CONTROL),
                80
            ),
            Action::CycleModel(ModelCycleDirection::Backward)
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT),
                80
            ),
            Action::None
        ));
        assert_eq!(
            parse_tui_model_command("/model").and_then(std::result::Result::ok),
            Some(ModelCommand::Open)
        );
    }

    #[test]
    fn model_picker_filter_matches_provider_id_and_name() {
        let items = vec![
            prompt_model_autocomplete_item("anthropic", "claude-sonnet", Some("Claude Sonnet")),
            prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
            prompt_model_autocomplete_item("google", "gemini-pro", Some("Gemini Pro")),
        ];

        let filtered = filtered_model_picker_items(&items, "gpt", ModelScope::All, &[]);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].value, "openai/gpt-5");

        let filtered = filtered_model_picker_items(&items, "gemini", ModelScope::All, &[]);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].value, "google/gemini-pro");

        let filtered = filtered_model_picker_items(&items, "sonnet", ModelScope::All, &[]);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].value, "anthropic/claude-sonnet");

        assert_eq!(
            filtered_model_picker_items(&items, "", ModelScope::All, &[]).len(),
            3
        );
        assert!(
            filtered_model_picker_items(&items, "no-such-model", ModelScope::All, &[]).is_empty()
        );
    }

    #[test]
    fn model_picker_scoped_filter_keeps_only_the_exact_scope_entries() {
        let items = vec![
            prompt_model_autocomplete_item("anthropic", "claude-sonnet", Some("Claude Sonnet")),
            prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
            prompt_model_autocomplete_item("google", "org/gemini-pro", Some("Gemini Pro")),
        ];
        let scoped = vec![
            ScopedModel {
                provider: "google".to_owned(),
                model_id: "org/gemini-pro".to_owned(),
                thinking_level: None,
            },
            ScopedModel {
                provider: "openai".to_owned(),
                model_id: "gpt-5".to_owned(),
                thinking_level: None,
            },
        ];

        let filtered = filtered_model_picker_items(&items, "", ModelScope::Scoped, &scoped);
        assert_eq!(
            filtered
                .iter()
                .map(|item| item.value.as_str())
                .collect::<Vec<_>>(),
            vec!["google/org/gemini-pro", "openai/gpt-5"],
            "the scope keeps the exact provider/model keys, including model ids with a slash"
        );
        let filtered = filtered_model_picker_items(&items, "gemini", ModelScope::Scoped, &scoped);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].value, "google/org/gemini-pro");
        assert!(
            filtered_model_picker_items(&items, "", ModelScope::Scoped, &[]).is_empty(),
            "a scoped picker with no scoped models lists nothing"
        );
    }

    #[test]
    fn prompt_template_and_skill_items_join_slash_autocomplete() {
        let resources = vec![
            PromptAutocompleteItem {
                value: "plan".to_owned(),
                label: "/plan".to_owned(),
                description: "Plan work before editing".to_owned(),
                is_directory: false,
            },
            PromptAutocompleteItem {
                value: "skill:review".to_owned(),
                label: "/skill:review".to_owned(),
                description: "Review a diff".to_owned(),
                is_directory: false,
            },
        ];
        let matches = prompt_command_suggestions("pl", RunState::Editing, &resources);
        assert!(matches.iter().any(|item| {
            item.value == "plan" && item.label == "/plan" && item.description.contains("Plan work")
        }));

        let matches = prompt_command_suggestions("skill:", RunState::Editing, &resources);
        assert!(
            matches
                .iter()
                .any(|item| { item.value == "skill:review" && item.label == "/skill:review" })
        );

        let matches = prompt_command_suggestions("model", RunState::Editing, &resources);
        assert!(matches.iter().any(|item| item.value == "model"));
    }

    #[test]
    fn plugin_commands_join_slash_autocomplete() {
        let command = PluginCommandSpec {
            plugin: "grill".into(),
            name: "grill-me".to_owned(),
            description: "Interview the user".to_owned(),
            argument_hint: Some("<topic>".to_owned()),
        };
        let items = plugin_prompt_autocomplete_items(std::iter::once(&command));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].value, "grill-me");
        assert_eq!(items[0].label, "/grill-me");
        assert!(items[0].description.contains("<topic>"));
        assert!(
            prompt_command_suggestions("grill", RunState::Editing, &items)
                .iter()
                .any(|item| item.value == "grill-me")
        );
    }

    #[test]
    fn remote_history_exposes_last_assistant_text_for_copy() {
        let entries = vec![
            json!({"type": "user", "payload": "hello"}),
            json!({"type": "assistant", "payload": {"content": [{"type": "text", "text": "first"}]}}),
            json!({"type": "assistant", "payload": {"replay": {"content": [
                {"type": "thinking", "thinking": "hidden"},
                {"type": "text", "text": "second"}
            ]}}}),
            json!({"type": "assistant", "payload": {"content": [{"type": "thinking", "thinking": "only"}]}}),
        ];
        assert_eq!(
            last_assistant_text_from_entries(&entries).as_deref(),
            Some("second")
        );

        let entries = vec![json!({"type": "assistant", "payload": {"text": "fallback"}})];
        assert_eq!(
            last_assistant_text_from_entries(&entries).as_deref(),
            Some("fallback")
        );
        assert_eq!(last_assistant_text_from_entries(&[]), None);
    }

    #[test]
    fn a_response_model_different_from_the_selected_model_is_recorded_as_routed() {
        let mut app = test_app();
        app.handle_agent_event(AgentEvent::MessageEnd {
            message: json!({
                "role": "assistant",
                "model": "auto",
                "responseModel": "claude-sonnet-4-5",
                "content": [{"type": "text", "text": "hi"}],
            }),
        });
        assert_eq!(app.last_routed_model.as_deref(), Some("claude-sonnet-4-5"));

        app.handle_agent_event(AgentEvent::MessageEnd {
            message: json!({
                "role": "assistant",
                "model": "claude-sonnet-4-5",
                "responseModel": "claude-sonnet-4-5",
                "content": [{"type": "text", "text": "hi"}],
            }),
        });
        assert_eq!(app.last_routed_model, None);

        app.handle_agent_event(AgentEvent::MessageEnd {
            message: json!({
                "role": "assistant",
                "model": "claude-sonnet-4-5",
                "content": [],
            }),
        });
        assert_eq!(app.last_routed_model, None);
    }

    #[test]
    fn rpc_prompt_command_metadata_maps_templates_and_skills() {
        let metadata = json!({
            "commands": [
                {"name": "plan", "description": "Plan work", "source": "prompt"},
                {"name": "skill:review", "description": "Review a diff", "source": "skill"},
                {"name": "", "description": "ignored", "source": "prompt"}
            ]
        });
        let items = prompt_resource_commands_from_rpc_metadata(&metadata);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].value, "plan");
        assert_eq!(items[0].label, "/plan");
        assert_eq!(items[0].description, "Plan work");
        assert_eq!(items[1].value, "skill:review");
        assert_eq!(items[1].label, "/skill:review");
    }

    fn scoped_option(provider: &str, model_id: &str, name: &str) -> ScopedModelOption {
        ScopedModelOption {
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
            name: name.to_owned(),
        }
    }

    #[test]
    fn scoped_model_toggle_enable_all_clear_and_scope_building() {
        let options = vec![
            scoped_option("anthropic", "claude-sonnet", "Claude Sonnet"),
            scoped_option("openai", "gpt-5", "GPT-5"),
            scoped_option("openrouter", "vendor/model", "Vendor Model"),
        ];
        let all_ids = options
            .iter()
            .map(ScopedModelOption::key)
            .collect::<Vec<_>>();
        assert_eq!(
            all_ids,
            [
                "anthropic/claude-sonnet",
                "openai/gpt-5",
                "openrouter/vendor/model"
            ]
        );
        assert!(scoped_selection_is_enabled(None, &all_ids[0]));

        let enabled = scoped_selection_toggle(None, &all_ids, &all_ids[1]);
        assert_eq!(enabled, Some(vec![all_ids[0].clone(), all_ids[2].clone()]));
        assert_eq!(
            scoped_scope_from_selection(enabled.as_deref(), &options),
            vec![
                ScopedModel {
                    provider: "anthropic".to_owned(),
                    model_id: "claude-sonnet".to_owned(),
                    thinking_level: None,
                },
                ScopedModel {
                    provider: "openrouter".to_owned(),
                    model_id: "vendor/model".to_owned(),
                    thinking_level: None,
                },
            ]
        );

        let reenabled = scoped_selection_toggle(enabled.as_deref(), &all_ids, &all_ids[1]);
        assert_eq!(reenabled, None);
        assert!(scoped_scope_from_selection(reenabled.as_deref(), &options).is_empty());

        let single = scoped_selection_toggle(Some(&[]), &all_ids, &all_ids[2]);
        assert_eq!(single, Some(vec![all_ids[2].clone()]));
        assert_eq!(
            scoped_selection_label(single.as_deref(), all_ids.len()),
            "1/3 enabled"
        );

        let scope = vec![ScopedModel {
            provider: "openai".to_owned(),
            model_id: "gpt-5".to_owned(),
            thinking_level: None,
        }];
        assert_eq!(
            scoped_selection_from_scope(&scope, &options),
            Some(vec![all_ids[1].clone()])
        );
        assert_eq!(scoped_selection_from_scope(&[], &options), None);
        assert!(scoped_scope_from_selection(Some(&[]), &options).is_empty());
    }

    #[test]
    fn scoped_model_save_action_uses_patterns_or_clears_the_scope() {
        let options = vec![
            scoped_option("anthropic", "claude-sonnet", "Claude Sonnet"),
            scoped_option("openai", "gpt-5", "GPT-5"),
        ];
        let all_ids = options
            .iter()
            .map(ScopedModelOption::key)
            .collect::<Vec<_>>();

        assert_eq!(
            scoped_models_save_action(None, &options),
            ScopedModelsSave::Clear
        );
        assert_eq!(
            scoped_models_save_action(Some(&[]), &options),
            ScopedModelsSave::Clear
        );
        assert_eq!(
            scoped_models_save_action(Some(&all_ids), &options),
            ScopedModelsSave::Clear
        );
        assert_eq!(
            scoped_models_save_action(Some(&[all_ids[0].clone()]), &options),
            ScopedModelsSave::Persist(vec![all_ids[0].clone()])
        );
        assert_eq!(
            scoped_models_save_action(
                Some(&["unavailable/model".to_owned(), all_ids[1].clone()]),
                &options
            ),
            ScopedModelsSave::Persist(vec![all_ids[1].clone()])
        );
    }

    fn durable_task(id: i64) -> RemoteDurableTask {
        RemoteDurableTask {
            id,
            conversation_id: 3,
            request_id: Some("request-1".to_owned()),
            kind: "vanora.agent".to_owned(),
            version: 1,
            input: json!({"prompt": "hello"}),
            state: json!({"status": "running"}),
            owner: Some(1),
            background: false,
            abort_requested: false,
            abort_reason: None,
            abandon_on_restart: None,
            started_at_ms: Some(10),
            ended_at_ms: None,
            restarts: 2,
            blocked_reason: Some("waiting for signal".to_owned()),
            memos: BTreeMap::new(),
        }
    }

    fn durable_entry(id: i64) -> RemoteDurableEntry {
        RemoteDurableEntry {
            id,
            conversation_id: 3,
            kind: "message".to_owned(),
            model: None,
            data: Some(json!({"text": format!("entry {id}")})),
            head: None,
            edits: Vec::new(),
            by_task_id: Some(7),
        }
    }

    #[test]
    fn durable_task_and_entry_rows_show_status_and_optional_fields() {
        let task = durable_task(7);
        assert_eq!(durable_task_status(&task), "running");
        assert_eq!(
            durable_task_row(&task),
            "#7 · vanora.agent v1 · running · restarts 2 · blocked: waiting for signal"
        );

        let mut task = task;
        task.state = json!({});
        task.blocked_reason = None;
        assert_eq!(durable_task_status(&task), "unknown");
        assert_eq!(
            durable_task_row(&task),
            "#7 · vanora.agent v1 · unknown · restarts 2"
        );

        assert_eq!(
            durable_entry_row(&durable_entry(4)),
            "#4 · message · task #7 · {\"text\":\"entry 4\"}"
        );
    }

    #[test]
    fn durable_page_navigation_tracks_next_after_and_deduplicates_entries() {
        let mut detail = DurableTaskDetail {
            task: durable_task(7),
            entries: Vec::new(),
            next_after: Some(2),
            loading: false,
        };
        assert_eq!(durable_detail_begin_next_page(&mut detail), Some(2));
        assert!(detail.loading);
        assert_eq!(durable_detail_begin_next_page(&mut detail), None);

        durable_detail_append_page(
            &mut detail,
            RemoteDurableEntriesPage {
                entries: vec![durable_entry(3), durable_entry(4)],
                next_after: Some(4),
            },
        );
        assert_eq!(
            detail
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [3, 4]
        );
        assert_eq!(detail.next_after, Some(4));
        assert!(!detail.loading);
        assert_eq!(durable_detail_begin_next_page(&mut detail), Some(4));

        durable_detail_append_page(
            &mut detail,
            RemoteDurableEntriesPage {
                entries: vec![durable_entry(4), durable_entry(5)],
                next_after: None,
            },
        );
        assert_eq!(
            detail
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [3, 4, 5]
        );
        assert_eq!(detail.next_after, None);
        assert!(!detail.loading);
        assert_eq!(durable_detail_begin_next_page(&mut detail), None);
    }

    fn question_interaction() -> UiInteractionRequest {
        UiInteractionRequest::Remote {
            id: 1,
            kind: InteractionKind::Question {
                question: "Continue?".to_owned(),
                choices: Vec::new(),
            },
        }
    }

    fn plan_approval_interaction() -> UiInteractionRequest {
        UiInteractionRequest::Remote {
            id: 2,
            kind: InteractionKind::PlanApproval {
                plan: "1. Wire the plan prompt\n2. Ship it".to_owned(),
            },
        }
    }

    fn awaiting_plan_app() -> App {
        let mut app = test_app();
        app.state = RunState::AwaitingInteraction;
        app.pending_interactions
            .push_back(plan_approval_interaction());
        app
    }

    #[test]
    fn plan_approval_selection_reaches_all_four_choices() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        // Down walks every plan choice instead of stopping at the three-option
        // permission list, and Up walks back.
        let mut app = awaiting_plan_app();
        for expected in [1, 2, 3, 3] {
            assert!(matches!(
                handle_key(&mut app, key(KeyCode::Down), 80),
                Action::None
            ));
            assert_eq!(app.interaction_choice, expected);
        }
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Up), 80),
            Action::None
        ));
        assert_eq!(app.interaction_choice, 2);

        // Number keys answer immediately.
        for (code, decision) in [
            (KeyCode::Char('1'), PlanDecision::Execute),
            (KeyCode::Char('2'), PlanDecision::AcceptEdits),
            (KeyCode::Char('3'), PlanDecision::KeepPlanning),
            (KeyCode::Char('4'), PlanDecision::Deny),
        ] {
            let mut app = awaiting_plan_app();
            match handle_key(&mut app, key(code), 80) {
                Action::Respond(InteractionResponse::Plan(got)) => assert_eq!(got, decision),
                _ => panic!("number key {code:?} must answer with {decision:?}"),
            }
        }

        // Enter answers with the highlighted choice.
        let mut app = awaiting_plan_app();
        app.interaction_choice = 3;
        match handle_key(&mut app, key(KeyCode::Enter), 80) {
            Action::Respond(InteractionResponse::Plan(PlanDecision::Deny)) => {}
            _ => panic!("Enter must answer with the highlighted plan choice"),
        }

        let mut app = awaiting_plan_app();
        app.interaction_choice = 1;
        match handle_key(&mut app, key(KeyCode::Enter), 80) {
            Action::Respond(InteractionResponse::Plan(PlanDecision::AcceptEdits)) => {}
            _ => panic!("Enter must answer with the highlighted plan choice"),
        }
    }

    fn access_panel_for_test() -> AccessPanel {
        AccessPanel {
            identity: RemoteAccess::Grant {
                grant_id: "grant".to_owned(),
                session_id: "session".to_owned(),
                permission: RemoteGrantPermission::View,
                expires_at_ms: None,
            },
            session_id: "session".to_owned(),
            grants: Vec::new(),
            selected: 0,
            created_token: None,
            revoke_confirmation: None,
            status: "access".to_owned(),
        }
    }

    #[test]
    fn global_and_tab_shortcuts_do_not_leak_into_interactions_or_panels() {
        let key = |code, modifiers| KeyEvent::new(code, modifiers);

        let mut app = test_app();
        app.state = RunState::AwaitingInteraction;
        app.pending_interactions.push_back(question_interaction());
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('w'), KeyModifiers::CONTROL), 80),
            Action::None
        ));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Tab, KeyModifiers::CONTROL), 80),
            Action::None
        ));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('o'), KeyModifiers::CONTROL), 80),
            Action::None
        ));

        let mut app = test_app();
        app.tool_detail_focus = Some(0);
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('w'), KeyModifiers::CONTROL), 80),
            Action::None
        ));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Tab, KeyModifiers::CONTROL), 80),
            Action::None
        ));

        let mut app = test_app();
        app.access_panel = Some(access_panel_for_test());
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('w'), KeyModifiers::CONTROL), 80),
            Action::None
        ));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Tab, KeyModifiers::CONTROL), 80),
            Action::None
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                key(
                    KeyCode::Char('A'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                80
            ),
            Action::Access(AccessAction::Close)
        ));

        let mut app = test_app();
        app.model_picker = Some(ModelPicker {
            items: Vec::new(),
            query: String::new(),
            selected: 0,
        });
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('w'), KeyModifiers::CONTROL), 80),
            Action::None
        ));
    }

    #[test]
    fn ctrl_w_deletes_a_word_and_shift_ctrl_w_closes_the_tab() {
        let mut app = test_app();
        app.prompt = "alpha beta".to_owned();
        app.cursor = app.prompt.graphemes(true).count();
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
                80
            ),
            Action::None
        ));
        assert_eq!(app.prompt, "alpha ");
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(
                    KeyCode::Char('W'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                80
            ),
            Action::CloseTab
        ));
    }

    #[test]
    fn bracketed_paste_routes_to_the_model_filter_and_ignores_panels() {
        let mut app = test_app();
        assert!(route_bracketed_paste(&mut app, "hello\nworld"));
        assert_eq!(app.prompt, "hello\nworld");

        let mut app = test_app();
        app.model_picker = Some(ModelPicker {
            items: Vec::new(),
            query: String::new(),
            selected: 0,
        });
        assert!(!route_bracketed_paste(&mut app, "gpt\r\n4"));
        assert_eq!(
            app.model_picker
                .as_ref()
                .map(|picker| picker.query.as_str()),
            Some("gpt 4")
        );
        assert!(app.prompt.is_empty());

        let mut app = test_app();
        app.access_panel = Some(access_panel_for_test());
        assert!(!route_bracketed_paste(&mut app, "hidden"));
        assert!(app.prompt.is_empty());
        assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

        let mut app = test_app();
        app.theme_picker = Some(ThemePicker {
            items: Vec::new(),
            selected: 0,
        });
        assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

        let mut app = test_app();
        app.session_picker = Some(SessionPicker {
            items: Vec::new(),
            selected: 0,
            rename: None,
            query: String::new(),
            scope: SessionScope::All,
            pending_delete: None,
            sort: SessionSort::Recent,
            current_dir: None,
        });
        assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

        let mut app = test_app();
        app.settings_picker = Some(SettingsPicker {
            items: Vec::new(),
            selected: 0,
        });
        assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

        let mut app = test_app();
        app.branch_picker = Some(BranchPicker {
            session_id: SessionId::new(),
            kind: BranchPickerKind::Fork,
            items: Vec::new(),
            selected: 0,
            tree: None,
        });
        assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

        let mut app = test_app();
        app.scoped_models_editor = Some(ScopedModelsEditor {
            items: Vec::new(),
            selected: 0,
            enabled_ids: None,
            dirty: false,
        });
        assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

        let mut app = test_app();
        app.durable_panel = Some(DurablePanel {
            tasks: Vec::new(),
            selected: 0,
            loading: false,
            detail: None,
        });
        assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

        let mut app = test_app();
        app.show_todos = true;
        assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);

        let mut app = test_app();
        app.state = RunState::AwaitingInteraction;
        app.pending_interactions.push_back(question_interaction());
        assert_eq!(
            bracketed_paste_target(&app),
            BracketedPasteTarget::Interaction
        );
        assert!(!route_bracketed_paste(&mut app, "yes"));
        assert_eq!(app.interaction_input, "yes");
    }

    #[test]
    fn clipboard_paste_prefers_images_and_handles_failures() {
        assert!(matches!(
            choose_clipboard_payload(Some(vec![1, 2, 3]), Some("text".to_owned())),
            ClipboardPayload::Image(image) if image == vec![1, 2, 3]
        ));
        assert!(
            matches!(choose_clipboard_payload(None, Some("text".to_owned())), ClipboardPayload::Text(text) if text == "text")
        );
        assert!(matches!(
            choose_clipboard_payload(None, None),
            ClipboardPayload::Empty
        ));

        let mut app = test_app();
        assert!(apply_clipboard_paste(
            &mut app,
            ClipboardPasteTarget::Prompt,
            ClipboardPayload::Text("pasted".to_owned())
        ));
        assert_eq!(app.prompt, "pasted");

        let mut app = test_app();
        app.state = RunState::AwaitingInteraction;
        app.pending_interactions.push_back(question_interaction());
        assert!(!apply_clipboard_paste(
            &mut app,
            ClipboardPasteTarget::Interaction,
            ClipboardPayload::Image(vec![1])
        ));
        assert!(app.status.contains("only be attached to a prompt"));
        assert!(app.pending_images.is_empty());

        let mut app = test_app();
        app.block_images = true;
        assert!(!apply_clipboard_paste(
            &mut app,
            ClipboardPasteTarget::Prompt,
            ClipboardPayload::Image(vec![1])
        ));
        assert!(app.status.contains("blockImages"));
        assert!(app.pending_images.is_empty());

        let mut app = test_app();
        assert!(!apply_clipboard_paste(
            &mut app,
            ClipboardPasteTarget::Prompt,
            ClipboardPayload::Error("clipboard exploded".to_owned())
        ));
        assert!(app.status.contains("clipboard exploded"));
        assert!(app.prompt.is_empty());
    }

    #[test]
    fn the_paste_request_a_right_click_runs_matches_ctrl_v_and_keeps_the_selection() {
        let selection = TranscriptSelection {
            anchor: TranscriptCell { row: 2, column: 4 },
            cursor: TranscriptCell { row: 3, column: 1 },
            dragged: true,
            window_start: 0,
        };
        let mut app = test_app();
        app.transcript_selection = Some(selection);
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        // The clipboard read is a task, so the test only needs the runtime context that lets the
        // request spawn it; nothing drives the task, and no real clipboard is read.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let _entered = runtime.enter();

        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
                80
            ),
            Action::PasteClipboard
        ));
        request_clipboard_paste(&mut app, 7, &event_tx);

        assert_eq!(app.status, "Reading clipboard…");
        assert_eq!(
            app.transcript_selection,
            Some(selection),
            "a right click keeps the transcript selection a left press drops"
        );
        assert!(
            event_rx.try_recv().is_err(),
            "the paste reports its status without waiting for the clipboard"
        );

        let mut blocked = test_app();
        blocked.show_todos = true;
        request_clipboard_paste(&mut blocked, 7, &event_tx);
        assert_eq!(
            blocked.status,
            "Clipboard paste is available while editing or answering a question"
        );
    }

    #[test]
    fn settings_picker_survives_child_picker_cancel() {
        let mut app = test_app();
        app.model_autocomplete_items = vec![prompt_model_autocomplete_item(
            "test-provider",
            "test-model",
            Some("Test Model"),
        )];
        open_settings_picker(&mut app);
        assert!(app.settings_picker.is_some());
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                80
            ),
            Action::None
        ));
        assert!(app.model_picker.is_some());
        assert!(app.settings_picker.is_some());
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                80
            ),
            Action::None
        ));
        assert!(app.model_picker.is_none());
        assert!(app.settings_picker.is_some());
    }

    #[test]
    fn reset_double_key_timers_clears_pending_quit_and_tree_actions() {
        let mut app = test_app();
        app.last_ctrl_c = Some(Instant::now());
        app.last_escape = Some(Instant::now());
        reset_double_key_timers(&mut app);
        assert!(app.last_ctrl_c.is_none());
        assert!(app.last_escape.is_none());
    }

    #[test]
    fn double_escape_runs_the_configured_action() {
        let escape = || KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let double_escape = |action| {
            let mut app = test_app();
            app.double_escape_action = action;
            handle_key(&mut app, escape(), 80);
            handle_key(&mut app, escape(), 80)
        };
        assert!(matches!(
            double_escape(preferences::DoubleEscapeAction::Disabled),
            Action::None
        ));
        assert!(matches!(
            double_escape(preferences::DoubleEscapeAction::Tree),
            Action::OpenTree
        ));
        assert!(matches!(
            double_escape(preferences::DoubleEscapeAction::Fork),
            Action::OpenFork
        ));
    }

    #[test]
    fn quiet_startup_hides_the_header_rows() {
        init_test_theme();
        let mut app = test_app();
        assert_eq!(widgets::header::header(&app).len(), 5);
        app.quiet_startup = true;
        assert!(widgets::header::header(&app).is_empty());
    }

    #[test]
    fn thinking_without_argument_opens_a_model_level_picker() {
        let mut app = test_app();
        app.thinking_autocomplete_items = prompt_model_thinking_items(true, None);
        app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Low);
        let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
        assert!(handle_tui_thinking_command(
            &mut app,
            &setting_tx,
            "/thinking"
        ));
        let picker = app.thinking_picker.as_ref().expect("picker opens");
        assert_eq!(
            picker
                .items
                .get(picker.selected)
                .map(|item| item.value.as_str()),
            Some("low")
        );
        assert!(app.status.contains("current: low"));
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                80
            ),
            Action::None
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                80
            ),
            Action::SetThinking(ThinkingSelection::Level(ThinkingLevel::Medium))
        ));
    }

    #[test]
    fn saving_the_model_picker_default_writes_default_model() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::write(&path, r#"{"theme":"light"}"#).unwrap();

        let mut app = test_app();
        save_default_model_value(&mut app, &path, "test-provider/model-1");
        assert_eq!(
            app.default_model_value.as_deref(),
            Some("test-provider/model-1")
        );
        assert_eq!(app.status, "Default model: test-provider/model-1");

        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["defaultModel"], "test-provider/model-1");
        assert_eq!(value["theme"], "light");
    }

    #[test]
    fn saving_thinking_writes_default_thinking_level() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::write(&path, r#"{"theme":"light"}"#).unwrap();

        let mut app = test_app();
        app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
        let status = thinking_save_status(&app, &path);
        assert!(status.contains("Thinking level high"));
        assert!(status.contains("saved as the defaultThinkingLevel setting"));

        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["defaultThinkingLevel"], "high");
        assert_eq!(value["theme"], "light");

        app.thinking_selection = ThinkingSelection::Unspecified;
        let status = thinking_save_status(&app, &path);
        assert!(status.contains("provider default"));
        assert!(status.contains("defaultThinkingLevel"));
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["defaultThinkingLevel"], "high");
    }

    #[test]
    fn session_tree_hides_bookkeeping_entries_by_default() {
        let root = EntryId::new();
        let model = EntryId::new();
        let assistant = EntryId::new();
        let mut nodes = HashMap::new();
        nodes.insert(root, tree_node(root, None, "user: hello"));
        nodes.insert(model, tree_node(model, Some(root), "[model: claude]"));
        nodes.insert(
            assistant,
            tree_node(assistant, Some(model), "assistant: done"),
        );
        nodes.get_mut(&root).unwrap().children = vec![model];
        nodes.get_mut(&model).unwrap().children = vec![assistant];
        let mut active_path = HashSet::new();
        active_path.insert(root);
        active_path.insert(model);
        active_path.insert(assistant);
        let tree = SessionTreeState {
            nodes,
            roots: vec![root],
            active_path,
            folded: HashSet::new(),
            leaf: Some(assistant),
            filter: SessionTreeFilter::Default,
            search_query: String::new(),
            show_label_timestamps: false,
        };
        let items = flatten_session_tree(&tree);
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|item| !item.label.contains("[model:")));
        assert!(
            items
                .iter()
                .any(|item| item.label.contains("assistant: done"))
        );
        assert!(session_tree_text_is_bookkeeping("[thinking: high]"));
        assert!(session_tree_text_is_bookkeeping("[settings]"));
        assert!(session_tree_text_is_bookkeeping("[goal]"));
        assert!(session_tree_text_is_bookkeeping("[todos]"));
        assert!(!session_tree_text_is_bookkeeping("user: hello"));
    }

    #[test]
    fn tree_navigation_s_requires_a_second_press_and_dispatches_summary_request() {
        let (tree, _root, _assistant, sibling) = sample_session_tree();
        let mut app = test_app();
        let items = flatten_session_tree(&tree);
        let selected = items
            .iter()
            .position(|item| item.entry_id == Some(sibling))
            .unwrap();
        app.branch_picker = Some(BranchPicker {
            session_id: SessionId::new(),
            kind: BranchPickerKind::Tree,
            items,
            selected,
            tree: Some(tree),
        });

        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
                80
            ),
            Action::None
        ));
        assert!(app.tree_navigation_confirm);
        assert!(app.status.contains("Press s again"));
        let picker = app.branch_picker.as_ref().unwrap();
        assert!(picker.tree.as_ref().unwrap().search_query.is_empty());

        match handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            80,
        ) {
            Action::NavigateTree {
                target,
                summarize,
                custom_instructions,
            } => {
                assert_eq!(target, sibling);
                assert!(summarize);
                assert!(custom_instructions.is_none());
            }
            _ => panic!("the second s should dispatch a NavigateTree action"),
        }
        assert!(!app.tree_navigation_confirm);
        assert!(app.branch_picker.is_none());
    }

    #[test]
    fn tree_navigation_confirm_is_cancelled_by_any_other_key() {
        let (tree, _root, _assistant, _sibling) = sample_session_tree();
        let mut app = test_app();
        app.branch_picker = Some(BranchPicker {
            session_id: SessionId::new(),
            kind: BranchPickerKind::Tree,
            items: flatten_session_tree(&tree),
            selected: 0,
            tree: Some(tree),
        });

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            80,
        );
        assert!(app.tree_navigation_confirm);

        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                80
            ),
            Action::None
        ));
        assert!(!app.tree_navigation_confirm);
        assert!(app.branch_picker.is_some());
    }

    #[test]
    fn tree_navigation_finished_loads_text_only_into_an_empty_editor() {
        let mut app = test_app();
        app.handle_worker_event(UiEvent::TreeNavigationFinished {
            editor_text: Some("draft from the tree".to_owned()),
            error: None,
        });
        assert_eq!(app.prompt, "draft from the tree");
        assert_eq!(app.cursor, "draft from the tree".graphemes(true).count());
        assert!(app.status.contains("loaded into the editor"));

        app.set_prompt("existing work".to_owned());
        app.handle_worker_event(UiEvent::TreeNavigationFinished {
            editor_text: Some("other draft".to_owned()),
            error: None,
        });
        assert_eq!(app.prompt, "existing work");
        assert!(app.status.contains("editor already has content"));
    }

    #[test]
    fn tree_navigation_finished_reports_errors_without_touching_the_editor() {
        let mut app = test_app();
        app.handle_worker_event(UiEvent::TreeNavigationFinished {
            editor_text: None,
            error: Some("Wait for the current response to finish".to_owned()),
        });
        assert!(app.prompt.is_empty());
        assert!(app.status.contains("Could not navigate the session tree"));
        assert!(app.status.contains("Wait for the current response"));
    }

    #[test]
    fn replacing_a_transcript_keeps_the_session_id_header() {
        let mut transcript = Transcript::default();
        transcript.push_str("[session id: old-session]\n\nold text\n");
        let mut history = Transcript::default();
        history.push_str("new text\n");

        transcript.replace_history_after_header(history);

        assert_eq!(transcript.text, "[session id: old-session]\n\nnew text\n");
    }

    #[test]
    fn session_info_reports_the_session_file_or_in_memory_storage() {
        let stats = vanora_core::SessionStatsSnapshot {
            session_id: Some("session-1".to_owned()),
            ..vanora_core::SessionStatsSnapshot::default()
        };
        let mut transcript = Transcript::default();
        append_session_info(
            &mut transcript,
            Some("demo"),
            Some(Path::new("/sessions/session-1.jsonl")),
            &stats,
        );
        assert!(
            transcript.text.contains("File: /sessions/session-1.jsonl"),
            "{}",
            transcript.text
        );

        let mut transcript = Transcript::default();
        append_session_info(
            &mut transcript,
            None,
            None,
            &vanora_core::SessionStatsSnapshot::default(),
        );
        assert!(
            transcript.text.contains("File: In-memory"),
            "{}",
            transcript.text
        );
    }

    #[test]
    fn session_info_splits_the_prompt_into_cached_and_uncached_tokens_and_reports_cost() {
        let stats = vanora_core::SessionStatsSnapshot {
            tokens: vanora_core::SessionStatsTokens {
                input: 1_000,
                output: 200,
                cache_read: 600,
                cache_write: 100,
                total: 1_900,
            },
            cost: 1.5,
            ..vanora_core::SessionStatsSnapshot::default()
        };
        let mut transcript = Transcript::default();
        append_session_info(&mut transcript, None, None, &stats);

        let text = transcript.text.as_str();
        assert!(text.contains("Input: 1,700"), "{text}");
        assert!(text.contains("Cached: 600 (35.3%)"), "{text}");
        assert!(
            text.contains("Uncached: 1,100 (100 written to cache)"),
            "{text}"
        );
        assert!(text.contains("Output: 200"), "{text}");
        assert!(text.contains("Cost\nTotal: $1.500"), "{text}");

        // A free session reports no cost section, and without a cache there is no
        // cached/uncached split.
        let mut transcript = Transcript::default();
        append_session_info(
            &mut transcript,
            None,
            None,
            &vanora_core::SessionStatsSnapshot {
                tokens: vanora_core::SessionStatsTokens {
                    input: 40,
                    ..vanora_core::SessionStatsTokens::default()
                },
                ..vanora_core::SessionStatsSnapshot::default()
            },
        );
        let text = transcript.text.as_str();
        assert!(!text.contains("Cost"), "{text}");
        assert!(!text.contains("Cached:"), "{text}");
        assert!(!text.contains("Uncached:"), "{text}");
    }

    #[test]
    fn terminal_progress_tracks_the_active_run_and_compaction() {
        let mut app = test_app();
        assert!(!app.terminal_progress_active());

        app.state = RunState::Running;
        assert!(app.terminal_progress_active());

        app.state = RunState::Editing;
        app.manual_compaction_pending = true;
        assert!(app.terminal_progress_active());
    }

    #[test]
    fn selecting_the_current_leaf_does_not_create_a_branch() {
        let (tree, _root, assistant, _sibling) = sample_session_tree();
        let mut app = test_app();
        app.branch_picker = Some(BranchPicker {
            session_id: SessionId::new(),
            kind: BranchPickerKind::Tree,
            items: flatten_session_tree(&tree),
            selected: flatten_session_tree(&tree)
                .iter()
                .position(|item| item.entry_id == Some(assistant))
                .unwrap(),
            tree: Some(tree),
        });
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                80
            ),
            Action::None
        ));
        assert!(app.pending_branch.is_none());
        assert!(app.status.contains("current session leaf"));
        assert!(app.branch_picker.is_some());
    }

    fn test_app() -> App {
        App::new("test-provider", None, "test-model", String::new(), None)
    }

    #[test]
    fn image_preview_settings_reach_the_transcript() {
        let mut app = test_app();
        assert_eq!(app.transcript.image_width_cells, 60);
        assert!(app.transcript.image_previews_enabled);

        app.image_width_cells = 80;
        app.sync_image_preview_settings();
        assert_eq!(app.transcript.image_width_cells, 80);

        app.show_images = false;
        app.sync_image_preview_settings();
        assert!(!app.transcript.image_previews_enabled);

        app.show_images = true;
        app.block_images = true;
        app.sync_image_preview_settings();
        assert!(!app.transcript.image_previews_enabled);

        app.block_images = false;
        app.sync_image_preview_settings();
        assert!(app.transcript.image_previews_enabled);
    }

    #[test]
    fn logout_command_parses_the_supported_argument_forms() {
        assert_eq!(
            parse_logout_command("/logout"),
            Some(Ok(TuiLogoutCommand::List))
        );
        assert_eq!(
            parse_logout_command("  /logout   openai  "),
            Some(Ok(TuiLogoutCommand::Provider("openai".to_owned())))
        );
        assert_eq!(parse_logout_command("/logoutx"), None);
        assert_eq!(parse_logout_command("logout"), None);
        assert_eq!(
            parse_logout_command("/logout openai extra"),
            Some(Err("Use /logout or /logout <provider>".to_owned()))
        );
    }

    #[test]
    fn hotkeys_command_renders_the_current_keymap() {
        let path =
            std::env::temp_dir().join(format!("vanora-tui-hotkeys-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&path, r#"{"tui.altScreen.search": "f2"}"#).unwrap();
        let mut app = test_app();
        app.keymap = keymap::KeymapCell::new(Some(path.clone()));

        assert!(handle_tui_hotkeys_command(&mut app, "/hotkeys"));

        let rendered = app.transcript.text.as_str();
        assert!(rendered.contains("**tui.editor**"), "{rendered}");
        assert!(rendered.contains("**tui.altScreen**"), "{rendered}");
        assert!(
            rendered.contains("- `F2` — Search the transcript"),
            "{rendered}"
        );
        assert!(!rendered.contains("Ctrl+Shift+F"), "{rendered}");
        assert!(rendered.contains("- `Ctrl+P` — Next model"), "{rendered}");
        assert!(rendered.contains("Keybindings file:"), "{rendered}");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn slash_autocomplete_includes_settings_import_and_reload() {
        let settings = prompt_command_suggestions("settings", RunState::Editing, &[]);
        assert!(
            settings
                .iter()
                .any(|item| item.value == "settings" && item.label == "/settings")
        );

        let import = prompt_command_suggestions("import", RunState::Editing, &[]);
        assert!(import.iter().any(|item| {
            item.value == "import"
                && item.label == "/import"
                && item.description.starts_with("<path> · ")
        }));

        let reload = prompt_command_suggestions("reload", RunState::Editing, &[]);
        assert!(
            reload
                .iter()
                .any(|item| item.value == "reload" && item.label == "/reload")
        );
    }

    #[test]
    fn export_path_selects_jsonl_only_for_jsonl_suffix() {
        assert!(is_jsonl_export_path("session.jsonl"));
        assert!(is_jsonl_export_path("archive/SESSION.JSONL"));
        assert!(!is_jsonl_export_path("session.html"));
        assert!(!is_jsonl_export_path("session"));
        assert!(!is_jsonl_export_path("session.jsonl.html"));
    }

    #[test]
    fn importing_an_exported_session_starts_a_resume() {
        let source_directory = tempfile::tempdir().unwrap();
        let target_directory = tempfile::tempdir().unwrap();
        let source = SessionStore::project(source_directory.path());
        let metadata = vanora_core::SessionMetadata::new(json!({
            "provider": "openai",
            "api": "openai-responses",
            "model": "gpt-4o-mini",
            "cwd": source_directory.path(),
        }));
        let created = source.create(metadata).unwrap();
        source
            .append(
                created.id,
                "message",
                json!({"role": "user", "content": "hi"}),
            )
            .unwrap();
        let mut export = Vec::new();
        source.export_jsonl(created.id, &mut export).unwrap();
        let path = source_directory.path().join("export.jsonl");
        std::fs::write(&path, &export).unwrap();

        let target = SessionStore::project(target_directory.path());
        let mut app = test_app();
        assert!(handle_tui_import_command(
            &mut app,
            Some(&target),
            &format!("/import {}", path.display())
        ));
        assert_eq!(app.pending_resume_session, Some(created.id));
        assert!(app.status.contains("Imported"), "{}", app.status);

        let mut app = test_app();
        assert!(handle_tui_import_command(
            &mut app,
            Some(&target),
            "/import /nonexistent/session.jsonl"
        ));
        assert!(app.status.contains("Could not import"), "{}", app.status);
    }

    #[test]
    fn remote_queue_texts_fill_the_pending_area() {
        widgets::init_test_theme();
        let mut app = test_app();
        app.handle_worker_event(UiEvent::RemoteQueueTexts {
            steering: vec!["first steer".to_owned()],
            follow_up: vec!["first follow".to_owned(), "second follow".to_owned()],
        });
        assert_eq!(app.remote_queue_steering, ["first steer"]);
        let lines = widgets::composer::pending_rows(
            &app,
            &app.remote_queue_steering,
            &app.remote_queue_follow_up,
            40,
        );
        let text = lines
            .iter()
            .map(crate::line_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Steering: first steer"), "{text}");
        assert!(text.contains("Follow-up: second follow"), "{text}");
        assert!(text.contains("to edit all queued messages"), "{text}");

        app.handle_worker_event(UiEvent::RemoteQueueTexts {
            steering: Vec::new(),
            follow_up: Vec::new(),
        });
        let lines = widgets::composer::pending_rows(
            &app,
            &app.remote_queue_steering,
            &app.remote_queue_follow_up,
            40,
        );
        assert!(lines.is_empty(), "an empty queue takes no rows");
    }

    fn test_app_with_active_goal() -> App {
        let mut app = test_app();
        app.goal_state
            .execute(&serde_json::json!({
                "action": "set",
                "title": "Ship /goal",
                "description": "Add a TUI slash command for the session goal",
                "success_criteria": "cargo test --package vanora-tui passes",
                "verification": "Open /goal and read the panel",
                "constraints": "No new dependencies"
            }))
            .expect("goal set");
        app.goal_state
            .execute(&serde_json::json!({
                "action": "update",
                "progress": "Panel wired"
            }))
            .expect("goal update");
        app
    }

    #[test]
    fn goal_command_parses_the_codex_command_surface() {
        assert!(matches!(
            parse_tui_goal_command("/goal"),
            Some(Ok(TuiGoalCommand::Show))
        ));
        assert!(matches!(
            parse_tui_goal_command("  /goal  "),
            Some(Ok(TuiGoalCommand::Show))
        ));
        for (argument, expected) in [("clear", 0), ("edit", 1), ("pause", 2), ("resume", 3)] {
            let parsed = parse_tui_goal_command(&format!("/goal {argument}"))
                .expect("goal subcommand")
                .expect("valid goal subcommand");
            let matched = match parsed {
                TuiGoalCommand::Clear => 0,
                TuiGoalCommand::Edit(None) => 1,
                TuiGoalCommand::Pause => 2,
                TuiGoalCommand::Resume => 3,
                TuiGoalCommand::Show | TuiGoalCommand::Set(_) | TuiGoalCommand::Edit(Some(_)) => 4,
            };
            assert_eq!(matched, expected, "{argument}");
        }
        assert!(matches!(
            parse_tui_goal_command("/goal improve benchmark coverage"),
            Some(Ok(TuiGoalCommand::Set(objective))) if objective == "improve benchmark coverage"
        ));
        assert!(matches!(
            parse_tui_goal_command("/goal edit keep the scope"),
            Some(Ok(TuiGoalCommand::Edit(Some(objective)))) if objective == "keep the scope"
        ));
        assert!(matches!(
            parse_tui_goal_command("/goal editor"),
            Some(Ok(TuiGoalCommand::Set(objective))) if objective == "editor"
        ));
        assert!(matches!(
            parse_tui_goal_command("/goal help"),
            Some(Err(message)) if message == GOAL_USAGE
        ));
        assert!(parse_tui_goal_command("/goals").is_none());
        assert!(parse_tui_goal_command("/todos").is_none());
        assert!(parse_tui_goal_command("goal").is_none());
    }

    #[test]
    fn goal_command_opens_scrolls_and_closes_the_goal_panel() {
        let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
        let mut app = test_app_with_active_goal();
        app.prompt = "/goal".to_owned();
        app.cursor = app.prompt.len();
        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            "/goal"
        ));
        assert!(app.show_goal);
        assert!(app.prompt.is_empty());
        assert_eq!(app.status, "Goal · ↑/↓ scroll · PgUp/PgDn page · Esc close");

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            80,
        );
        assert_eq!(app.goal_scroll_from_bottom, 5);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            80,
        );
        assert_eq!(app.goal_scroll_from_bottom, 0);

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            80,
        );
        assert!(!app.show_goal);
        assert_eq!(app.status, "Closed goal");
    }

    #[test]
    fn plan_command_requests_plan_actions() {
        let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
        let mut app = test_app();
        assert!(handle_tui_plan_command(
            &mut app,
            Some(&setting_tx),
            "/plan"
        ));
        assert!(matches!(
            setting_rx.try_recv(),
            Ok(SessionSettingRequest::Plan(input)) if input["action"] == "on"
        ));
        assert!(handle_tui_plan_command(
            &mut app,
            Some(&setting_tx),
            "/plan off"
        ));
        assert!(matches!(
            setting_rx.try_recv(),
            Ok(SessionSettingRequest::Plan(input)) if input["action"] == "off"
        ));
        assert!(handle_tui_plan_command(
            &mut app,
            Some(&setting_tx),
            "/plan set 1. Add the gate"
        ));
        assert!(matches!(
            setting_rx.try_recv(),
            Ok(SessionSettingRequest::Plan(input))
                if input["action"] == "set" && input["plan"] == "1. Add the gate"
        ));
    }

    #[test]
    fn goal_command_requests_codex_lifecycle_actions() {
        let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
        let mut app = test_app_with_active_goal();

        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            "/goal pause"
        ));
        match setting_rx.try_recv().expect("pause request") {
            SessionSettingRequest::Goal(input) => {
                assert_eq!(input["action"], "pause");
            }
            _ => panic!("expected a goal request"),
        }
        assert_eq!(app.status, "Pausing goal…");

        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            "/goal resume"
        ));
        assert!(matches!(
            setting_rx.try_recv(),
            Ok(SessionSettingRequest::Goal(input)) if input["action"] == "resume"
        ));

        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            "/goal clear"
        ));
        assert!(matches!(
            setting_rx.try_recv(),
            Ok(SessionSettingRequest::Goal(input)) if input["action"] == "clear"
        ));

        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            "/goal improve benchmark coverage"
        ));
        match setting_rx.try_recv().expect("set request") {
            SessionSettingRequest::Goal(input) => {
                assert_eq!(input["action"], "set");
                assert_eq!(input["objective"], "improve benchmark coverage");
            }
            _ => panic!("expected a goal request"),
        }

        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            "/goal edit tighten the scope"
        ));
        match setting_rx.try_recv().expect("edit request") {
            SessionSettingRequest::Goal(input) => {
                assert_eq!(input["action"], "edit");
                assert_eq!(input["objective"], "tighten the scope");
            }
            _ => panic!("expected a goal request"),
        }
        assert_eq!(app.status, "Updating goal objective…");
    }

    #[test]
    fn goal_command_reports_missing_goals_and_guards_editing() {
        let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
        let mut app = test_app();
        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            "/goal pause"
        ));
        assert_eq!(app.status, "No goal is currently set.");
        assert!(setting_rx.try_recv().is_err());

        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            "/goal edit"
        ));
        assert_eq!(app.status, "Create a goal before editing it.");

        let mut app = test_app_with_active_goal();
        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            "/goal edit"
        ));
        assert_eq!(app.prompt, "/goal edit Ship /goal");
        assert_eq!(app.cursor, app.prompt.len());
        assert!(setting_rx.try_recv().is_err());

        let mut app = test_app_with_active_goal();
        app.state = RunState::Running;
        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            "/goal pause"
        ));
        assert!(
            app.status.contains("after the current turn"),
            "{}",
            app.status
        );
        assert!(setting_rx.try_recv().is_err());
    }

    #[test]
    fn goal_and_todos_panels_are_mutually_exclusive() {
        let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
        let mut app = test_app_with_active_goal();
        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            "/goal"
        ));
        assert!(handle_tui_todos_command(&mut app, "/todos"));
        assert!(app.show_todos);
        assert!(!app.show_goal);
        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            "/goal"
        ));
        assert!(app.show_goal);
        assert!(!app.show_todos);
    }

    #[test]
    fn goal_panel_shows_the_goal_details_and_a_placeholder() {
        init_test_theme();
        let app = test_app_with_active_goal();
        let text = strip_ansi(&text::to_ansi(&render_goal_panel(&app)));
        assert!(text.contains("Goal"), "{text}");
        assert!(text.contains("active"), "{text}");
        assert!(text.contains("Objective: Ship /goal"), "{text}");
        assert!(text.contains("Progress: Panel wired"), "{text}");
        assert!(
            text.contains("Success: cargo test --package vanora-tui passes"),
            "{text}"
        );
        assert!(
            text.contains("Commands: /goal edit, /goal pause, /goal clear"),
            "{text}"
        );
        assert!(!text.contains("Plan"), "{text}");

        let empty = strip_ansi(&text::to_ansi(&render_goal_panel(&test_app())));
        assert!(empty.contains("No goal is currently set."), "{empty}");
        assert!(empty.contains("Set one with"), "{empty}");
    }

    fn tree_node(_id: EntryId, parent_id: Option<EntryId>, text: &str) -> SessionTreeNode {
        SessionTreeNode {
            parent_id,
            children: Vec::new(),
            text: text.to_owned(),
            label: None,
            label_timestamp: None,
        }
    }

    fn sample_session_tree() -> (SessionTreeState, EntryId, EntryId, EntryId) {
        let root = EntryId::new();
        let assistant = EntryId::new();
        let sibling = EntryId::new();
        let mut nodes = HashMap::new();
        nodes.insert(root, tree_node(root, None, "user: hello"));
        nodes.insert(
            assistant,
            tree_node(assistant, Some(root), "assistant: done"),
        );
        nodes.insert(sibling, tree_node(sibling, Some(root), "user: follow-up"));
        nodes.get_mut(&root).unwrap().children = vec![assistant, sibling];
        let mut active_path = HashSet::new();
        active_path.insert(root);
        active_path.insert(assistant);
        let tree = SessionTreeState {
            nodes,
            roots: vec![root],
            active_path,
            folded: HashSet::new(),
            leaf: Some(assistant),
            filter: SessionTreeFilter::Default,
            search_query: String::new(),
            show_label_timestamps: false,
        };
        (tree, root, assistant, sibling)
    }

    #[test]
    fn settings_rows_show_current_values_and_hide_remote_view_only_actions() {
        init_test_theme();
        let mut app = test_app();
        assert_eq!(
            available_settings_rows(&app),
            vec![
                SettingsRow::Model,
                SettingsRow::ThinkingLevel,
                SettingsRow::Theme,
                SettingsRow::AutoCompaction,
                SettingsRow::AutoRetry,
                SettingsRow::TaskCompletionNotifications,
                SettingsRow::SteeringMode,
                SettingsRow::FollowUpMode,
                SettingsRow::EditorPadding,
                SettingsRow::OutputPadding,
                SettingsRow::AutocompleteMaxVisible,
                SettingsRow::HideThinking,
                SettingsRow::QuietStartup,
                SettingsRow::DoubleEscape,
                SettingsRow::TreeFilter,
                SettingsRow::SkillCommands,
                SettingsRow::ShowImages,
                SettingsRow::ImageWidth,
                SettingsRow::AutoResizeImages,
                SettingsRow::BlockImages,
                SettingsRow::HardwareCursor,
                SettingsRow::TerminalProgress,
                SettingsRow::Scrollbar,
                SettingsRow::CopyOnSelect,
                SettingsRow::WheelScroll,
                SettingsRow::Mermaid,
                SettingsRow::CodeIndent,
            ]
        );
        assert_eq!(available_settings_rows(&app).len(), 27);
        assert_eq!(settings_row_value(&app, SettingsRow::AutoCompaction), "on");
        app.auto_retry_enabled = false;
        assert_eq!(settings_row_value(&app, SettingsRow::AutoRetry), "off");
        assert_eq!(
            settings_row_value(&app, SettingsRow::TaskCompletionNotifications),
            "background"
        );
        app.steering_mode = QueueMode::All;
        assert_eq!(settings_row_value(&app, SettingsRow::SteeringMode), "all");
        app.follow_up_mode = QueueMode::OneAtATime;
        assert_eq!(
            settings_row_value(&app, SettingsRow::FollowUpMode),
            "one-at-a-time"
        );
        assert_eq!(settings_row_value(&app, SettingsRow::EditorPadding), "0");
        assert_eq!(settings_row_value(&app, SettingsRow::OutputPadding), "1");
        assert_eq!(
            settings_row_value(&app, SettingsRow::AutocompleteMaxVisible),
            "5"
        );
        assert_eq!(settings_row_value(&app, SettingsRow::HideThinking), "off");
        assert_eq!(settings_row_value(&app, SettingsRow::QuietStartup), "off");
        assert_eq!(settings_row_value(&app, SettingsRow::DoubleEscape), "tree");
        assert_eq!(settings_row_value(&app, SettingsRow::TreeFilter), "default");
        assert_eq!(settings_row_value(&app, SettingsRow::SkillCommands), "on");
        assert_eq!(settings_row_value(&app, SettingsRow::ShowImages), "on");
        assert_eq!(settings_row_value(&app, SettingsRow::ImageWidth), "60");
        assert_eq!(
            settings_row_value(&app, SettingsRow::AutoResizeImages),
            "on"
        );
        assert_eq!(settings_row_value(&app, SettingsRow::BlockImages), "off");
        assert_eq!(settings_row_value(&app, SettingsRow::HardwareCursor), "off");
        assert_eq!(
            settings_row_value(&app, SettingsRow::TerminalProgress),
            "off"
        );
        assert_eq!(settings_row_value(&app, SettingsRow::Scrollbar), "auto");
        assert_eq!(settings_row_value(&app, SettingsRow::CopyOnSelect), "on");
        assert_eq!(settings_row_value(&app, SettingsRow::WheelScroll), "auto");
        assert_eq!(settings_row_value(&app, SettingsRow::Mermaid), "streaming");
        assert_eq!(settings_row_value(&app, SettingsRow::CodeIndent), "\"  \"");
        app.show_thinking_blocks = false;
        app.quiet_startup = true;
        app.double_escape_action = preferences::DoubleEscapeAction::Fork;
        app.tree_filter_mode = SessionTreeFilter::NoTools;
        app.enable_skill_commands = false;
        app.show_images = false;
        app.image_width_cells = 80;
        app.auto_resize_images = false;
        app.block_images = true;
        app.show_hardware_cursor = true;
        app.show_terminal_progress = true;
        app.scrollbar_mode = preferences::ScrollbarMode::Always;
        app.copy_on_select = false;
        app.wheel_scroll_lines = Some(5);
        assert_eq!(settings_row_value(&app, SettingsRow::HideThinking), "on");
        assert_eq!(settings_row_value(&app, SettingsRow::QuietStartup), "on");
        assert_eq!(settings_row_value(&app, SettingsRow::DoubleEscape), "fork");
        assert_eq!(
            settings_row_value(&app, SettingsRow::TreeFilter),
            "no-tools"
        );
        assert_eq!(settings_row_value(&app, SettingsRow::SkillCommands), "off");
        assert_eq!(settings_row_value(&app, SettingsRow::ShowImages), "off");
        assert_eq!(settings_row_value(&app, SettingsRow::ImageWidth), "80");
        assert_eq!(
            settings_row_value(&app, SettingsRow::AutoResizeImages),
            "off"
        );
        assert_eq!(settings_row_value(&app, SettingsRow::BlockImages), "on");
        assert_eq!(settings_row_value(&app, SettingsRow::HardwareCursor), "on");
        assert_eq!(
            settings_row_value(&app, SettingsRow::TerminalProgress),
            "on"
        );
        assert_eq!(settings_row_value(&app, SettingsRow::Scrollbar), "always");
        assert_eq!(settings_row_value(&app, SettingsRow::CopyOnSelect), "off");
        assert_eq!(settings_row_value(&app, SettingsRow::WheelScroll), "5");
        assert_eq!(next_queue_mode(QueueMode::All), QueueMode::OneAtATime);
        assert_eq!(next_queue_mode(QueueMode::OneAtATime), QueueMode::All);
        assert_eq!(queue_mode_label(QueueMode::All), "all");

        app.remote_access = Some(RemoteAccess::Grant {
            grant_id: "grant".to_owned(),
            session_id: "session".to_owned(),
            permission: RemoteGrantPermission::View,
            expires_at_ms: None,
        });
        assert_eq!(available_settings_rows(&app), vec![SettingsRow::Theme]);
    }

    #[test]
    fn session_tree_flattening_marks_active_path_and_folds_children() {
        let (mut tree, root, assistant, sibling) = sample_session_tree();
        let items = flatten_session_tree(&tree);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].entry_id, Some(root));
        assert_eq!(items[1].entry_id, Some(assistant));
        assert_eq!(items[2].entry_id, Some(sibling));
        assert!(items[0].label.contains("• user: hello"));
        assert!(items[0].label.contains("⊟ "));
        assert!(items[1].label.starts_with("├─ • assistant: done"));
        assert!(items[2].label.starts_with("└─ user: follow-up"));

        tree.folded.insert(root);
        let folded = flatten_session_tree(&tree);
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0].entry_id, Some(root));
        assert!(folded[0].folded);
        assert!(folded[0].has_children);
        assert!(folded[0].label.contains("⊞ "));
    }

    #[test]
    fn session_tree_fold_and_unfold_keep_selection_visible() {
        let (tree, root, assistant, sibling) = sample_session_tree();
        let mut picker = BranchPicker {
            session_id: SessionId::new(),
            kind: BranchPickerKind::Tree,
            items: flatten_session_tree(&tree),
            selected: 0,
            tree: Some(tree),
        };
        session_tree_fold_or_up(&mut picker);
        assert!(picker.tree.as_ref().unwrap().folded.contains(&root));
        assert_eq!(picker.items.len(), 1);
        assert_eq!(picker.items[picker.selected].entry_id, Some(root));

        session_tree_unfold_or_down(&mut picker);
        assert!(!picker.tree.as_ref().unwrap().folded.contains(&root));
        assert_eq!(picker.items.len(), 3);

        picker.selected = 1;
        session_tree_fold_or_up(&mut picker);
        assert_eq!(picker.items[picker.selected].entry_id, Some(root));

        picker.selected = 0;
        session_tree_unfold_or_down(&mut picker);
        assert_eq!(picker.items[picker.selected].entry_id, Some(assistant));
        assert_eq!(picker.items[2].entry_id, Some(sibling));
    }

    #[test]
    fn tool_summary_paths_shorten_home_and_workspace_without_changing_input() {
        let base = std::env::temp_dir().join(format!("vanora-paths-{}", uuid::Uuid::new_v4()));
        let workspace = base.join("workspace");
        let home = base.join("home");
        let file = workspace.join("src/main.rs");
        let file_text = file.to_string_lossy().into_owned();
        let home_file = home.join("notes.txt");
        let home_file_text = home_file.to_string_lossy().into_owned();

        assert_eq!(
            shorten_display_path(&file_text, Some(&workspace), Some(&home)),
            "src/main.rs"
        );
        assert_eq!(
            shorten_display_path(&home_file_text, Some(&workspace), Some(&home)),
            "~/notes.txt"
        );
        assert_eq!(
            shorten_display_path("src/main.rs", Some(&workspace), Some(&home)),
            "src/main.rs"
        );
        assert_eq!(
            shorten_display_path(&workspace.to_string_lossy(), Some(&workspace), Some(&home)),
            "."
        );

        let read = tool_detail("read", json!({ "path": file_text, "limit": 10 }));
        assert_eq!(
            tool_call_summary(&read, Some(&workspace)),
            "read: src/main.rs:1-10"
        );
        assert_eq!(
            read.input.get("path").and_then(Value::as_str),
            Some(file_text.as_str())
        );

        assert_eq!(
            shorten_paths_in_text(
                &format!("cat {} {}", file_text, home_file_text),
                Some(&workspace),
                Some(&home)
            ),
            "cat src/main.rs ~/notes.txt"
        );
        let bash = bash_detail(&format!("cat {}", file_text));
        assert_eq!(
            tool_call_summary(&bash, Some(&workspace)),
            "$ cat src/main.rs"
        );
        assert!(bash.input.get("command").and_then(Value::as_str).is_some());
    }

    #[test]
    fn compaction_entries_render_in_transcripts_and_session_trees() {
        let user = vanora_core::SessionEntry {
            id: vanora_core::EntryId::new(),
            parent_id: None,
            created_at_ms: 0,
            kind: "message".to_owned(),
            data: json!({"type": "user", "payload": "earlier prompt"}),
        };
        let compaction = vanora_core::SessionEntry {
            id: vanora_core::EntryId::new(),
            parent_id: Some(user.id),
            created_at_ms: 1,
            kind: COMPACTION_ENTRY_KIND.to_owned(),
            data: json!({
                "summary": "checkpoint summary text",
                "firstKeptEntryId": user.id.to_string(),
                "tokensBefore": 12_345,
                "details": {"kind": "vanora_compaction_checkpoint"},
                "fromHook": false
            }),
        };
        let snapshot = vanora_core::SessionSnapshot {
            id: vanora_core::SessionId::new(),
            created_at_ms: 0,
            metadata: vanora_core::SessionMetadata::empty(),
            active_leaf: Some(compaction.id),
            entries: vec![user, compaction],
        };

        let transcript = transcript_from_snapshot(&snapshot).unwrap();
        assert!(transcript.text.contains("[compaction summary]"));
        assert!(
            transcript
                .text
                .contains("estimated context before compaction: 12345 tokens")
        );
        assert!(transcript.text.contains("checkpoint summary text"));

        let (text, _) = session_tree_entry_text(
            COMPACTION_ENTRY_KIND,
            &json!({"summary": "checkpoint summary text", "tokensBefore": 12_345}),
            &HashMap::new(),
        );
        assert_eq!(text, "compaction: checkpoint summary text");
    }

    #[test]
    fn branch_summary_and_compaction_render_as_ordered_summary_cards() {
        let user = vanora_core::SessionEntry {
            id: vanora_core::EntryId::new(),
            parent_id: None,
            created_at_ms: 0,
            kind: "message".to_owned(),
            data: json!({"type": "user", "payload": "earlier prompt"}),
        };
        let assistant = vanora_core::SessionEntry {
            id: vanora_core::EntryId::new(),
            parent_id: Some(user.id),
            created_at_ms: 1,
            kind: "message".to_owned(),
            data: json!({
                "type": "assistant",
                "payload": {"content": [{"type": "text", "text": "earlier reply"}]}
            }),
        };
        let branch_summary = vanora_core::SessionEntry {
            id: vanora_core::EntryId::new(),
            parent_id: Some(assistant.id),
            created_at_ms: 2,
            kind: BRANCH_SUMMARY_ENTRY_KIND.to_owned(),
            data: json!({
                "fromId": assistant.id.to_string(),
                "summary": "branch summary text",
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 5,
                    "cache_read_tokens": 0,
                    "cache_write_tokens": 0,
                    "total_tokens": 15
                }
            }),
        };
        let compaction = vanora_core::SessionEntry {
            id: vanora_core::EntryId::new(),
            parent_id: Some(branch_summary.id),
            created_at_ms: 3,
            kind: COMPACTION_ENTRY_KIND.to_owned(),
            data: json!({
                "summary": "checkpoint summary text",
                "firstKeptEntryId": user.id.to_string(),
                "tokensBefore": 12_345,
                "fromHook": false
            }),
        };
        let snapshot = vanora_core::SessionSnapshot {
            id: vanora_core::SessionId::new(),
            created_at_ms: 0,
            metadata: vanora_core::SessionMetadata::empty(),
            active_leaf: Some(compaction.id),
            entries: vec![user, assistant, branch_summary.clone(), compaction],
        };

        let transcript = transcript_from_snapshot(&snapshot).unwrap();
        let text = &transcript.text;
        let rule = "─".repeat(SUMMARY_CARD_RULE_WIDTH);
        let rule_offsets = text
            .match_indices(&rule)
            .map(|(offset, _)| offset)
            .collect::<Vec<_>>();
        assert_eq!(
            rule_offsets.len(),
            4,
            "one top and bottom rule per card: {text}"
        );

        let branch_title = text.find("[branch summary]").expect("branch card title");
        let branch_from = text
            .find(&format!(
                "from {}",
                branch_summary.data["fromId"].as_str().unwrap()
            ))
            .expect("branch card source entry");
        let branch_tokens = text.find("· 15 tokens").expect("branch card tokens");
        let branch_body = text
            .find("branch summary text")
            .expect("branch summary body");
        let compaction_title = text
            .find("[compaction summary]")
            .expect("compaction card title");
        let compaction_tokens = text
            .find("estimated context before compaction: 12345 tokens")
            .expect("compaction card tokens");
        let compaction_body = text
            .find("checkpoint summary text")
            .expect("compaction summary body");
        let reply = text.find("earlier reply").expect("assistant reply");

        assert!(reply < rule_offsets[0], "branch card opens after the reply");
        assert!(rule_offsets[0] < branch_title);
        assert!(branch_title < branch_body);
        assert!(branch_body < branch_from);
        assert!(branch_from < branch_tokens);
        assert!(
            branch_tokens < rule_offsets[1],
            "branch card closes after its details"
        );
        assert!(rule_offsets[1] < compaction_title);
        assert!(compaction_title < compaction_body);
        assert!(compaction_body < compaction_tokens);
        assert!(
            compaction_tokens < rule_offsets[2],
            "compaction card closes after its details"
        );
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn empty_summary_cards_render_fallback_notices() {
        let branch_summary = vanora_core::SessionEntry {
            id: vanora_core::EntryId::new(),
            parent_id: None,
            created_at_ms: 0,
            kind: BRANCH_SUMMARY_ENTRY_KIND.to_owned(),
            data: json!({"fromId": "root", "summary": "   "}),
        };
        let compaction = vanora_core::SessionEntry {
            id: vanora_core::EntryId::new(),
            parent_id: Some(branch_summary.id),
            created_at_ms: 1,
            kind: COMPACTION_ENTRY_KIND.to_owned(),
            data: json!({"summary": "", "tokensBefore": 0}),
        };
        let snapshot = vanora_core::SessionSnapshot {
            id: vanora_core::SessionId::new(),
            created_at_ms: 0,
            metadata: vanora_core::SessionMetadata::empty(),
            active_leaf: Some(compaction.id),
            entries: vec![branch_summary, compaction],
        };

        let transcript = transcript_from_snapshot(&snapshot).unwrap();
        let text = &transcript.text;
        assert_eq!(
            text.matches(&"─".repeat(SUMMARY_CARD_RULE_WIDTH)).count(),
            4
        );
        assert!(text.contains("[branch summary]"));
        assert!(text.contains("from root"));
        assert!(text.contains("Branch summary with no text summary."));
        assert!(text.contains("[compaction summary]"));
        assert!(text.contains("Provider-native compaction with no text summary."));
        assert!(!text.contains("estimated context before compaction"));
    }

    #[test]
    fn session_tree_entry_text_marks_roles_kinds_and_labels() {
        let tools = HashMap::from([("call-1".to_owned(), "read".to_owned())]);
        let (text, label) = session_tree_entry_text(
            "message",
            &json!({"type": "user", "payload": "hello", "label": "first"}),
            &tools,
        );
        assert_eq!(text, "user: hello");
        assert_eq!(label.as_deref(), Some("first"));

        let (text, _) = session_tree_entry_text(
            "message",
            &json!({"type": "assistant", "payload": {"replay": {"content": [
                {"type": "text", "text": "done"}
            ]}}}),
            &tools,
        );
        assert_eq!(text, "assistant: done");

        let (text, _) = session_tree_entry_text(
            "message",
            &json!({"type": "tool_result", "payload": {"id": "call-1", "content": "file"}}),
            &tools,
        );
        assert_eq!(text, "tool_result read: file");

        let (text, _) = session_tree_entry_text(
            "model_change",
            &json!({"modelId": "provider/model"}),
            &tools,
        );
        assert_eq!(text, "[model: provider/model]");
        let (text, _) = session_tree_entry_text("todo_state", &json!({}), &tools);
        assert_eq!(text, "[todos]");
    }

    #[test]
    fn startup_resources_list_context_skills_prompts_and_themes() {
        init_test_theme();
        let base =
            std::env::temp_dir().join(format!("vanora-startup-resources-{}", uuid::Uuid::new_v4()));
        let workspace = base.join("project");
        let agent_user_dir = base.join("vanora/agents");
        std::fs::create_dir_all(workspace.join(".vanora/prompts")).unwrap();
        std::fs::create_dir_all(workspace.join(".vanora/skills/review")).unwrap();
        std::fs::write(workspace.join("AGENTS.md"), "instructions\n").unwrap();
        std::fs::write(workspace.join("CLAUDE.md"), "instructions\n").unwrap();
        std::fs::write(
            workspace.join(".vanora/prompts/plan.md"),
            "---\ndescription: Plan work\n---\nPlan the change.\n",
        )
        .unwrap();
        std::fs::write(
            workspace.join(".vanora/skills/review/SKILL.md"),
            "---\nname: review\ndescription: Review a diff\n---\nReview.\n",
        )
        .unwrap();

        let (templates, catalog) = discover_prompt_resources(&workspace, &agent_user_dir, &[], &[]);
        let resources = startup_resources(&workspace, &templates, &catalog);
        let labels = resources
            .iter()
            .map(|(label, _)| label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, ["Context", "Skills", "Prompts", "Themes"]);
        assert_eq!(resources[0].1, ["AGENTS.md", "CLAUDE.md"]);
        assert_eq!(resources[1].1, ["review"]);
        assert_eq!(resources[2].1, ["plan"]);
        assert!(resources[3].1.iter().any(|name| name == "dark"));
        assert!(resources[3].1.iter().any(|name| name == "light"));

        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn reload_rediscovers_prompt_templates_and_skills() {
        let base = std::env::temp_dir().join(format!("vanora-reload-{}", uuid::Uuid::new_v4()));
        let workspace = base.join("project");
        let agent_user_dir = base.join("vanora/agents");
        let prompts = base.join("vanora/prompts");
        let skills = base.join("vanora/skills");
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::create_dir_all(workspace.join(".vanora/prompts")).unwrap();
        std::fs::create_dir_all(workspace.join(".vanora/skills/review")).unwrap();
        std::fs::write(
            workspace.join(".vanora/prompts/plan.md"),
            "---\ndescription: Plan work\n---\nPlan the change.\n",
        )
        .unwrap();
        std::fs::write(
            workspace.join(".vanora/skills/review/SKILL.md"),
            "---\nname: review\ndescription: Review a diff\n---\nReview.\n",
        )
        .unwrap();

        let (templates, catalog) = discover_prompt_resources(&workspace, &agent_user_dir, &[], &[]);
        assert!(templates.commands().any(|command| command.name == "plan"));
        assert!(catalog.iter().any(|skill| skill.name == "review"));

        std::fs::write(
            workspace.join(".vanora/prompts/ship.md"),
            "---\ndescription: Ship work\n---\nShip it.\n",
        )
        .unwrap();
        std::fs::create_dir_all(workspace.join(".vanora/skills/ship")).unwrap();
        std::fs::write(
            workspace.join(".vanora/skills/ship/SKILL.md"),
            "---\nname: ship\ndescription: Ship a change\n---\nShip.\n",
        )
        .unwrap();
        let (templates, catalog) = discover_prompt_resources(&workspace, &agent_user_dir, &[], &[]);
        let items = prompt_resource_autocomplete_items(templates.commands(), catalog.iter(), true);
        assert!(items.iter().any(|item| item.value == "plan"));
        assert!(items.iter().any(|item| item.value == "ship"));
        assert!(items.iter().any(|item| item.value == "skill:review"));
        assert!(items.iter().any(|item| item.value == "skill:ship"));

        let without_skills =
            prompt_resource_autocomplete_items(templates.commands(), catalog.iter(), false);
        assert!(without_skills.iter().any(|item| item.value == "plan"));
        assert!(without_skills.iter().any(|item| item.value == "ship"));
        assert!(
            !without_skills
                .iter()
                .any(|item| item.value.starts_with("skill:")),
            "disable_skill_commands drops skill completions but keeps prompt templates"
        );

        std::fs::remove_dir_all(&base).unwrap();
    }
    #[test]
    fn settings_resource_paths_are_discovered_with_project_precedence() {
        let base =
            std::env::temp_dir().join(format!("vanora-resource-paths-{}", uuid::Uuid::new_v4()));
        let workspace = base.join("project");
        let agent_user_dir = base.join("vanora/agents");
        let configured_prompts = base.join("configured/prompts");
        let configured_skills = base.join("configured/skills");
        std::fs::create_dir_all(workspace.join(".vanora/prompts")).unwrap();
        std::fs::create_dir_all(workspace.join(".vanora/skills/project-skill")).unwrap();
        std::fs::create_dir_all(&configured_prompts).unwrap();
        std::fs::create_dir_all(&configured_skills).unwrap();
        std::fs::write(
            workspace.join(".vanora/prompts/ship.md"),
            "---\ndescription: Project ship\n---\nProject ship.",
        )
        .unwrap();
        std::fs::write(
            workspace.join(".vanora/skills/project-skill/SKILL.md"),
            "---\nname: project-skill\ndescription: Project skill\n---\nProject.",
        )
        .unwrap();
        std::fs::write(configured_prompts.join("ship.md"), "Configured ship.").unwrap();
        std::fs::write(configured_prompts.join("review.md"), "Configured review.").unwrap();
        std::fs::write(
            configured_skills.join("configured.md"),
            "---\nname: configured\ndescription: Configured skill\n---\nConfigured.",
        )
        .unwrap();

        let (templates, catalog) = discover_prompt_resources(
            &workspace,
            &agent_user_dir,
            std::slice::from_ref(&configured_prompts),
            std::slice::from_ref(&configured_skills),
        );
        assert!(templates.commands().any(|command| command.name == "review"));
        assert!(catalog.iter().any(|skill| skill.name == "configured"));
        // Project resources win over the additional settings paths.
        assert_eq!(
            templates
                .commands()
                .find(|command| command.name == "ship")
                .unwrap()
                .description,
            "Project ship"
        );
        assert!(catalog.iter().any(|skill| skill.name == "project-skill"));

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn tree_labels_and_timestamps_render_and_toggle() {
        let root = EntryId::new();
        let mut node = tree_node(root, None, "user: hello");
        node.label = Some("checkpoint".to_owned());
        node.label_timestamp = Some("2024-07-15T12:34:00.000Z".to_owned());
        let mut tree = SessionTreeState {
            nodes: HashMap::from([(root, node)]),
            roots: vec![root],
            active_path: HashSet::new(),
            folded: HashSet::new(),
            leaf: Some(root),
            filter: SessionTreeFilter::Default,
            search_query: String::new(),
            show_label_timestamps: false,
        };
        let items = flatten_session_tree(&tree);
        assert!(items[0].label.contains("[checkpoint] "));
        assert!(!items[0].label.contains("12:34"));

        let mut app = test_app();
        app.branch_picker = Some(BranchPicker {
            session_id: SessionId::new(),
            kind: BranchPickerKind::Tree,
            items,
            selected: 0,
            tree: Some(tree.clone()),
        });
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('T'), KeyModifiers::SHIFT),
                80
            ),
            Action::None
        ));
        let toggled = &app.branch_picker.as_ref().unwrap().items[0];
        assert!(toggled.label.contains("[checkpoint] "));
        assert!(
            toggled.label.contains("12:34"),
            "timestamp should render when enabled: {}",
            toggled.label
        );
        assert!(app.status.contains("label timestamps on"));

        tree.show_label_timestamps = false;
        let items = flatten_session_tree(&tree);
        assert!(!items[0].label.contains("12:34"));
    }

    #[test]
    fn tree_label_edit_key_opens_editor_and_dispatches_request() {
        let (tree, _root, assistant, _sibling) = sample_session_tree();
        let mut app = test_app();
        app.branch_picker = Some(BranchPicker {
            session_id: SessionId::new(),
            kind: BranchPickerKind::Tree,
            items: flatten_session_tree(&tree),
            selected: 1,
            tree: Some(tree),
        });
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('L'), KeyModifiers::SHIFT),
                80
            ),
            Action::None
        ));
        assert!(app.tree_label_edit.is_some());
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
                80
            ),
            Action::None
        ));
        match handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80,
        ) {
            Action::SetTreeLabel {
                target,
                label: Some(label),
            } => {
                assert_eq!(target, assistant);
                assert_eq!(label, "c");
            }
            _ => panic!("label edit should dispatch a SetTreeLabel action"),
        }

        app.tree_label_edit = Some(TreeLabelEditor {
            target: assistant,
            text: "stale".to_owned(),
            cursor: 5,
        });
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            80,
        );
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                80
            ),
            Action::SetTreeLabel {
                target,
                label: None
            } if target == assistant
        ));
    }

    #[test]
    fn remote_tree_labels_and_timestamps_are_parsed_from_get_tree_fields() {
        let target = EntryId::new().to_string();
        let tree = json!([{
            "entry": {
                "id": target,
                "parent_id": null,
                "kind": "message",
                "data": { "type": "user", "payload": "hello" }
            },
            "children": [],
            "label": "remote checkpoint",
            "labelTimestamp": "2024-07-15T12:34:00.000Z"
        }]);
        let mut state =
            session_tree_state_from_values(tree.as_array().unwrap(), Some(&target)).unwrap();
        let items = flatten_session_tree(&state);
        assert!(items[0].label.contains("[remote checkpoint] "));
        assert!(!items[0].label.contains("12:34"));
        state.show_label_timestamps = true;
        let items = flatten_session_tree(&state);
        assert!(items[0].label.contains("12:34"), "{}", items[0].label);
    }

    #[test]
    fn tui_referenced_theme_tokens_are_a_subset_of_pi_tokens() {
        const TUI_THEME_TOKENS: &[&str] = &[
            "accent",
            "border",
            "borderMuted",
            "success",
            "error",
            "warning",
            "muted",
            "dim",
            "text",
            "thinkingText",
            "selectedBg",
            "userMessageBg",
            "userMessageText",
            "toolPendingBg",
            "toolSuccessBg",
            "toolErrorBg",
            "toolTitle",
            "toolOutput",
            "mdHeading",
            "mdLink",
            "mdLinkUrl",
            "mdCode",
            "mdCodeBlock",
            "mdCodeBlockBorder",
            "mdQuote",
            "mdQuoteBorder",
            "mdHr",
            "mdListBullet",
            "toolDiffAdded",
            "toolDiffRemoved",
            "toolDiffContext",
            "syntaxComment",
            "syntaxKeyword",
            "syntaxFunction",
            "syntaxVariable",
            "syntaxString",
            "syntaxNumber",
            "syntaxType",
            "syntaxOperator",
            "syntaxPunctuation",
            "thinkingOff",
            "thinkingMinimal",
            "thinkingLow",
            "thinkingMedium",
            "thinkingHigh",
            "thinkingXhigh",
            "thinkingMax",
        ];
        let pi_tokens = theme::color_tokens().collect::<HashSet<_>>();
        for token in TUI_THEME_TOKENS {
            assert!(
                pi_tokens.contains(token),
                "TUI theme token {token:?} is not in Pi's schema"
            );
        }
    }

    #[test]
    fn tmux_hyperlink_probe_is_injectable_and_fails_closed() {
        assert!(tmux_termfeatures_list_hyperlinks("truecolor,hyperlinks"));
        assert!(tmux_termfeatures_list_hyperlinks(" hyperlinks , rgb"));
        assert!(!tmux_termfeatures_list_hyperlinks("truecolor"));
        assert!(!tmux_termfeatures_list_hyperlinks(""));

        assert!(hyperlink_capability(
            None,
            "xterm",
            "",
            "tmux-256color",
            true,
            || true
        ));
        assert!(!hyperlink_capability(
            None,
            "xterm",
            "",
            "tmux-256color",
            true,
            || false
        ));
        assert!(!hyperlink_capability(
            None,
            "screen",
            "",
            "screen-256color",
            false,
            || panic!("screen must not probe tmux")
        ));
        let probed = std::cell::Cell::new(false);
        let _ = hyperlink_capability(None, "xterm", "", "xterm", false, || {
            probed.set(true);
            false
        });
        assert!(!probed.get(), "non-tmux terminals must not probe tmux");
    }

    #[test]
    fn prompt_input_copy_status_names_the_whole_prompt() {
        let mut app = test_app();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        handle_prompt_input_copy(&mut app, 1, &event_tx);
        assert!(app.status.contains("Prompt input is empty"));

        app.handle_worker_event(UiEvent::ClipboardCopyFinished {
            text: "prompt".to_owned(),
            truncated: false,
            system_error: None,
            source: ClipboardCopySource::PromptInput,
        });
        assert!(app.status.contains("whole prompt input"));
    }

    #[test]
    fn transcript_selection_copy_status_names_the_selection() {
        let mut app = test_app();

        app.handle_worker_event(UiEvent::ClipboardCopyFinished {
            text: "one\ntwo".to_owned(),
            truncated: false,
            system_error: None,
            source: ClipboardCopySource::TranscriptSelection,
        });

        assert!(app.status.contains("transcript selection"));
    }

    #[test]
    fn session_rename_shortcut_prefills_name_and_esc_cancels() {
        let mut app = test_app();
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                80
            ),
            Action::None
        ));
        assert_eq!(app.prompt, "/name ");
        assert!(app.rename_prefill);
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                80
            ),
            Action::None
        ));
        assert!(app.prompt.is_empty());
        assert!(!app.rename_prefill);
        assert!(app.status.contains("cancelled"));
    }

    fn filtered_tree_fixture() -> (SessionTreeState, EntryId, EntryId, EntryId, EntryId) {
        let root = EntryId::new();
        let model = EntryId::new();
        let assistant = EntryId::new();
        let tool = EntryId::new();
        let mut nodes = HashMap::new();
        nodes.insert(root, tree_node(root, None, "user: hello"));
        nodes.insert(model, tree_node(model, Some(root), "[model: claude]"));
        nodes.insert(
            assistant,
            tree_node(assistant, Some(root), "assistant: done"),
        );
        nodes.insert(tool, tree_node(tool, Some(root), "tool_result read: file"));
        nodes.get_mut(&root).unwrap().children = vec![model, assistant, tool];
        nodes.get_mut(&assistant).unwrap().label = Some("answer".to_owned());
        let mut active_path = HashSet::new();
        active_path.insert(root);
        let tree = SessionTreeState {
            nodes,
            roots: vec![root],
            active_path,
            folded: HashSet::new(),
            leaf: Some(assistant),
            filter: SessionTreeFilter::Default,
            search_query: String::new(),
            show_label_timestamps: false,
        };
        (tree, root, model, assistant, tool)
    }

    #[test]
    fn session_tree_filters_and_search_control_flattened_items() {
        let (mut tree, root, model, assistant, tool) = filtered_tree_fixture();
        let ids = |items: &[BranchPickerItem]| {
            items
                .iter()
                .filter_map(|item| item.entry_id)
                .collect::<Vec<_>>()
        };

        let default = flatten_session_tree(&tree);
        assert!(ids(&default).contains(&root));
        assert!(!ids(&default).contains(&model));
        assert!(ids(&default).contains(&assistant));
        assert!(ids(&default).contains(&tool));

        tree.filter = SessionTreeFilter::NoTools;
        let no_tools = flatten_session_tree(&tree);
        assert!(!ids(&no_tools).contains(&tool));
        assert!(ids(&no_tools).contains(&assistant));

        tree.filter = SessionTreeFilter::UserOnly;
        let user_only = flatten_session_tree(&tree);
        assert_eq!(ids(&user_only), vec![root]);

        tree.filter = SessionTreeFilter::LabeledOnly;
        let labeled = flatten_session_tree(&tree);
        assert_eq!(ids(&labeled), vec![assistant]);

        tree.filter = SessionTreeFilter::All;
        assert_eq!(
            flatten_session_tree(&tree).len(),
            4,
            "all should show bookkeeping entries"
        );

        tree.filter = SessionTreeFilter::Default;
        tree.search_query = "done".to_owned();
        let searched = flatten_session_tree(&tree);
        assert_eq!(ids(&searched), vec![assistant]);

        tree.search_query = "user hello".to_owned();
        let searched = flatten_session_tree(&tree);
        assert_eq!(ids(&searched), vec![root]);
    }

    #[test]
    fn session_tree_filter_keys_and_typing_update_the_picker() {
        let (tree, _root, _model, assistant, tool) = filtered_tree_fixture();
        let item_ids = |picker: &BranchPicker| {
            picker
                .items
                .iter()
                .filter_map(|item| item.entry_id)
                .collect::<Vec<_>>()
        };
        let mut app = test_app();
        app.branch_picker = Some(BranchPicker {
            session_id: SessionId::new(),
            kind: BranchPickerKind::Tree,
            items: flatten_session_tree(&tree),
            selected: 0,
            tree: Some(tree),
        });
        let key = |code, modifiers| KeyEvent::new(code, modifiers);

        handle_key(&mut app, key(KeyCode::Char('t'), KeyModifiers::CONTROL), 80);
        let picker = app.branch_picker.as_ref().unwrap();
        assert_eq!(
            picker.tree.as_ref().unwrap().filter,
            SessionTreeFilter::NoTools
        );
        assert!(!item_ids(picker).contains(&tool));

        handle_key(&mut app, key(KeyCode::Char('u'), KeyModifiers::CONTROL), 80);
        assert_eq!(
            app.branch_picker
                .as_ref()
                .unwrap()
                .tree
                .as_ref()
                .unwrap()
                .filter,
            SessionTreeFilter::UserOnly
        );
        assert_eq!(
            item_ids(app.branch_picker.as_ref().unwrap()).len(),
            1,
            "user-only tree should expose just the user entry"
        );

        handle_key(&mut app, key(KeyCode::Char('d'), KeyModifiers::CONTROL), 80);
        for character in "done".chars() {
            handle_key(
                &mut app,
                key(KeyCode::Char(character), KeyModifiers::NONE),
                80,
            );
        }
        let picker = app.branch_picker.as_ref().unwrap();
        assert_eq!(
            picker.tree.as_ref().unwrap().search_query,
            "done".to_owned()
        );
        assert_eq!(item_ids(picker), vec![assistant]);

        handle_key(&mut app, key(KeyCode::Esc, KeyModifiers::NONE), 80);
        let picker = app.branch_picker.as_ref().unwrap();
        assert!(picker.tree.as_ref().unwrap().search_query.is_empty());
        assert_eq!(
            picker.tree.as_ref().unwrap().filter,
            SessionTreeFilter::Default
        );
    }

    #[test]
    fn pi_select_actions_route_picker_navigation_and_confirmation() {
        let path = std::env::temp_dir().join(format!(
            "vanora-tui-pi-select-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(
            &path,
            r#"{
                "tui.select.down": "f2",
                "tui.select.pageDown": "f3",
                "tui.select.confirm": "f4",
                "tui.select.cancel": "f5"
            }"#,
        )
        .unwrap();
        let mut app = test_app();
        app.keymap = keymap::KeymapCell::new(Some(path.clone()));
        app.model_picker = Some(ModelPicker {
            items: vec![
                prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
                prompt_model_autocomplete_item("anthropic", "claude", Some("Claude")),
            ],
            query: String::new(),
            selected: 0,
        });
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        handle_key(&mut app, key(KeyCode::F(2)), 80);
        assert_eq!(app.model_picker.as_ref().unwrap().selected, 1);
        handle_key(&mut app, key(KeyCode::Down), 80);
        assert_eq!(
            app.model_picker.as_ref().unwrap().selected,
            1,
            "the remapped-away Down key must not still move the selection"
        );
        handle_key(&mut app, key(KeyCode::F(3)), 80);
        assert_eq!(app.model_picker.as_ref().unwrap().selected, 1);
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::F(4)), 80),
            Action::SelectModel(value) if value == "openai/gpt-5"
        ));

        app.model_picker = Some(ModelPicker {
            items: vec![prompt_model_autocomplete_item("openai", "gpt-5", None)],
            query: String::new(),
            selected: 0,
        });
        handle_key(&mut app, key(KeyCode::F(5)), 80);
        assert!(app.model_picker.is_none());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn model_picker_tab_toggles_scope_when_scoped_models_exist() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let items = || {
            vec![
                prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
                prompt_model_autocomplete_item("anthropic", "claude", Some("Claude")),
                prompt_model_autocomplete_item("google", "gemini", Some("Gemini")),
            ]
        };
        let scoped = || {
            vec![
                ScopedModel {
                    provider: "openai".to_owned(),
                    model_id: "gpt-5".to_owned(),
                    thinking_level: None,
                },
                ScopedModel {
                    provider: "anthropic".to_owned(),
                    model_id: "claude".to_owned(),
                    thinking_level: None,
                },
            ]
        };

        // Without a scoped list the picker stays on All and Tab has no effect.
        let mut app = test_app();
        app.model_autocomplete_items = items();
        open_model_picker(&mut app);
        assert_eq!(app.model_picker_scope, ModelScope::All);
        handle_key(&mut app, key(KeyCode::Tab), 80);
        assert_eq!(app.model_picker_scope, ModelScope::All);
        assert!(app.model_picker.is_some());

        // A non-empty scoped list opens on Scoped and Tab switches between both lists.
        let mut app = test_app();
        app.current_model_value = Some("anthropic/claude".to_owned());
        app.model_autocomplete_items = items();
        app.scoped_models = scoped();
        open_model_picker(&mut app);
        assert_eq!(app.model_picker_scope, ModelScope::Scoped);
        let selected = |app: &App| {
            let picker = app.model_picker.as_ref().expect("picker stays open");
            let filtered = filtered_model_picker_items(
                &picker.items,
                &picker.query,
                app.model_picker_scope,
                &app.scoped_models,
            );
            filtered[picker.selected].value.clone()
        };
        assert_eq!(selected(&app), "anthropic/claude");

        handle_key(&mut app, key(KeyCode::Tab), 80);
        assert_eq!(app.model_picker_scope, ModelScope::All);
        assert_eq!(selected(&app), "anthropic/claude");

        handle_key(&mut app, key(KeyCode::Tab), 80);
        assert_eq!(app.model_picker_scope, ModelScope::Scoped);
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Enter), 80),
            Action::SelectModel(value) if value == "anthropic/claude"
        ));
    }

    #[test]
    fn ctrl_s_without_a_model_match_keeps_the_picker_open() {
        let mut app = test_app();
        app.model_picker = Some(ModelPicker {
            items: Vec::new(),
            query: String::new(),
            selected: 0,
        });
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
                80
            ),
            Action::None
        ));
        assert!(app.model_picker.is_some());
        assert_eq!(app.status, "No matching models");
    }

    #[test]
    fn context_reload_status_reports_changed_unchanged_and_failure() {
        let mut app = test_app();
        app.reload_status_pending = Some("Reloaded resources".to_owned());
        app.handle_worker_event(UiEvent::ContextReloadFinished {
            changed: true,
            error: None,
        });
        assert!(app.status.contains("Reloaded resources"));
        assert!(app.status.contains("context/instruction files reloaded"));

        app.reload_status_pending = Some("Reloaded resources".to_owned());
        app.handle_worker_event(UiEvent::ContextReloadFinished {
            changed: false,
            error: None,
        });
        assert!(app.status.contains("context/instruction files unchanged"));

        app.reload_status_pending = Some("Reloaded resources".to_owned());
        app.handle_worker_event(UiEvent::ContextReloadFinished {
            changed: false,
            error: Some("permission denied".to_owned()),
        });
        assert!(app.status.contains("were not reloaded"));
    }

    #[test]
    fn session_picker_rename_dispatches_for_the_selected_session() {
        let mut app = test_app();
        let id = SessionId::new();
        app.session_picker = Some(SessionPicker {
            items: vec![SessionPickerItem {
                id,
                name: "old".to_owned(),
                entries: 1,
                cwd: None,
            }],
            selected: 0,
            rename: None,
            query: String::new(),
            scope: SessionScope::All,
            pending_delete: None,
            sort: SessionSort::Recent,
            current_dir: None,
        });
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                80
            ),
            Action::None
        ));
        assert!(app.session_picker.as_ref().unwrap().rename.is_some());
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
                80
            ),
            Action::None
        ));
        match handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80,
        ) {
            Action::RenameSession { session_id, name } => {
                assert_eq!(session_id, id);
                assert_eq!(name, "oldx");
            }
            _ => panic!("session picker rename should dispatch RenameSession"),
        }
    }

    fn session_picker_with(
        items: Vec<SessionPickerItem>,
        current_dir: Option<PathBuf>,
    ) -> SessionPicker {
        SessionPicker {
            items,
            selected: 0,
            rename: None,
            query: String::new(),
            scope: SessionScope::All,
            pending_delete: None,
            sort: SessionSort::Recent,
            current_dir,
        }
    }

    fn session_item(id: SessionId, name: &str, cwd: Option<&str>) -> SessionPickerItem {
        SessionPickerItem {
            id,
            name: name.to_owned(),
            entries: 1,
            cwd: cwd.map(PathBuf::from),
        }
    }

    #[test]
    fn session_picker_query_filters_and_backspace_restores_the_list() {
        let alpha = SessionId::new();
        let beta = SessionId::new();
        let mut app = test_app();
        app.session_picker = Some(session_picker_with(
            vec![
                session_item(alpha, "alpha notes", None),
                session_item(beta, "beta notes", None),
            ],
            None,
        ));

        for character in "BETA".chars() {
            assert!(matches!(
                handle_key(
                    &mut app,
                    KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                    80,
                ),
                Action::None
            ));
        }
        let picker = app.session_picker.as_ref().expect("the picker stays open");
        assert_eq!(picker.query, "BETA");
        assert_eq!(picker.selected, 0, "typing resets the selection");
        let filtered = filtered_session_picker_items(
            &picker.items,
            &picker.query,
            picker.scope,
            picker.current_dir.as_deref(),
            picker.sort,
        );
        assert_eq!(
            filtered.iter().map(|item| item.id).collect::<Vec<_>>(),
            vec![beta],
            "the name matches case-insensitively"
        );

        for _ in 0..4 {
            assert!(matches!(
                handle_key(
                    &mut app,
                    KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                    80,
                ),
                Action::None
            ));
        }
        let picker = app.session_picker.as_ref().expect("the picker stays open");
        assert_eq!(picker.query, "");
        assert_eq!(picker.selected, 0);
        assert_eq!(
            filtered_session_picker_items(
                &picker.items,
                &picker.query,
                picker.scope,
                picker.current_dir.as_deref(),
                picker.sort,
            )
            .len(),
            2,
            "an empty query shows every session again"
        );

        for character in "beta".chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                80,
            );
        }
        match handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80,
        ) {
            Action::ResumeTab(id) => assert_eq!(id, beta),
            _ => panic!("Enter resumes the filtered session"),
        }
    }

    #[test]
    fn session_picker_tab_scopes_to_the_current_directory() {
        let local = SessionId::new();
        let elsewhere = SessionId::new();
        let current = PathBuf::from("/work/project");
        let items = vec![
            session_item(local, "local", Some("/work/project")),
            session_item(elsewhere, "elsewhere", Some("/work/other")),
        ];
        assert_eq!(
            filtered_session_picker_items(
                &items,
                "",
                SessionScope::Current,
                None,
                SessionSort::Recent
            )
            .len(),
            2,
            "Current without a working directory behaves like All"
        );

        let mut app = test_app();
        app.session_picker = Some(SessionPicker {
            selected: 1,
            ..session_picker_with(items, Some(current))
        });
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
                80,
            ),
            Action::None
        ));
        let picker = app.session_picker.as_ref().expect("the picker stays open");
        assert_eq!(picker.scope, SessionScope::Current);
        assert_eq!(picker.selected, 0, "the scope change resets the selection");
        match handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80,
        ) {
            Action::ResumeTab(id) => assert_eq!(id, local),
            _ => panic!("Enter resumes the session in the current directory"),
        }
    }

    #[test]
    fn session_picker_rename_uses_the_filtered_selection() {
        let alpha = SessionId::new();
        let beta = SessionId::new();
        let mut app = test_app();
        app.session_picker = Some(session_picker_with(
            vec![
                session_item(alpha, "alpha notes", None),
                session_item(beta, "beta notes", None),
            ],
            None,
        ));
        for character in "beta".chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                80,
            );
        }
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                80,
            ),
            Action::None
        ));
        let rename = app
            .session_picker
            .as_ref()
            .and_then(|picker| picker.rename.as_ref())
            .expect("Ctrl+R opens the rename editor");
        assert_eq!(rename.session_id, beta);
        assert_eq!(rename.name, "beta notes");
    }

    #[test]
    fn session_picker_sorts_by_recent_or_name() {
        let zeta = SessionId::new();
        let alpha = SessionId::new();
        let beta = SessionId::new();
        let mut app = test_app();
        app.session_picker = Some(session_picker_with(
            vec![
                session_item(zeta, "zeta", None),
                session_item(alpha, "alpha", None),
                session_item(beta, "Beta", None),
            ],
            None,
        ));
        let picker = app.session_picker.as_ref().unwrap();
        assert_eq!(picker.sort, SessionSort::Recent);
        assert_eq!(
            filtered_session_picker_items(
                &picker.items,
                &picker.query,
                picker.scope,
                picker.current_dir.as_deref(),
                picker.sort,
            )
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
            [zeta, alpha, beta],
            "Recent keeps the store order"
        );

        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
                80,
            ),
            Action::None
        ));
        let picker = app.session_picker.as_ref().unwrap();
        assert_eq!(picker.sort, SessionSort::Name);
        assert_eq!(picker.selected, 0, "the sort change resets the selection");
        assert_eq!(
            filtered_session_picker_items(
                &picker.items,
                &picker.query,
                picker.scope,
                picker.current_dir.as_deref(),
                picker.sort,
            )
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
            [alpha, beta, zeta],
            "Name sorts case-insensitively"
        );
        match handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80,
        ) {
            Action::ResumeTab(id) => assert_eq!(id, alpha),
            _ => panic!("Enter resumes the first session in name order"),
        }
    }

    #[test]
    fn session_picker_delete_requires_confirmation() {
        let alpha = SessionId::new();
        let beta = SessionId::new();
        let mut app = test_app();
        app.session_picker = Some(session_picker_with(
            vec![
                session_item(alpha, "alpha", None),
                session_item(beta, "beta", None),
            ],
            None,
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                80,
            ),
            Action::None
        ));
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
                80,
            ),
            Action::None
        ));
        let picker = app.session_picker.as_ref().unwrap();
        assert_eq!(picker.pending_delete, Some(beta));
        assert_eq!(picker.query, "", "Ctrl+D is not typed into the query");

        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
                80,
            ),
            Action::None
        ));
        let picker = app.session_picker.as_ref().unwrap();
        assert_eq!(picker.pending_delete, Some(beta));
        assert_eq!(
            picker.query, "",
            "other keys do not edit the query while confirming"
        );

        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                80,
            ),
            Action::None
        ));
        assert_eq!(
            app.session_picker.as_ref().unwrap().pending_delete,
            None,
            "Esc cancels the deletion"
        );

        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
                80,
            ),
            Action::None
        ));
        match handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80,
        ) {
            Action::DeleteSession(id) => assert_eq!(id, beta),
            _ => panic!("Enter confirms the pending deletion"),
        }
        let picker = app
            .session_picker
            .as_ref()
            .expect("the picker stays open for the delete result");
        assert_eq!(picker.pending_delete, None);
    }

    #[test]
    fn remote_tree_command_requests_get_tree_through_the_session_task() {
        let mut app = test_app();
        let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
        assert!(handle_tui_tree_command(
            &mut app,
            None,
            None,
            true,
            &setting_tx,
            "/tree"
        ));
        assert!(matches!(
            setting_rx.try_recv(),
            Ok(SessionSettingRequest::LoadTree)
        ));
        assert!(app.status.contains("Loading remote session tree"));
    }

    #[test]
    fn reload_refuses_active_runs_and_compaction() {
        let mut app = test_app();
        assert_eq!(reload_block_reason(&app), None);

        app.state = RunState::Running;
        assert_eq!(
            reload_block_reason(&app),
            Some("Reload is unavailable while a run is active")
        );

        app.state = RunState::Editing;
        app.manual_compaction_pending = true;
        assert_eq!(
            reload_block_reason(&app),
            Some("Reload is unavailable while compaction is active")
        );

        app.manual_compaction_pending = false;
        app.bash_running = true;
        assert_eq!(
            reload_block_reason(&app),
            Some("Reload is unavailable while a bash command is running")
        );
        app.bash_running = false;

        assert_eq!(reload_warning_summary(&[]), "");
        assert_eq!(
            reload_warning_summary(&["theme bad".to_owned(), "key bad".to_owned()]),
            " · 2 warning(s): theme bad; key bad"
        );
    }

    #[test]
    fn pi_editor_actions_dispatch_through_keymap_overrides() {
        let path = std::env::temp_dir().join(format!(
            "vanora-tui-pi-actions-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(
            &path,
            r#"{
                "app.clear": "f2",
                "app.exit": "f3",
                "app.interrupt": "f7",
                "tui.input.submit": "f5",
                "tui.editor.deleteWordBackward": "f6",
                "tui.editor.undo": "f8",
                "tui.editor.redo": "f9"
            }"#,
        )
        .unwrap();
        let mut app = test_app();
        app.keymap = keymap::KeymapCell::new(Some(path.clone()));
        let key = |code, modifiers| KeyEvent::new(code, modifiers);

        app.prompt = "draft".to_owned();
        app.cursor = 5;
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::F(2), KeyModifiers::NONE), 80),
            Action::None
        ));
        assert!(app.prompt.is_empty());

        app.prompt = "alpha beta".to_owned();
        app.cursor = app.prompt.graphemes(true).count();
        handle_key(&mut app, key(KeyCode::F(6), KeyModifiers::NONE), 80);
        assert_eq!(app.prompt, "alpha ");

        handle_key(&mut app, key(KeyCode::Char('x'), KeyModifiers::NONE), 80);
        assert_eq!(app.prompt, "alpha x");
        handle_key(&mut app, key(KeyCode::F(8), KeyModifiers::NONE), 80);
        assert_eq!(app.prompt, "alpha ");
        handle_key(&mut app, key(KeyCode::F(9), KeyModifiers::NONE), 80);
        assert_eq!(app.prompt, "alpha x");

        app.prompt.clear();
        app.cursor = 0;
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::F(3), KeyModifiers::NONE), 80),
            Action::Quit
        ));

        app.state = RunState::Running;
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::F(7), KeyModifiers::NONE), 80),
            Action::Cancel
        ));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Esc, KeyModifiers::NONE), 80),
            Action::None
        ));

        app.state = RunState::Editing;
        app.prompt = "hello".to_owned();
        app.cursor = 5;
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::F(5), KeyModifiers::NONE), 80),
            Action::Submit(prompt) if prompt == "hello"
        ));
        let _ = std::fs::remove_file(path);
    }

    // Frozen ANSI copies of the panel and preview producers, kept beside the line oracles that
    // compare against them. The cleanup slice deletes them together with the string path.
    fn legacy_render_image_preview(image: &Value) -> String {
        use std::fmt::Write as _;

        let Some(mime_type) = image
            .get("mimeType")
            .or_else(|| image.get("mime_type"))
            .and_then(Value::as_str)
        else {
            return "[Image preview unavailable: missing MIME type.]".to_owned();
        };
        let safe_mime_type = sanitize_single_line(mime_type);
        let Some(format) = tool_image_format(mime_type) else {
            return format!("[Image preview unavailable: unsupported {safe_mime_type} format.]\n");
        };
        let Some(encoded) = image.get("data").and_then(Value::as_str) else {
            return format!("[Image preview unavailable: invalid {safe_mime_type} data.]\n");
        };
        if encoded.len() > MAX_IMAGE_BASE64_BYTES {
            return format!("[Image preview skipped: {safe_mime_type} payload is too large.]\n");
        }
        let Ok(bytes) = STANDARD.decode(encoded) else {
            return format!("[Image preview unavailable: invalid {safe_mime_type} data.]\n");
        };
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
        limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
        limits.max_alloc = Some(MAX_IMAGE_DECODED_BYTES);
        reader.limits(limits);
        let Ok(decoded) = reader.decode() else {
            return format!("[Image preview unavailable: could not decode {safe_mime_type}.]\n");
        };
        let (source_width, source_height) = decoded.dimensions();
        let thumbnail = decoded.thumbnail(TOOL_IMAGE_THUMBNAIL_WIDTH, TOOL_IMAGE_THUMBNAIL_HEIGHT);
        let mut preview =
            format!("Image preview · {safe_mime_type} · {source_width}×{source_height}\n");
        for y in (0..thumbnail.height()).step_by(2) {
            for x in 0..thumbnail.width() {
                let top = blend_preview_pixel(thumbnail.get_pixel(x, y).0);
                let bottom = (y + 1 < thumbnail.height())
                    .then(|| blend_preview_pixel(thumbnail.get_pixel(x, y + 1).0));
                let _ = match bottom {
                    Some(bottom) => write!(
                        preview,
                        "\x1b[38;2;{};{};{};48;2;{};{};{}m▀",
                        top[0], top[1], top[2], bottom[0], bottom[1], bottom[2]
                    ),
                    None => write!(preview, "\x1b[38;2;{};{};{};49m▀", top[0], top[1], top[2]),
                };
            }
            preview.push_str("\x1b[0m\n");
        }
        preview
    }

    fn legacy_render_durable_panel(panel: &DurablePanel) -> String {
        let mut text = String::new();
        if let Some(detail) = &panel.detail {
            text.push_str(&theme::foreground(
                "accent",
                "\n── Durable task detail ──\n",
            ));
            for (label, value) in durable_detail_fields(detail) {
                text.push_str(&format!("  {label}: {}\n", sanitize_terminal_text(&value)));
            }
            text.push_str(&theme::foreground("accent", "\n── Durable transcript ──\n"));
            if detail.entries.is_empty() {
                text.push_str(&theme::foreground(
                    "muted",
                    if detail.loading {
                        "  Loading transcript…\n"
                    } else {
                        "  No transcript entries on this page.\n"
                    },
                ));
            } else {
                for entry in &detail.entries {
                    text.push_str(&format!("  {}\n", durable_entry_row(entry)));
                }
            }
            if detail.loading && !detail.entries.is_empty() {
                text.push_str(&theme::foreground("muted", "  Loading next page…\n"));
            } else if detail.next_after.is_some() {
                text.push_str(&theme::foreground(
                    "muted",
                    "  n load next transcript page\n",
                ));
            } else {
                text.push_str(&theme::foreground("muted", "  End of transcript\n"));
            }
            text.push_str(&theme::foreground(
                "muted",
                "  Read-only · no submit, abort, or signal actions\n",
            ));
            return text;
        }

        text.push_str(&theme::foreground("accent", "\n── Durable tasks ──\n"));
        if panel.tasks.is_empty() {
            text.push_str(&theme::foreground(
                "muted",
                if panel.loading {
                    "  Loading Durable tasks…\n"
                } else {
                    "  No Durable tasks.\n"
                },
            ));
        } else {
            const VISIBLE_TASKS: usize = 10;
            let start = panel
                .selected
                .saturating_sub(VISIBLE_TASKS / 2)
                .min(panel.tasks.len().saturating_sub(VISIBLE_TASKS));
            for (index, task) in panel
                .tasks
                .iter()
                .enumerate()
                .skip(start)
                .take(VISIBLE_TASKS)
            {
                let marker = if index == panel.selected { "›" } else { " " };
                let line = format!("{marker} {}", durable_task_row(task));
                if index == panel.selected {
                    text.push_str(&theme::foreground("text", &line));
                } else {
                    text.push_str(&theme::foreground("muted", &line));
                }
                text.push('\n');
            }
            if panel.tasks.len() > VISIBLE_TASKS {
                text.push_str(&theme::foreground(
                    "muted",
                    &format!("  ({}/{})\n", panel.selected + 1, panel.tasks.len()),
                ));
            }
        }
        if panel.loading && !panel.tasks.is_empty() {
            text.push_str(&theme::foreground("muted", "  Refreshing…\n"));
        }
        text.push_str(&theme::foreground(
            "muted",
            "  Read-only · no submit, abort, or signal actions\n",
        ));
        text
    }

    fn legacy_render_goal_panel(app: &App) -> String {
        goal_panel_lines(app).join("\n")
    }

    fn legacy_render_todos_panel(app: &App) -> String {
        let items = app.todo_state.items();
        let completed = items
            .iter()
            .filter(|item| item.status == TodoStatus::Completed)
            .count();
        let mut lines = vec![format!(
            "{} {}  {completed}/{} completed",
            theme::foreground("dim", "•"),
            theme::foreground("text", "Plan"),
            items.len()
        )];
        if items.is_empty() {
            lines.push(format!(
                "  {} (no steps provided)",
                theme::foreground("dim", "└")
            ));
        } else {
            for (index, item) in items.iter().enumerate() {
                lines.push(plan_step_line(index == 0, item));
            }
        }
        lines.join("\n")
    }

    fn legacy_render_access_panel(panel: &AccessPanel) -> String {
        let mut text = format!(
            "── Server access and sharing ──\nSession: {}\n\n",
            sanitize_terminal_text(&panel.session_id)
        );
        match &panel.identity {
            RemoteAccess::Owner => {
                text.push_str("Identity: server owner\n\nActive sharing grants:\n");
                if panel.grants.is_empty() {
                    text.push_str("  (none)\n");
                } else {
                    for (index, grant) in panel.grants.iter().enumerate() {
                        let marker = if index == panel.selected { "›" } else { " " };
                        let expires_at = grant.expires_at_ms.map_or_else(
                            || "never".to_owned(),
                            |expires| format!("{expires} ms since Unix epoch"),
                        );
                        text.push_str(&format!(
                            "{marker} {} · grant {} · created {} ms · expires {expires_at}\n",
                            grant.permission,
                            sanitize_terminal_text(&grant.grant_id),
                            grant.created_at_ms
                        ));
                    }
                }
                text.push_str("\nView grants can read this session. Full grants can send prompts and control it.\n");
            }
            RemoteAccess::Grant {
                grant_id,
                session_id,
                permission,
                expires_at_ms,
            } => {
                text.push_str("Identity: guest bearer grant\n");
                text.push_str(&format!("Permission: {permission}\n"));
                text.push_str(&format!(
                    "Grant ID: {}\nSession: {}\n",
                    sanitize_terminal_text(grant_id),
                    sanitize_terminal_text(session_id)
                ));
                if let Some(expires_at_ms) = expires_at_ms {
                    text.push_str(&format!(
                        "Expires at: {expires_at_ms} ms since Unix epoch\n"
                    ));
                } else {
                    text.push_str("Expires: never\n");
                }
                text.push_str("This token applies to this session only.\n");
            }
        }
        if let Some(created) = &panel.created_token {
            text.push_str(&format!(
                "\n── New {} bearer token · shown once ──\n{}\n\nCopy or record it now; the server cannot retrieve it later.\n",
                created.grant.permission,
                sanitize_terminal_text(&created.bearer_token)
            ));
        }
        if let Some(grant_id) = &panel.revoke_confirmation {
            text.push_str(&format!(
                "\nConfirm revocation of grant {}? Press y to revoke or n to cancel.\n",
                sanitize_terminal_text(grant_id)
            ));
        }
        text
    }

    /// The widths every panel oracle compares at.
    const PANEL_WIDTHS: [usize; 3] = [40, 80, 120];

    /// The rows a panel, preview or login body hands to the transcript: the body wrapped the way
    /// `draw` wraps it before the overlay is appended.
    fn panel_rows(lines: &[Line<'static>], width: usize) -> Vec<Line<'static>> {
        text::wrap_ansi(&text::to_ansi(lines), width)
    }

    fn durable_detail(
        entries: Vec<RemoteDurableEntry>,
        next_after: Option<i64>,
        loading: bool,
    ) -> DurableTaskDetail {
        DurableTaskDetail {
            task: durable_task(7),
            entries,
            next_after,
            loading,
        }
    }

    fn durable_panel_fixtures() -> Vec<(&'static str, DurablePanel)> {
        let list = |tasks: Vec<RemoteDurableTask>, selected: usize, loading: bool| DurablePanel {
            tasks,
            selected,
            loading,
            detail: None,
        };
        let detail = |entries: Vec<RemoteDurableEntry>, next_after: Option<i64>, loading: bool| {
            DurablePanel {
                tasks: Vec::new(),
                selected: 0,
                loading: false,
                detail: Some(durable_detail(entries, next_after, loading)),
            }
        };
        vec![
            ("loading list", list(Vec::new(), 0, true)),
            ("empty list", list(Vec::new(), 0, false)),
            (
                "task list",
                list((1..=3).map(durable_task).collect(), 1, false),
            ),
            (
                "paged list while refreshing",
                list((1..=14).map(durable_task).collect(), 12, true),
            ),
            (
                "detail loading its first page",
                detail(Vec::new(), None, true),
            ),
            (
                "detail with a next page",
                detail(vec![durable_entry(11), durable_entry(12)], Some(12), false),
            ),
            (
                "detail at the end of the transcript",
                detail(vec![durable_entry(11)], None, false),
            ),
            (
                "detail loading the next page",
                detail(vec![durable_entry(11), durable_entry(12)], Some(12), true),
            ),
        ]
    }

    fn access_panel_for(identity: RemoteAccess) -> AccessPanel {
        AccessPanel {
            identity,
            session_id: "session-1".to_owned(),
            grants: Vec::new(),
            selected: 0,
            created_token: None,
            revoke_confirmation: None,
            status: "access".to_owned(),
        }
    }

    fn session_grant(
        grant_id: &str,
        permission: RemoteGrantPermission,
        expires_at_ms: Option<u64>,
    ) -> RemoteSessionGrant {
        RemoteSessionGrant {
            grant_id: grant_id.to_owned(),
            session_id: "session-1".to_owned(),
            permission,
            created_at_ms: 1_700_000_000_000,
            revoked_at_ms: None,
            expires_at_ms,
        }
    }

    fn guest_access(expires_at_ms: Option<u64>) -> RemoteAccess {
        RemoteAccess::Grant {
            grant_id: "grant-1".to_owned(),
            session_id: "session-1".to_owned(),
            permission: RemoteGrantPermission::View,
            expires_at_ms,
        }
    }

    fn access_panel_fixtures() -> Vec<(&'static str, AccessPanel)> {
        let mut with_grants = access_panel_for(RemoteAccess::Owner);
        with_grants.grants = vec![
            session_grant("grant-1", RemoteGrantPermission::View, None),
            session_grant(
                "grant-2",
                RemoteGrantPermission::Full,
                Some(1_700_003_600_000),
            ),
        ];
        with_grants.selected = 1;

        let mut created = access_panel_for(RemoteAccess::Owner);
        created.grants = with_grants.grants.clone();
        created.created_token = Some(RemoteCreatedGrant {
            grant: session_grant(
                "grant-3",
                RemoteGrantPermission::View,
                Some(1_700_007_200_000),
            ),
            bearer_token: "vanora-grant-token-3".to_owned(),
        });

        let mut revoking = access_panel_for(guest_access(None));
        revoking.revoke_confirmation = Some("grant-1".to_owned());

        vec![
            (
                "owner without grants",
                access_panel_for(RemoteAccess::Owner),
            ),
            ("owner with grants", with_grants),
            ("owner with a new token", created),
            ("guest without expiry", access_panel_for(guest_access(None))),
            (
                "guest with expiry",
                access_panel_for(guest_access(Some(1_700_003_600_000))),
            ),
            ("guest revoking a grant", revoking),
        ]
    }

    fn goal_panel_fixtures() -> Vec<(&'static str, App)> {
        let mut paused = test_app_with_active_goal();
        paused
            .goal_state
            .execute(&json!({"action": "pause"}))
            .expect("pause the goal");
        let mut completed = test_app_with_active_goal();
        completed
            .goal_state
            .execute(&json!({
                "action": "complete",
                "summary": "Panels converted",
                "evidence": "cargo test -p vanora-tui passes",
            }))
            .expect("complete the goal");
        vec![
            ("without a goal", test_app()),
            ("active goal", test_app_with_active_goal()),
            ("paused goal", paused),
            ("completed goal", completed),
        ]
    }

    fn app_with_todos(count: usize) -> App {
        let statuses = ["pending", "in_progress", "completed", "blocked"];
        let mut app = test_app();
        for index in 0..count {
            app.todo_state
                .execute(&json!({"action": "add", "title": format!("plan step {index}")}))
                .expect("add a plan step");
            app.todo_state
                .execute(&json!({
                    "action": "update",
                    "id": index + 1,
                    "status": statuses[index % statuses.len()],
                }))
                .expect("set the plan step status");
        }
        if count > 1 {
            app.todo_state
                .execute(&json!({"action": "update", "id": 2, "details": "needs a review"}))
                .expect("add plan step details");
        }
        app
    }

    fn todos_panel_fixtures() -> Vec<(&'static str, App)> {
        let mut scrolled = app_with_todos(12);
        scrolled.todos_scroll_from_bottom = 4;
        vec![
            ("no steps", test_app()),
            ("one step", app_with_todos(1)),
            ("many steps", app_with_todos(12)),
            ("many steps scrolled", scrolled),
        ]
    }

    fn preview_png_base64(width: u32, height: u32) -> String {
        use image::ImageEncoder;
        let mut buffer = image::RgbaImage::new(width, height);
        for (x, y, pixel) in buffer.enumerate_pixels_mut() {
            *pixel = image::Rgba([(x * 7) as u8, (y * 11) as u8, 128, 255]);
        }
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(
                buffer.as_raw(),
                width,
                height,
                image::ExtendedColorType::Rgba8,
            )
            .expect("encode test png");
        STANDARD.encode(bytes)
    }

    fn image_preview_fixtures() -> Vec<(&'static str, Value)> {
        vec![
            (
                "single pixel",
                json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(1, 1)}),
            ),
            (
                "small thumbnail",
                json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(6, 4)}),
            ),
            (
                "odd thumbnail height",
                json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(12, 5)}),
            ),
            (
                "wide source",
                json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(120, 9)}),
            ),
            (
                "tall source",
                json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(12, 40)}),
            ),
            (
                "thumbnail sized source",
                json!({"type": "image", "mimeType": "image/png", "data": preview_png_base64(36, 18)}),
            ),
            (
                "snake case mime type",
                json!({"type": "image", "mime_type": "image/png", "data": preview_png_base64(9, 7)}),
            ),
        ]
    }

    fn image_preview_notice_fixtures() -> Vec<(&'static str, Value)> {
        vec![
            (
                "missing mime type",
                json!({"type": "image", "data": "AAAA"}),
            ),
            (
                "unsupported format",
                json!({"type": "image", "mimeType": "image/tiff", "data": "AAAA"}),
            ),
            (
                "missing data",
                json!({"type": "image", "mimeType": "image/png"}),
            ),
            (
                "invalid base64",
                json!({"type": "image", "mimeType": "image/png", "data": "not base64!"}),
            ),
            (
                "undecodable png",
                json!({
                    "type": "image",
                    "mimeType": "image/png",
                    "data": STANDARD.encode("not a png"),
                }),
            ),
        ]
    }

    #[test]
    fn durable_panel_paints_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, panel) in durable_panel_fixtures() {
            let legacy = legacy_render_durable_panel(&panel);
            for width in PANEL_WIDTHS {
                widgets::equivalence::assert_same_rows(
                    &format!("durable {label} width {width}"),
                    &panel_rows(&render_durable_panel(&panel), width),
                    &wrap_text(&legacy, width),
                    width as u16,
                );
                cases += 1;
            }
        }
        assert_eq!(cases, 8 * PANEL_WIDTHS.len());
    }

    #[test]
    fn access_panel_paints_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, panel) in access_panel_fixtures() {
            let legacy = legacy_render_access_panel(&panel);
            for width in PANEL_WIDTHS {
                widgets::equivalence::assert_same_rows(
                    &format!("access {label} width {width}"),
                    &panel_rows(&render_access_panel(&panel), width),
                    &wrap_text(&legacy, width),
                    width as u16,
                );
                cases += 1;
            }
        }
        assert_eq!(cases, 6 * PANEL_WIDTHS.len());
    }

    #[test]
    fn goal_panel_paints_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, app) in goal_panel_fixtures() {
            let legacy = legacy_render_goal_panel(&app);
            for width in PANEL_WIDTHS {
                widgets::equivalence::assert_same_rows(
                    &format!("goal {label} width {width}"),
                    &panel_rows(&render_goal_panel(&app), width),
                    &wrap_text(&legacy, width),
                    width as u16,
                );
                cases += 1;
            }
        }
        assert_eq!(cases, 4 * PANEL_WIDTHS.len());
    }

    #[test]
    fn todos_panel_paints_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, app) in todos_panel_fixtures() {
            let legacy = legacy_render_todos_panel(&app);
            for width in PANEL_WIDTHS {
                widgets::equivalence::assert_same_rows(
                    &format!("todos {label} width {width}"),
                    &panel_rows(&render_todos_panel(&app), width),
                    &wrap_text(&legacy, width),
                    width as u16,
                );
                cases += 1;
            }
        }
        assert_eq!(cases, 4 * PANEL_WIDTHS.len());
    }

    #[test]
    fn image_preview_paints_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, image) in image_preview_fixtures() {
            let legacy = legacy_render_image_preview(&image);
            for width in PANEL_WIDTHS {
                widgets::equivalence::assert_same_rows(
                    &format!("preview {label} width {width}"),
                    &panel_rows(&render_image_preview(&image), width),
                    &wrap_text(&legacy, width),
                    width as u16,
                );
                cases += 1;
            }
        }
        assert_eq!(cases, 7 * PANEL_WIDTHS.len());
    }

    #[test]
    fn image_preview_notices_paint_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, image) in image_preview_notice_fixtures() {
            let legacy = legacy_render_image_preview(&image);
            for width in PANEL_WIDTHS {
                widgets::equivalence::assert_same_rows(
                    &format!("preview notice {label} width {width}"),
                    &panel_rows(&render_image_preview(&image), width),
                    &wrap_text(&legacy, width),
                    width as u16,
                );
                cases += 1;
            }
        }
        assert_eq!(cases, 5 * PANEL_WIDTHS.len());
    }

    #[test]
    fn panel_bodies_join_the_overlay_like_the_ansi_concatenation() {
        init_test_theme();
        // The overlay opens on the separator blank row and continues with an accent header, the
        // shape every picker block has.
        let legacy_overlay = format!(
            "\n{}  low\n",
            theme::foreground("accent", "── Thinking level ──")
        );
        let overlay = text::from_ansi(&legacy_overlay);
        let detail = DurablePanel {
            tasks: Vec::new(),
            selected: 0,
            loading: false,
            detail: Some(durable_detail(
                vec![durable_entry(11), durable_entry(12)],
                Some(12),
                false,
            )),
        };
        let mut access = access_panel_for(RemoteAccess::Owner);
        access.grants = vec![session_grant("grant-1", RemoteGrantPermission::View, None)];
        access.created_token = Some(RemoteCreatedGrant {
            grant: session_grant("grant-2", RemoteGrantPermission::Full, None),
            bearer_token: "token-2".to_owned(),
        });
        let cases = [
            (
                "durable detail",
                legacy_render_durable_panel(&detail),
                render_durable_panel(&detail),
            ),
            (
                "access owner with a new token",
                legacy_render_access_panel(&access),
                render_access_panel(&access),
            ),
        ];
        let mut cases_run = 0;
        for (label, legacy_body, body) in cases {
            for width in PANEL_WIDTHS {
                let expected = wrap_text(&format!("{legacy_body}{legacy_overlay}"), width);
                let joined = format!("{}{}", text::to_ansi(&body), text::to_ansi(&overlay));
                widgets::equivalence::assert_same_rows(
                    &format!("{label} with overlay width {width}"),
                    &text::wrap_ansi(&joined, width),
                    &expected,
                    width as u16,
                );
                cases_run += 1;
            }
        }
        assert_eq!(cases_run, 2 * PANEL_WIDTHS.len());
    }

    /// Paints one transcript window the way the fullscreen body does: `output_pad` columns of
    /// padding on each side, rows wrapped to the width between them.
    fn draw_transcript_window(
        app: &App,
        body: &[Line<'static>],
        width: u16,
        height: u16,
        output_rows: usize,
        output_pad: usize,
    ) -> ratatui::buffer::Buffer {
        draw_transcript_window_with(
            app,
            body,
            width,
            height,
            output_rows,
            output_pad,
            false,
            ImageProtocol::Off,
        )
        .0
    }

    /// `draw_transcript_window` with a drag-selection flag and one image protocol, with the hit
    /// rows the paint reported beside the buffer.
    #[allow(clippy::too_many_arguments)] // Mirrors the paint inputs; test-only helper.
    fn draw_transcript_window_with(
        app: &App,
        body: &[Line<'static>],
        width: u16,
        height: u16,
        output_rows: usize,
        output_pad: usize,
        selectable: bool,
        image_protocol: ImageProtocol,
    ) -> (ratatui::buffer::Buffer, TranscriptHitRows) {
        let lines = TranscriptLines::from_text(
            Vec::new(),
            text::wrap_lines(body, usize::from(width).saturating_sub(output_pad * 2)),
        );
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, height))
            .expect("test terminal");
        let mut frame = terminal.get_frame();
        let hits = draw_transcript_lines(
            &mut frame,
            app,
            &lines,
            None,
            TranscriptWindow {
                start_row: 0,
                rows: output_rows,
                left_pad: output_pad,
                image_protocol,
                selectable,
            },
        );
        (frame.buffer_mut().clone(), hits)
    }

    /// Paints a document whose opening rows are `opening` and whose body is `body`, in a window of
    /// `rows` rows that starts on screen row 1 below a pinned row 0, with the hit rows it reported.
    fn draw_document_opening(
        app: &App,
        opening: Vec<Line<'static>>,
        body: &[Line<'static>],
        width: u16,
        rows: usize,
    ) -> (ratatui::buffer::Buffer, TranscriptHitRows) {
        let lines = TranscriptLines::from_text(opening, text::wrap_lines(body, usize::from(width)));
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, 6)).expect("test terminal");
        let mut frame = terminal.get_frame();
        let hits = draw_transcript_lines(
            &mut frame,
            app,
            &lines,
            None,
            TranscriptWindow {
                start_row: 1,
                rows,
                left_pad: 0,
                image_protocol: ImageProtocol::Off,
                selectable: true,
            },
        );
        (frame.buffer_mut().clone(), hits)
    }

    #[test]
    fn the_document_opening_scrolls_away_with_the_transcript() {
        init_test_theme();
        let width = 20u16;
        let opening = text::wrap_lines(
            &[
                text::line(vec![text::plain(" Vanora header")]),
                text::line(vec![text::plain(" Plan 0/0")]),
            ],
            usize::from(width),
        );
        // Four body rows under two opening rows: a window of four rows bottom-anchors on the body
        // and leaves the opening above the window, so scrolling up is what shows it.
        let body = text::wrap_lines(
            &[
                text::line(vec![text::plain(" row a")]),
                text::line(vec![text::plain(" row b")]),
                text::line(vec![text::plain(" row c")]),
                text::line(vec![text::plain(" row d")]),
            ],
            usize::from(width),
        );
        let mut app = test_app();
        let (bottom, hits) = draw_document_opening(&app, opening.clone(), &body, width, 4);

        assert_eq!(row_symbols(&bottom, 1), format!("{:<20}", " row a"));
        assert_eq!(row_symbols(&bottom, 4), format!("{:<20}", " row d"));
        assert_eq!(
            hits.transcript.first_row, 1,
            "the document starts under the pinned row"
        );

        app.scroll_from_bottom = 2;
        let (scrolled, _) = draw_document_opening(&app, opening, &body, width, 4);

        assert_eq!(
            row_symbols(&scrolled, 1),
            format!("{:<20}", " Vanora header"),
            "the opening rows count as document rows, so scrolling up brings them back"
        );
        assert_eq!(row_symbols(&scrolled, 2), format!("{:<20}", " Plan 0/0"));
        assert_eq!(row_symbols(&scrolled, 3), format!("{:<20}", " row a"));
    }

    fn drag_selection(anchor: (u16, u16), cursor: (u16, u16)) -> TranscriptSelection {
        TranscriptSelection {
            anchor: TranscriptCell {
                row: anchor.0,
                column: anchor.1,
            },
            cursor: TranscriptCell {
                row: cursor.0,
                column: cursor.1,
            },
            dragged: true,
            window_start: 0,
        }
    }

    #[test]
    fn a_drag_across_rows_copies_them_with_trailing_spaces_stripped() {
        let rows = TranscriptRows {
            first_row: 4,
            first_line: 10,
            left_pad: 1,
            width: 6,
            rows: vec![" one   ".to_owned(), " two   ".to_owned()],
            pads: Vec::new(),
        };

        let forward = rows.selected_text(&drag_selection((4, 1), (5, 3)));
        let backward = rows.selected_text(&drag_selection((5, 3), (4, 1)));

        assert_eq!(forward.as_deref(), Some("one\ntwo"));
        assert_eq!(backward, forward, "the drag direction does not matter");
    }

    #[test]
    fn a_drag_past_the_window_clamps_to_the_edge_rows_and_columns() {
        let rows = TranscriptRows {
            first_row: 4,
            first_line: 10,
            left_pad: 1,
            width: 5,
            rows: vec![" abc ".to_owned(), " def ".to_owned()],
            pads: Vec::new(),
        };

        assert_eq!(
            rows.clamped_cell(0, 0),
            Some(TranscriptCell { row: 4, column: 1 })
        );
        assert_eq!(
            rows.clamped_cell(99, 99),
            Some(TranscriptCell { row: 5, column: 5 })
        );
        assert_eq!(
            rows.cell(6, 2),
            None,
            "a press below the painted rows does not start a selection"
        );
    }

    #[test]
    fn the_selection_highlight_uses_the_selected_background_only_on_covered_cells() {
        init_test_theme();
        let line = text::line(vec![
            text::plain("ab"),
            text::span(theme::fg("text"), "cde"),
        ]);

        let highlighted = highlight_selection_columns(line, 2, 3);
        let selected = theme::bg("selectedBg").bg;
        let visible: Vec<&str> = highlighted
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();

        assert_eq!(visible, ["ab", "cd", "e"]);
        assert_ne!(highlighted.spans[0].style.bg, selected);
        assert_eq!(highlighted.spans[1].style.bg, selected);
        assert_ne!(highlighted.spans[2].style.bg, selected);
    }

    #[test]
    fn selection_row_text_drops_embedded_terminal_sequences() {
        let linked = text::line(vec![text::span(
            theme::fg("mdLink"),
            "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\!",
        )]);

        assert_eq!(line_text(&linked), "link!");
    }

    #[test]
    fn a_drag_selection_keeps_its_highlight_across_frames() {
        init_test_theme();
        let mut app = test_app();
        let selection = drag_selection((0, 1), (1, 4));
        app.transcript_selection = Some(selection);

        let (first, hits) = draw_transcript_window_with(
            &app,
            &text::raw_rows("one\ntwo\nthree\n"),
            20,
            6,
            6,
            1,
            true,
            ImageProtocol::Off,
        );
        let (second, _) = draw_transcript_window_with(
            &app,
            &text::raw_rows("one\ntwo\nthree\n"),
            20,
            6,
            6,
            1,
            true,
            ImageProtocol::Off,
        );

        assert!(!hits.selection_expired);
        assert_eq!(
            hits.transcript.rows.len(),
            4,
            "three rows plus the phantom tail"
        );
        assert_eq!(
            hits.transcript.selected_text(&selection).as_deref(),
            Some("one\ntwo")
        );
        let selected = theme::bg("selectedBg")
            .bg
            .expect("the selectedBg token has a background");
        assert_eq!(first[(1, 0)].bg, selected);
        assert_ne!(first[(0, 0)].bg, selected);
        assert_eq!(first, second, "the highlight survives the next frame");
    }

    #[test]
    fn a_scrolled_or_non_selectable_window_expires_the_selection() {
        init_test_theme();
        let mut app = test_app();
        app.transcript_selection = Some(drag_selection((0, 1), (1, 2)));
        let (_, panel) = draw_transcript_window_with(
            &app,
            &text::raw_rows("one\ntwo\nthree\n"),
            20,
            6,
            6,
            1,
            false,
            ImageProtocol::Off,
        );
        assert!(panel.selection_expired);
        assert!(panel.transcript.rows.is_empty());

        app.scroll_from_bottom = 2;
        let (_, scrolled) = draw_transcript_window_with(
            &app,
            &text::raw_rows(&"line\n".repeat(20)),
            20,
            6,
            6,
            1,
            true,
            ImageProtocol::Off,
        );
        assert!(scrolled.selection_expired);
    }

    #[test]
    fn ctrl_shift_f_opens_a_search_that_owns_every_key() {
        let mut app = test_app();
        app.set_prompt("draft".to_owned());
        app.last_transcript_text = vec!["alpha".to_owned(), "beta".to_owned()];
        let key = |code, modifiers| KeyEvent::new(code, modifiers);

        let opened = handle_key(
            &mut app,
            key(
                KeyCode::Char('F'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            80,
        );
        assert!(matches!(opened, Action::None));
        let search = app.search.as_ref().expect("ctrl+shift+f opens the search");
        assert!(search.query.is_empty());
        assert!(search.matches.is_empty());
        assert_eq!(search.current, 0);

        handle_key(&mut app, key(KeyCode::Char('b'), KeyModifiers::NONE), 80);
        assert_eq!(app.prompt, "draft", "the query never types into the prompt");
        assert_eq!(app.search.as_ref().unwrap().query, "b");
        assert_eq!(app.search.as_ref().unwrap().matches, [1]);
        assert!(
            !prompt_editor_active(&app),
            "the search takes the editor's keys"
        );

        handle_key(&mut app, key(KeyCode::Backspace, KeyModifiers::NONE), 80);
        assert_eq!(app.search.as_ref().unwrap().query, "");
        assert!(app.search.as_ref().unwrap().matches.is_empty());

        handle_key(&mut app, key(KeyCode::Esc, KeyModifiers::NONE), 80);
        assert!(app.search.is_none(), "Esc closes the search");
        assert_eq!(app.prompt, "draft", "the draft survives the search");
        assert!(prompt_editor_active(&app));
    }

    #[test]
    fn the_search_opens_only_while_the_editor_owns_the_transcript() {
        fn show_todos(app: &mut App) {
            app.show_todos = true;
        }
        fn show_goal(app: &mut App) {
            app.show_goal = true;
        }
        fn focus_tool_detail(app: &mut App) {
            app.tool_detail_focus = Some(0);
        }
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        for prepare in [show_todos as fn(&mut App), show_goal, focus_tool_detail] {
            let mut app = test_app();
            prepare(&mut app);
            handle_key(
                &mut app,
                key(
                    KeyCode::Char('F'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                ),
                80,
            );
            assert!(
                app.search.is_none(),
                "a panel or picker keeps the search key"
            );
        }
    }

    #[test]
    fn the_search_matches_rows_ignoring_case_and_wraps_through_them() {
        let mut app = test_app();
        // Four rows in a three-row window put the last row above the window, so a match scrolls
        // the transcript to its middle.
        app.last_transcript_text = vec![
            "Alpha".to_owned(),
            "beta".to_owned(),
            "alphabet".to_owned(),
            "gamma".to_owned(),
        ];
        app.transcript_rows = 3;
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        handle_key(
            &mut app,
            key(
                KeyCode::Char('F'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            80,
        );
        for character in ['A', 'L', 'P'] {
            handle_key(
                &mut app,
                key(KeyCode::Char(character), KeyModifiers::SHIFT),
                80,
            );
        }

        let search = app.search.as_ref().unwrap();
        assert_eq!(search.query, "ALP");
        assert_eq!(search.matches, [0, 2], "matches keep document row order");
        assert_eq!(search.current, 0);
        assert_eq!(
            app.scroll_from_bottom, 2,
            "the first match moves to the middle"
        );

        handle_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE), 80);
        assert_eq!(app.search.as_ref().unwrap().current, 1);
        assert_eq!(app.scroll_from_bottom, 0);

        handle_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE), 80);
        assert_eq!(app.search.as_ref().unwrap().current, 0, "next wraps");
        assert_eq!(app.scroll_from_bottom, 2);

        handle_key(&mut app, key(KeyCode::Enter, KeyModifiers::SHIFT), 80);
        assert_eq!(
            app.search.as_ref().unwrap().current,
            1,
            "previous wraps backwards"
        );
        assert_eq!(app.scroll_from_bottom, 0);
    }

    #[test]
    fn a_query_without_matches_reports_none_and_keeps_the_window() {
        let mut app = test_app();
        app.last_transcript_text = vec!["alpha".to_owned(), "beta".to_owned()];
        app.transcript_rows = 2;
        app.scroll_from_bottom = 1;
        app.search = Some(TranscriptSearch {
            query: String::new(),
            matches: Vec::new(),
            current: 0,
        });
        let key = |code, modifiers| KeyEvent::new(code, modifiers);

        handle_key(&mut app, key(KeyCode::Char('z'), KeyModifiers::NONE), 80);
        assert!(app.search.as_ref().unwrap().matches.is_empty());
        assert_eq!(
            app.scroll_from_bottom, 1,
            "a query without a match leaves the window where it was"
        );

        handle_key(&mut app, key(KeyCode::Enter, KeyModifiers::NONE), 80);
        assert_eq!(
            app.search.as_ref().unwrap().current,
            0,
            "Enter with no matches keeps the current match"
        );
    }

    #[test]
    fn the_status_row_reports_the_open_search() {
        init_test_theme();
        let tabs = vec![crate::widgets::equivalence::test_tab(
            1,
            "Session 1",
            RunState::Editing,
        )];
        let mut app = test_app();
        app.search = Some(TranscriptSearch {
            query: "a".to_owned(),
            matches: vec![0, 1],
            current: 0,
        });
        let row = widgets::status::status_line(&app, &tabs, 0, 200).to_string();
        assert!(
            row.contains("Search: a · 1/2 · Enter next · Shift+Enter prev · Esc close"),
            "the row reports the query and the current match: {row:?}"
        );

        app.search = Some(TranscriptSearch {
            query: "zzz".to_owned(),
            matches: Vec::new(),
            current: 0,
        });
        let row = widgets::status::status_line(&app, &tabs, 0, 200).to_string();
        assert!(
            row.contains("Search: zzz · no matches"),
            "a query without a match says so: {row:?}"
        );
        assert!(!row.contains("Enter next"), "{row:?}");
    }

    #[test]
    fn the_open_search_highlights_matched_rows_and_the_current_match_stronger() {
        init_test_theme();
        let mut app = test_app();
        app.last_transcript_text =
            vec!["alpha".to_owned(), "beta".to_owned(), "alphabet".to_owned()];
        app.search = Some(TranscriptSearch {
            query: "alp".to_owned(),
            matches: vec![0, 2],
            current: 1,
        });
        let (buffer, hits) = draw_transcript_window_with(
            &app,
            &text::raw_rows("alpha\nbeta\nalphabet"),
            20,
            6,
            6,
            1,
            false,
            ImageProtocol::Off,
        );

        assert_eq!(hits.document_text, ["alpha", "beta", "alphabet"]);
        let match_bg = theme::bg("searchMatchBg")
            .bg
            .expect("the searchMatchBg token has a background");
        assert_eq!(buffer[(1, 0)].bg, match_bg, "a matched row is highlighted");
        assert_eq!(
            buffer[(1, 2)].bg,
            match_bg,
            "the current match row is highlighted"
        );
        assert_ne!(
            buffer[(1, 1)].bg,
            match_bg,
            "an unmatched row keeps its own style"
        );
        assert!(
            buffer[(1, 2)]
                .modifier
                .contains(Modifier::BOLD | Modifier::UNDERLINED),
            "the current match is bold and underlined"
        );
        assert!(
            !buffer[(1, 0)].modifier.contains(Modifier::BOLD),
            "the other matches keep the plain match style"
        );

        app.search = Some(TranscriptSearch {
            query: "zzz".to_owned(),
            matches: Vec::new(),
            current: 0,
        });
        let (plain, _) = draw_transcript_window_with(
            &app,
            &text::raw_rows("alpha\nbeta\nalphabet"),
            20,
            6,
            6,
            1,
            false,
            ImageProtocol::Off,
        );
        assert_ne!(
            plain[(1, 0)].bg,
            match_bg,
            "a search without matches highlights nothing"
        );
    }

    fn column_symbols(buffer: &ratatui::buffer::Buffer, column: u16) -> String {
        (0..buffer.area.height)
            .map(|row| buffer[(column, row)].symbol())
            .collect()
    }

    #[test]
    fn an_overflowing_transcript_draws_the_scrollbar_in_the_right_margin() {
        init_test_theme();
        let mut app = test_app();

        let bottom =
            draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(20)), 20, 6, 6, 1);
        assert_eq!(column_symbols(&bottom, 19), "│││││█");
        assert_eq!(bottom[(0, 0)].symbol(), " ", "the left output padding");
        assert_eq!(bottom[(1, 0)].symbol(), "l");
        assert_eq!(bottom[(18, 0)].symbol(), " ", "the right output padding");

        app.scroll_from_bottom = 14;
        let top = draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(20)), 20, 6, 6, 1);
        assert_eq!(column_symbols(&top, 19), "█│││││");
        assert_eq!(top[(1, 0)].symbol(), "l");
    }

    #[test]
    fn a_transcript_that_fits_leaves_the_right_margin_blank() {
        init_test_theme();
        let app = test_app();

        let buffer =
            draw_transcript_window(&app, &text::raw_rows(&"line\n".repeat(3)), 20, 6, 6, 1);

        assert_eq!(column_symbols(&buffer, 19), "      ");
        assert_eq!(buffer[(1, 0)].symbol(), "l");
    }

    #[test]
    fn without_output_padding_the_rows_own_the_last_column() {
        init_test_theme();
        let app = test_app();

        let buffer = draw_transcript_window(&app, &text::raw_rows(&"x".repeat(200)), 20, 6, 6, 0);

        assert_eq!(
            column_symbols(&buffer, 19),
            "xxxxxx",
            "the overflowing rows keep the last column when no padding leaves it free"
        );
    }

    #[test]
    fn program_status_reports_a_run_with_the_session_name() {
        let mut app = test_app();
        app.session_name = Some("Fix login".to_owned());
        assert_eq!(app.program_status(), ProgramStatus::idle());

        for state in [RunState::Running, RunState::Cancelling, RunState::Uncertain] {
            app.state = state;
            assert_eq!(
                app.program_status(),
                ProgramStatus::working(Some("Fix login"))
            );
        }
    }

    #[test]
    fn program_status_reports_a_waiting_dialog_and_returns_to_the_run() {
        let mut app = test_app();
        app.state = RunState::AwaitingInteraction;
        app.pending_interactions.push_back(question_interaction());
        assert_eq!(
            app.program_status(),
            ProgramStatus::blocked(BlockedKind::Question, Some("Continue?"))
        );

        app.pending_interactions.clear();
        app.state = RunState::AwaitingInteraction;
        app.pending_interactions
            .push_back(UiInteractionRequest::Remote {
                id: 3,
                kind: InteractionKind::Permission {
                    tool_name: "bash".to_owned(),
                    input: json!({ "command": "ls" }),
                },
            });
        assert_eq!(
            app.program_status(),
            ProgramStatus::blocked(BlockedKind::Permission, Some("Permission required: bash"))
        );

        app.pending_interactions.clear();
        app.state = RunState::Running;
        assert_eq!(app.program_status(), ProgramStatus::working(None));
    }

    #[test]
    fn program_status_reports_a_manual_compaction_and_its_result() {
        let mut app = test_app();
        app.manual_compaction_pending = true;
        assert_eq!(
            app.program_status(),
            ProgramStatus::working(Some("Compacting context"))
        );

        app.handle_worker_event(UiEvent::ManualCompactionFinished {
            command: "/compact".to_owned(),
            result: None,
            error: Some("No model configured\n{stack}".to_owned()),
            uncertain: false,
        });
        assert_eq!(
            app.program_status(),
            ProgramStatus::error(Some("No model configured"))
        );
    }

    #[test]
    fn a_finished_prompt_reports_its_outcome_until_the_next_run() {
        let mut app = test_app();
        app.session_name = Some("Session".to_owned());
        app.state = RunState::Running;
        app.handle_worker_event(UiEvent::PromptFinished {
            error: None,
            previous_session_id: None,
            session_id: None,
        });
        assert_eq!(app.program_status(), ProgramStatus::done(Some("Session")));

        app.state = RunState::Running;
        app.handle_worker_event(UiEvent::PromptFinished {
            error: Some("provider overloaded\n{stack}".to_owned()),
            previous_session_id: None,
            session_id: None,
        });
        assert_eq!(
            app.program_status(),
            ProgramStatus::error(Some("provider overloaded"))
        );

        app.state = RunState::Running;
        app.handle_worker_event(UiEvent::Interrupted);
        assert_eq!(app.program_status(), ProgramStatus::idle());
    }

    #[test]
    fn program_status_reports_an_unavailable_session_as_an_error() {
        let mut app = test_app();
        app.handle_worker_event(UiEvent::SessionUnavailable {
            message: "worker stopped".to_owned(),
            previous_session_id: None,
        });
        assert_eq!(
            app.program_status(),
            ProgramStatus::error(Some("worker stopped"))
        );
    }

    /// A 40x10 RGBA PNG: the thumbnail fills 36 columns and 9 pixel rows, so the preview paints
    /// five rows of 36 half-block cells.
    const PREVIEW_PNG: &[u8] = include_bytes!("../tests/fixtures/preview.png");

    /// The ANSI an image tool result records for its thumbnail, around the fixture PNG.
    fn preview_body() -> Vec<Line<'static>> {
        render_image_preview(&json!({
            "mimeType": "image/png",
            "data": STANDARD.encode(PREVIEW_PNG),
        }))
    }

    fn row_symbols(buffer: &ratatui::buffer::Buffer, row: u16) -> String {
        (0..buffer.area.width)
            .map(|column| buffer[(column, row)].symbol())
            .collect()
    }

    #[test]
    fn a_capable_terminal_gets_the_thumbnail_rectangle_as_an_image_placement() {
        init_test_theme();
        let app = test_app();
        let body = preview_body();
        let (buffer, hits) =
            draw_transcript_window_with(&app, &body, 40, 10, 10, 1, false, ImageProtocol::Kitty);
        let images = hits.images;

        assert_eq!(
            row_symbols(&buffer, 0),
            format!("{:<40}", " Image preview · image/png · 40×10")
        );
        assert_eq!(images.len(), 1, "one preview is one placement");
        let area = images[0].area;
        assert_eq!(
            area,
            Rect {
                x: 1,
                y: 1,
                width: 36,
                height: 5
            },
            "the placement covers the rows and columns the thumbnail painted"
        );
        assert_eq!(images[0].cells.len(), 36 * 5);
        for row in area.y..area.y + area.height {
            assert_eq!(
                row_symbols(&buffer, row),
                " ".repeat(usize::from(buffer.area.width)),
                "every thumbnail cell is blanked under the image"
            );
        }
    }

    #[test]
    fn an_off_terminal_keeps_the_thumbnail_cells() {
        init_test_theme();
        let app = test_app();
        let body = preview_body();
        let (buffer, hits) =
            draw_transcript_window_with(&app, &body, 40, 10, 10, 1, false, ImageProtocol::Off);
        let images = hits.images;

        assert!(images.is_empty(), "no protocol means no placement");
        for row in 1..6u16 {
            assert_eq!(
                row_symbols(&buffer, row).trim_end(),
                format!(" {}", "▀".repeat(36)),
                "row {row} keeps the half blocks it always painted"
            );
            assert!(
                matches!(buffer[(1, row)].fg, Color::Rgb(..)),
                "the cells keep the pixel colours"
            );
        }
    }

    #[test]
    fn a_preview_cut_by_the_window_keeps_its_thumbnail() {
        init_test_theme();
        let app = test_app();
        let body = preview_body();
        // Three rows show the last two thumbnail rows and the empty row after them, so the
        // preview's first three rows are scrolled out of the window.
        let (buffer, hits) =
            draw_transcript_window_with(&app, &body, 40, 6, 3, 1, false, ImageProtocol::Kitty);
        let images = hits.images;

        assert!(
            images.is_empty(),
            "a placement needs the whole preview: the missing rows are unknown"
        );
        assert!(
            row_symbols(&buffer, 0).starts_with(&format!(" {}", "▀".repeat(36))),
            "the cut preview keeps the thumbnail cells it painted"
        );
    }

    #[test]
    fn a_tool_card_preview_paints_thumbnail_cells_the_placement_can_read() {
        init_test_theme();
        let mut transcript = Transcript::default();
        transcript.begin_markdown();
        transcript.push_str("showing an image\n");
        transcript.end_markdown();
        push_tool_call(&mut transcript, "call", "screenshot", "saved\n");
        transcript.record_tool_result_images(
            "call",
            &[json!({
                "type": "image",
                "mimeType": "image/png",
                "data": test_png_base64(),
            })],
        );
        let detail_id = transcript.call_detail_ids["call"];
        // The card's own rows carry the thumbnail cells; the graphics protocol reads them from the
        // frame the production pipeline paints.
        let rows = transcript
            .with_rendered(
                &TranscriptRenderRequest {
                    expanded: &HashSet::from([detail_id]),
                    all_tool_details_expanded: false,
                    focused: None,
                    width: 38,
                    workspace_root: None,
                    hide_thinking: false,
                    toggled_thinking: &HashSet::new(),
                    tool_details_key: "ctrl+o",
                },
                |rendered| {
                    (0..rendered.line_count())
                        .map(|index| rendered.line(index).clone())
                        .collect::<Vec<_>>()
                },
            )
            .iter()
            .filter_map(preview_row_cells)
            .collect::<Vec<_>>();

        assert!(!rows.is_empty(), "the expanded card paints the preview");
        assert!(
            rows.iter()
                .all(|row| row.column == 0 && row.cells.len() == 27),
            "every thumbnail row paints 27 half-block cells from the first column"
        );
    }

    #[test]
    fn an_inline_message_preview_paints_rows_the_placement_can_read() {
        init_test_theme();
        let mut transcript = Transcript::default();
        transcript.record_inline_image_blocks(std::iter::once(&json!({
            "type": "image",
            "mimeType": "image/png",
            "data": STANDARD.encode(PREVIEW_PNG),
        })));
        let body = transcript.with_rendered(
            &TranscriptRenderRequest {
                expanded: &HashSet::new(),
                all_tool_details_expanded: false,
                focused: None,
                width: 40,
                workspace_root: None,
                hide_thinking: false,
                toggled_thinking: &HashSet::new(),
                tool_details_key: "ctrl+o",
            },
            |rendered| {
                (0..rendered.line_count())
                    .map(|index| rendered.line(index).clone())
                    .collect::<Vec<_>>()
            },
        );

        let rows = body
            .iter()
            .filter_map(preview_row_cells)
            .collect::<Vec<_>>();

        assert_eq!(
            rows.len(),
            5,
            "the inline marker paints the five thumbnail rows"
        );
        assert!(
            rows.iter()
                .all(|row| row.column == 0 && row.cells.len() == 36),
            "the inline preview paints 36 half-block cells from the first column"
        );
    }

    #[test]
    fn disabled_image_previews_are_not_recorded() {
        init_test_theme();
        let mut transcript = Transcript::default();
        transcript.record_tool_start("call".to_owned(), "read".to_owned(), json!({}));
        transcript.image_previews_enabled = false;
        transcript.record_tool_result_images(
            "call",
            &[json!({
                "type": "image",
                "mimeType": "image/png",
                "data": test_png_base64(),
            })],
        );
        let detail_id = transcript.call_detail_ids["call"];
        assert!(
            transcript.tool_details[&detail_id]
                .image_previews
                .is_empty()
        );

        transcript.record_inline_image_blocks(std::iter::once(&json!({
            "type": "image",
            "mimeType": "image/png",
            "data": test_png_base64(),
        })));
        assert!(transcript.inline_previews.is_empty());
        assert!(!transcript.text.contains("vanora-image"));
    }

    #[test]
    fn half_block_text_is_not_mistaken_for_a_thumbnail() {
        init_test_theme();
        let app = test_app();
        let (buffer, hits) = draw_transcript_window_with(
            &app,
            &text::raw_rows("▀▀▀▀\n"),
            20,
            6,
            6,
            1,
            false,
            ImageProtocol::Kitty,
        );
        let images = hits.images;

        assert!(images.is_empty(), "the cells carry no pixel colours");
        assert_eq!(row_symbols(&buffer, 0), " ▀▀▀▀               ");
    }
}
