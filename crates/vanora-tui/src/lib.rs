//! Terminal frontend for the headless Vanora runtime.
//!
//! A persistent `AgentSession` lives in a background task. This frontend edits
//! prompts, streams agent events into a scrollable transcript, and keeps the
//! conversation open until the user closes the screen.

mod keymap;
mod login;
mod theme;

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    env,
    ffi::OsString,
    fmt::Write as FmtWrite,
    fs::File,
    io::{self, Cursor, IsTerminal, Read, Write},
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::{Parser, ValueEnum};
#[cfg(unix)]
use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    execute, queue,
    style::{Print, ResetColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use image::{GenericImageView, ImageFormat, ImageReader, Limits};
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
    AgentEvent, AgentQueueHandle, AgentSession, AssistantStreamEvent, BashControlHandle,
    BashExecutionResult, CancellationToken, EntryId, GoalState, GoalStatus, LocalToolFileSystem,
    ModelConfig, ModelCycleDirection, PermissionMode, PromptTemplateCommand, PromptTemplates,
    ProviderApi, ProviderKind, ProviderRequestOptions, QueueMode, RawImageContent, RunConfig,
    ScopedModel, SessionId, SessionReadHandle, SessionStore, Skill, SkillCatalog, ThinkingLevel,
    ThinkingSelection, TodoItem, TodoState, TodoStatus, ToolExecutionMode, ToolFileSystem,
    ToolPath, VanoraSettings,
    interaction::{
        InteractionClient, InteractionEvent, InteractionKind, InteractionReceiver,
        InteractionRequest, InteractionResponse, PermissionDecision,
    },
};
use vanora_protocol::{
    CompactResult, InteractionKind as RpcInteractionKind,
    InteractionResponse as RpcInteractionResponse, InteractionResponseMessage,
    InteractionResponseType, MAX_WEBSOCKET_MESSAGE_BYTES,
    PermissionDecision as RpcPermissionDecision, QueuedInputResult, RpcCommand, RpcCycleDirection,
    RpcInputRecord, RpcOutputRecord, RpcQueueMode, RpcThinkingLevel,
};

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

    /// Resume a session stored under the current project's .vanora directory.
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
    #[arg(long, default_value = ".")]
    tool_dir: PathBuf,

    /// Prefill the prompt editor with this text.
    #[arg(value_name = "PROMPT", num_args = 0..)]
    prompt: Vec<String>,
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
    store: vanora_core::SessionStore,
    permission_mode: PermissionModeArg,
    mcp: vanora_core::McpConfig,
    prompt_templates: Arc<PromptTemplates>,
    skills: Arc<SkillCatalog>,
    scoped_models: Vec<vanora_core::ScopedModel>,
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
            tool_execution_mode: ToolExecutionMode::Parallel,
            mcp: self.mcp.clone(),
            scoped_models: self.scoped_models.clone(),
        }
    }

    fn create_session(&self) -> Result<AgentSession> {
        let mut session = AgentSession::create(self.run_config(), self.store.clone())?;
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
    },
    SessionNameInfo(Option<String>),
    SessionInfoFinished {
        session_name: Option<String>,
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
    image_previews: Vec<String>,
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
}

struct SessionPickerItem {
    id: SessionId,
    name: String,
    entries: usize,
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

struct SessionTreeNode {
    id: EntryId,
    parent_id: Option<EntryId>,
    children: Vec<EntryId>,
    text: String,
    label: Option<String>,
}

struct SessionTreeState {
    nodes: HashMap<EntryId, SessionTreeNode>,
    roots: Vec<EntryId>,
    active_path: HashSet<EntryId>,
    folded: HashSet<EntryId>,
    leaf: Option<EntryId>,
    filter: SessionTreeFilter,
    search_query: String,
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
    SteeringMode,
    FollowUpMode,
}

impl SettingsRow {
    fn label(self) -> &'static str {
        match self {
            Self::Model => "Model",
            Self::ThinkingLevel => "Thinking level",
            Self::Theme => "Theme",
            Self::AutoCompaction => "Auto-compaction",
            Self::AutoRetry => "Auto-retry",
            Self::SteeringMode => "Steering mode",
            Self::FollowUpMode => "Follow-up mode",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Model => "Select the model for this session",
            Self::ThinkingLevel => "Reasoning effort for the current model",
            Self::Theme => "Color theme for the interface",
            Self::AutoCompaction => "Automatically compact context when it gets too large",
            Self::AutoRetry => "Automatically retry transient provider errors",
            Self::SteeringMode => {
                "Queued steering: one-at-a-time delivers one message, all delivers the whole queue"
            }
            Self::FollowUpMode => {
                "Queued follow-ups: one-at-a-time delivers one message, all delivers the whole queue"
            }
        }
    }
}

#[derive(Default)]
struct Transcript {
    text: String,
    tool_details: BTreeMap<u64, ToolCallDetails>,
    call_detail_ids: HashMap<String, u64>,
    next_detail_id: u64,
    image_preview_count: usize,
}

const TOOL_DETAIL_MARKER_PREFIX: &str = "\u{e000}vanora-tool:";
const TOOL_DETAIL_MARKER_SUFFIX: char = '\u{e001}';
const MARKDOWN_MARKER_PREFIX: &str = "\u{e000}vanora-md:";
const MARKDOWN_START_MARKER: &str = "\u{e000}vanora-md:start\u{e001}";
const MARKDOWN_END_MARKER: &str = "\u{e000}vanora-md:end\u{e001}";
const TRANSCRIPT_THEME_STYLE_MARKER_PREFIX: &str = "\u{e000}vanora-theme-style:";
const TRANSCRIPT_THEME_STYLE_END_MARKER: &str = "\u{e000}vanora-theme-style:end\u{e001}";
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
    }

    fn push_escaped_str(&mut self, value: &str) {
        self.text.push_str(value);
    }

    fn escape_reserved_markers(value: &str) -> String {
        value
            .replace(TOOL_DETAIL_MARKER_PREFIX, "\u{e000}vanora-text:")
            .replace(MARKDOWN_MARKER_PREFIX, "\u{e000}vanora-text:")
            .replace(TRANSCRIPT_THEME_STYLE_MARKER_PREFIX, "\u{e000}vanora-text:")
    }

    fn push(&mut self, value: char) {
        self.text.push(value);
    }

    fn begin_markdown(&mut self) {
        self.text.push_str(MARKDOWN_START_MARKER);
    }

    fn end_markdown(&mut self) {
        self.text.push_str(MARKDOWN_END_MARKER);
    }

    fn begin_theme_style(&mut self, foreground: &str, background: Option<&str>) {
        self.text.push_str(&format!(
            "{TRANSCRIPT_THEME_STYLE_MARKER_PREFIX}start:{foreground}:{}\u{e001}",
            background.unwrap_or_default()
        ));
    }

    fn end_theme_style(&mut self) {
        self.text.push_str(TRANSCRIPT_THEME_STYLE_END_MARKER);
    }

    fn begin_thinking(&mut self) {
        self.text.push_str(THINKING_START_MARKER);
    }

    fn end_thinking(&mut self) {
        self.text.push_str(THINKING_END_MARKER);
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
                self.text.push('\n');
                self.text.push_str(&tool_detail_marker(detail_id));
                self.text.push('\n');
                detail_id
            });

        if let Some(detail) = self.tool_details.get_mut(&detail_id) {
            detail.name = name;
            detail.input = input;
        }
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
        true
    }

    fn record_tool_result_images(&mut self, call_id: &str, content: &[Value]) {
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
        detail.image_previews.clear();
        detail
            .image_previews
            .push(render_image_preview(first_image));
        let mut rendered_previews = 1usize;
        let per_result_limit = MAX_TOOL_IMAGE_PREVIEWS.min(available_previews);
        for image in images.by_ref().take(per_result_limit.saturating_sub(1)) {
            detail.image_previews.push(render_image_preview(image));
            rendered_previews = rendered_previews.saturating_add(1);
        }
        if images.next().is_some() {
            detail.image_previews.push(format!(
                "[Additional image previews omitted (limit: {MAX_TOOL_IMAGE_PREVIEWS} per tool result, {MAX_TRANSCRIPT_IMAGE_PREVIEWS} per transcript).]"
            ));
        }
        self.image_preview_count = self.image_preview_count.saturating_add(rendered_previews);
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
        let mut preview_count = 0usize;
        for image in images.by_ref().take(allowed) {
            self.push_escaped_str(&render_image_preview(image));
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

    fn tool_detail_ids_in_order(&self) -> Vec<u64> {
        let mut ids = Vec::new();
        let mut rest = self.text.as_str();
        while let Some(marker_start) = rest.find(TOOL_DETAIL_MARKER_PREFIX) {
            let marker_body = &rest[marker_start + TOOL_DETAIL_MARKER_PREFIX.len()..];
            let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                break;
            };
            if let Ok(detail_id) = marker_body[..marker_end].parse::<u64>()
                && self.tool_details.contains_key(&detail_id)
                && !ids.contains(&detail_id)
            {
                ids.push(detail_id);
            }
            rest = &marker_body[marker_end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
        }
        ids
    }

    fn render(
        &self,
        expanded_details: &HashSet<u64>,
        focused_detail: Option<u64>,
        width: usize,
        workspace_root: Option<&Path>,
        hide_thinking: bool,
        tool_details_key: &str,
    ) -> (String, Option<usize>, Vec<(u64, usize)>) {
        let mut rendered = String::with_capacity(self.text.len());
        let mut focused_detail_offset = None;
        let mut tool_detail_offsets = Vec::new();
        let mut markdown = MarkdownLayout::default();
        let mut in_markdown = false;
        let mut rest = self.text.as_str();
        loop {
            let mut next_position = None;
            for (marker, kind) in [
                (TOOL_DETAIL_MARKER_PREFIX, TranscriptMarkerKind::Tool),
                (MARKDOWN_START_MARKER, TranscriptMarkerKind::MarkdownStart),
                (MARKDOWN_END_MARKER, TranscriptMarkerKind::MarkdownEnd),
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
                append_transcript_segment(&mut rendered, rest, in_markdown, &mut markdown, width);
                break;
            };

            append_transcript_segment(
                &mut rendered,
                &rest[..marker_start],
                in_markdown,
                &mut markdown,
                width,
            );
            rest = &rest[marker_start..];

            match marker_kind {
                TranscriptMarkerKind::MarkdownStart => {
                    close_markdown_layout(&mut rendered, &markdown);
                    markdown = MarkdownLayout::default();
                    in_markdown = true;
                    rest = &rest[MARKDOWN_START_MARKER.len()..];
                }
                TranscriptMarkerKind::MarkdownEnd => {
                    close_markdown_layout(&mut rendered, &markdown);
                    markdown = MarkdownLayout::default();
                    in_markdown = false;
                    rest = &rest[MARKDOWN_END_MARKER.len()..];
                }
                TranscriptMarkerKind::Tool => {
                    let marker_body = &rest[TOOL_DETAIL_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        append_transcript_segment(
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
                        if let Some(detail) = self.tool_details.get(&detail_id) {
                            tool_detail_offsets.push((detail_id, rendered.len()));
                            if focused_detail == Some(detail_id) {
                                focused_detail_offset = Some(rendered.len());
                            }
                            rendered.push_str(&render_tool_call_details(
                                detail,
                                expanded_details.contains(&detail_id),
                                focused_detail == Some(detail_id),
                                width,
                                workspace_root,
                                tool_details_key,
                            ));
                        } else {
                            rendered.push_str("[tool details unavailable]");
                        }
                    } else {
                        rendered.push_str("[invalid tool details marker]");
                    }
                    rest = &marker_body[marker_end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
                }
                TranscriptMarkerKind::ThinkingStart => {
                    if hide_thinking {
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
                        rendered.push_str("\x1b[0m");
                        rest = &rest[TRANSCRIPT_THEME_STYLE_END_MARKER.len()..];
                        continue;
                    }
                    let marker_body = &rest[TRANSCRIPT_THEME_STYLE_MARKER_PREFIX.len()..];
                    let Some(marker_end) = marker_body.find(TOOL_DETAIL_MARKER_SUFFIX) else {
                        append_transcript_segment(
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
                        && let Some(sequence) = theme::style_start(
                            Some(foreground),
                            (!background.is_empty()).then_some(background),
                        )
                    {
                        rendered.push_str(&sequence);
                    }
                    rest = &marker_body[marker_end + TOOL_DETAIL_MARKER_SUFFIX.len_utf8()..];
                }
            }
        }
        if in_markdown {
            close_markdown_layout(&mut rendered, &markdown);
        }
        (rendered, focused_detail_offset, tool_detail_offsets)
    }

    fn merge_history_after_header(&mut self, history: Transcript) {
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
        self.image_preview_count = self
            .image_preview_count
            .saturating_add(history_image_preview_count)
            .min(MAX_TRANSCRIPT_IMAGE_PREVIEWS);
        self.text.insert_str(insert_at, &history_text);
    }

    fn replace_history(&mut self, header: String, mut history: Transcript) {
        history.text.insert_str(0, &header);
        *self = history;
    }
}

impl Deref for Transcript {
    type Target = String;

    fn deref(&self) -> &Self::Target {
        &self.text
    }
}

fn tool_detail_marker(detail_id: u64) -> String {
    format!("{TOOL_DETAIL_MARKER_PREFIX}{detail_id}{TOOL_DETAIL_MARKER_SUFFIX}")
}

fn append_user_transcript_message(transcript: &mut Transcript, text: &str, image_marker: &str) {
    transcript.begin_theme_style("userMessageText", Some("userMessageBg"));
    transcript.begin_markdown();
    let mut content = String::new();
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

fn render_image_preview(image: &Value) -> String {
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

fn handle_tui_image_command(app: &mut App, prompt: &str) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/image") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    let argument = argument.trim();
    if argument.eq_ignore_ascii_case("clear") {
        let removed = app.pending_images.len();
        app.pending_images.clear();
        app.pending_image_source_bytes = 0;
        app.status = if removed == 0 {
            "No pending images to clear".to_owned()
        } else {
            format!("Cleared {removed} pending image(s)")
        };
    } else if argument.is_empty() || argument.eq_ignore_ascii_case("help") {
        app.status = "Use /image <path> to attach an image for the next prompt; /image clear removes attachments".to_owned();
    } else if app.pending_images.len() >= MAX_PROMPT_IMAGES {
        app.status = format!("At most {MAX_PROMPT_IMAGES} images can be attached to one prompt");
    } else {
        match load_prompt_image(argument) {
            Ok((image, name, source_bytes)) => {
                let total_source_bytes =
                    app.pending_image_source_bytes.saturating_add(source_bytes);
                if total_source_bytes > MAX_PROMPT_IMAGE_SOURCE_BYTES {
                    app.status = format!(
                        "Attached images exceed the {} MiB combined source limit",
                        MAX_PROMPT_IMAGE_SOURCE_BYTES / (1024 * 1024)
                    );
                } else {
                    app.pending_images.push(image);
                    app.pending_image_source_bytes = total_source_bytes;
                    app.status = format!(
                        "Attached {name} · {} image(s) ready for the next prompt",
                        app.pending_images.len()
                    );
                }
            }
            Err(error) => {
                let message = format!("{error:#}");
                app.status = format!(
                    "Could not attach image: {}",
                    sanitize_terminal_text(&message)
                );
            }
        }
    }
    app.clear_prompt_text();
    app.cursor = 0;
    app.reset_prompt_undo_after_submit();
    true
}

enum ThemeCommand {
    Show,
    Open,
    Reload,
    Set(String),
}

fn parse_tui_theme_command(prompt: &str) -> Option<std::result::Result<ThemeCommand, String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/theme")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let argument = argument.trim();
    if argument.is_empty() {
        return Some(Ok(ThemeCommand::Open));
    }
    if argument.eq_ignore_ascii_case("current") {
        return Some(Ok(ThemeCommand::Show));
    }
    if argument.eq_ignore_ascii_case("reload") {
        return Some(Ok(ThemeCommand::Reload));
    }
    if argument.eq_ignore_ascii_case("help") {
        return Some(Err(
            "Use /theme to choose a theme, /theme <name> to set one, or /theme reload to rescan files"
                .to_owned(),
        ));
    }
    Some(Ok(ThemeCommand::Set(argument.to_owned())))
}

fn clear_submitted_command(app: &mut App, command: &str) {
    if app.prompt_matches(command) {
        app.clear_prompt_text();
        app.cursor = 0;
        app.exit_prompt_history_browsing();
        app.reset_prompt_undo_after_submit();
    }
}

fn parse_bash_prompt(prompt: &str) -> Option<std::result::Result<(String, bool), String>> {
    let (command, exclude_from_context) = if let Some(command) = prompt.strip_prefix("!!") {
        (command, true)
    } else {
        let command = prompt.strip_prefix('!')?;
        (command, false)
    };
    let command = command.trim();
    if command.is_empty() {
        return Some(Err("Type a command after ! or !!".to_owned()));
    }
    Some(Ok((command.to_owned(), exclude_from_context)))
}

fn parse_tui_todos_command(prompt: &str) -> Option<std::result::Result<(), String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/todos")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    if argument.trim().is_empty() {
        Some(Ok(()))
    } else {
        Some(Err("Use /todos to view the current TODO list".to_owned()))
    }
}

fn handle_tui_todos_command(app: &mut App, prompt: &str) -> bool {
    let Some(parsed) = parse_tui_todos_command(prompt) else {
        return false;
    };
    match parsed {
        Ok(()) => {
            app.show_todos = true;
            app.todos_scroll_from_bottom = 0;
            app.status = "TODO list · ↑/↓ scroll · PgUp/PgDn page · Esc close".to_owned();
        }
        Err(message) => app.status = message,
    }
    clear_submitted_command(app, prompt);
    true
}

fn handle_tui_resume_command(app: &mut App, store: Option<&SessionStore>, prompt: &str) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/resume") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    let argument = argument.trim();
    if !argument.is_empty() {
        match argument.parse::<SessionId>() {
            Ok(id) => {
                app.pending_resume_session = Some(id);
                app.status = format!("Resuming session {id}…");
            }
            Err(_) => {
                app.status = "Use /resume or /resume <session-id>".to_owned();
            }
        }
        clear_submitted_command(app, prompt);
        return true;
    }
    let Some(store) = store else {
        app.status = "Resume is available for local tabs".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    };
    match store.list_sessions() {
        Ok(summaries) => {
            let items = summaries
                .into_iter()
                .map(|summary| SessionPickerItem {
                    id: summary.id,
                    name: summary
                        .display_name
                        .unwrap_or_else(|| "(unnamed)".to_owned()),
                    entries: summary.entry_count,
                })
                .collect::<Vec<_>>();
            if items.is_empty() {
                app.status = "No saved sessions found".to_owned();
            } else {
                app.session_picker = Some(SessionPicker { items, selected: 0 });
                app.status = "Resume session · ↑/↓ select · Enter open · Esc cancel".to_owned();
            }
        }
        Err(error) => {
            app.status = format!("Could not list sessions: {error:#}");
        }
    }
    clear_submitted_command(app, prompt);
    true
}

fn handle_tui_clone_command(app: &mut App, session_id: Option<SessionId>, prompt: &str) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/clone") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    if !argument.trim().is_empty() {
        app.status = "Use /clone without arguments".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    }
    let Some(session_id) = session_id else {
        app.status = "Clone is available for local tabs".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    };
    app.pending_branch = Some((session_id, BranchPoint::Current, None));
    app.status = "Cloning session…".to_owned();
    clear_submitted_command(app, prompt);
    true
}

fn handle_tui_fork_command(
    app: &mut App,
    store: Option<&SessionStore>,
    session_id: Option<SessionId>,
    prompt: &str,
) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/fork") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    let (Some(store), Some(session_id)) = (store, session_id) else {
        app.status = "Fork is available for local tabs".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    };
    let snapshot = match store.load(session_id) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            app.status = format!("Could not load session: {error:#}");
            clear_submitted_command(app, prompt);
            return true;
        }
    };
    let branch = match snapshot.active_branch() {
        Ok(branch) => branch,
        Err(error) => {
            app.status = format!("Could not read session branch: {error:#}");
            clear_submitted_command(app, prompt);
            return true;
        }
    };
    let mut items = Vec::new();
    for entry in branch {
        if entry.kind != "message" {
            continue;
        }
        let message_type = entry.data.get("type").and_then(serde_json::Value::as_str);
        if !matches!(message_type, Some("user" | "user_with_images")) {
            continue;
        }
        let payload = entry.data.get("payload");
        let text = payload
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                payload
                    .and_then(|payload| payload.get("text"))
                    .and_then(serde_json::Value::as_str)
            })
            .unwrap_or("(image message)");
        items.push(BranchPickerItem {
            point: BranchPoint::At(entry.parent_id),
            label: sanitize_single_line(text).chars().take(80).collect(),
            prompt: Some(text.to_owned()),
            entry_id: Some(entry.id),
            has_children: false,
            folded: false,
        });
    }
    if items.is_empty() {
        app.status = "No user messages to fork from".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    }
    app.branch_picker = Some(BranchPicker {
        session_id,
        kind: BranchPickerKind::Fork,
        items,
        selected: 0,
        tree: None,
    });
    app.status = "Fork session · ↑/↓ select · Enter open · Esc cancel".to_owned();
    clear_submitted_command(app, prompt);
    true
}

fn session_tree_payload_text(payload: &Value) -> String {
    if let Some(text) = payload.as_str() {
        return text.to_owned();
    }
    if let Some(text) = payload.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    if let Some(text) = payload.get("content").and_then(Value::as_str) {
        return text.to_owned();
    }
    payload
        .get("replay")
        .and_then(|replay| replay.get("content"))
        .or_else(|| payload.get("content"))
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn session_tree_entry_text(
    kind: &str,
    data: &Value,
    tool_names: &HashMap<String, String>,
) -> (String, Option<String>) {
    let label = data
        .get("label")
        .and_then(Value::as_str)
        .filter(|label| !label.is_empty())
        .map(sanitize_single_line);
    let text = if kind == "message" {
        let role = data
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message");
        let payload = data.get("payload").unwrap_or(&Value::Null);
        let mut preview = session_tree_payload_text(payload);
        match role {
            "user" | "user_with_images" => {
                if preview.is_empty()
                    && payload
                        .get("images")
                        .and_then(Value::as_array)
                        .is_some_and(|images| !images.is_empty())
                {
                    preview = "(image message)".to_owned();
                }
                format!("user: {}", sanitize_single_line(&preview))
            }
            "assistant" => {
                if preview.trim().is_empty() {
                    let stop_reason = payload
                        .get("stop_reason")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if stop_reason == "aborted" {
                        "assistant: (aborted)".to_owned()
                    } else {
                        "assistant: (no text)".to_owned()
                    }
                } else {
                    format!("assistant: {}", sanitize_single_line(&preview))
                }
            }
            "tool_result" => {
                let name = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| tool_names.get(id))
                    .map(String::as_str)
                    .unwrap_or("tool");
                format!("tool_result {name}: {}", sanitize_single_line(&preview))
            }
            other => format!("{other}: {}", sanitize_single_line(&preview)),
        }
    } else {
        match kind {
            "model_change" => {
                let model = data
                    .get("model_id")
                    .or_else(|| data.get("modelId"))
                    .or_else(|| data.get("model"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                format!("[model: {}]", sanitize_single_line(model))
            }
            "thinking_level_change" => {
                let level = data
                    .get("thinking_level")
                    .or_else(|| data.get("thinkingLevel"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                format!("[thinking: {}]", sanitize_single_line(level))
            }
            "agent_settings_change" => "[settings]".to_owned(),
            "context_edit" => "[context edit]".to_owned(),
            "goal_state" => "[goal]".to_owned(),
            "todo_state" => "[todos]".to_owned(),
            "codemode_store" => "[codemode]".to_owned(),
            other => format!("[{other}]"),
        }
    };
    let text = text.chars().take(120).collect::<String>();
    (text, label)
}

fn session_tree_text_is_bookkeeping(text: &str) -> bool {
    [
        "[model:",
        "[thinking:",
        "[settings]",
        "[context edit]",
        "[goal]",
        "[todos]",
        "[codemode]",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
}

fn session_tree_node_matches_filter(node: &SessionTreeNode, filter: SessionTreeFilter) -> bool {
    match filter {
        SessionTreeFilter::Default => !session_tree_text_is_bookkeeping(&node.text),
        SessionTreeFilter::NoTools => {
            !session_tree_text_is_bookkeeping(&node.text) && !node.text.starts_with("tool_result ")
        }
        SessionTreeFilter::UserOnly => node.text.starts_with("user: "),
        SessionTreeFilter::LabeledOnly => node.label.is_some(),
        SessionTreeFilter::All => true,
    }
}

fn session_tree_node_matches_search(node: &SessionTreeNode, query: &str) -> bool {
    let searchable = format!(
        "{} {}",
        node.text,
        node.label.as_deref().unwrap_or_default()
    )
    .to_lowercase();
    query
        .split_whitespace()
        .all(|token| searchable.contains(&token.to_lowercase()))
}

fn session_tree_node_is_visible(tree: &SessionTreeState, node: &SessionTreeNode) -> bool {
    session_tree_node_matches_filter(node, tree.filter)
        && session_tree_node_matches_search(node, &tree.search_query)
}

fn session_tree_sort_active_first(ids: &mut [EntryId], active_path: &HashSet<EntryId>) {
    if let Some(position) = ids.iter().position(|id| active_path.contains(id)) {
        ids[..=position].rotate_right(1);
    }
}

fn flatten_session_tree_node(
    tree: &SessionTreeState,
    id: EntryId,
    prefix: &str,
    is_last: bool,
    is_root: bool,
    items: &mut Vec<BranchPickerItem>,
) {
    let Some(node) = tree.nodes.get(&id) else {
        return;
    };
    if !session_tree_node_is_visible(tree, node) {
        if tree.folded.contains(&id) {
            return;
        }
        let child_prefix = if is_root {
            prefix.to_owned()
        } else if is_last {
            format!("{prefix}   ")
        } else {
            format!("{prefix}│  ")
        };
        for (index, child) in node.children.iter().enumerate() {
            flatten_session_tree_node(
                tree,
                *child,
                &child_prefix,
                index + 1 == node.children.len(),
                is_root,
                items,
            );
        }
        return;
    }
    let folded = tree.folded.contains(&id);
    let has_children = !node.children.is_empty();
    let connector = if is_root {
        ""
    } else if is_last {
        "└─ "
    } else {
        "├─ "
    };
    let fold_marker = if has_children {
        if folded { "⊞ " } else { "⊟ " }
    } else {
        ""
    };
    let path_marker = if tree.active_path.contains(&id) {
        "• "
    } else {
        ""
    };
    let label_hint = node
        .label
        .as_ref()
        .map(|label| format!("[{label}] "))
        .unwrap_or_default();
    items.push(BranchPickerItem {
        point: BranchPoint::At(Some(id)),
        label: format!(
            "{prefix}{connector}{fold_marker}{path_marker}{label_hint}{}",
            node.text
        ),
        prompt: None,
        entry_id: Some(id),
        has_children,
        folded,
    });
    if folded {
        return;
    }
    let child_prefix = if is_root {
        prefix.to_owned()
    } else if is_last {
        format!("{prefix}   ")
    } else {
        format!("{prefix}│  ")
    };
    for (index, child) in node.children.iter().enumerate() {
        flatten_session_tree_node(
            tree,
            *child,
            &child_prefix,
            index + 1 == node.children.len(),
            false,
            items,
        );
    }
}

fn flatten_session_tree(tree: &SessionTreeState) -> Vec<BranchPickerItem> {
    let mut items = Vec::new();
    for (index, root) in tree.roots.iter().enumerate() {
        flatten_session_tree_node(
            tree,
            *root,
            "",
            index + 1 == tree.roots.len(),
            true,
            &mut items,
        );
    }
    items
}

fn refresh_branch_picker_tree(picker: &mut BranchPicker) {
    let selected_id = picker
        .items
        .get(picker.selected)
        .and_then(|item| item.entry_id);
    if let Some(tree) = picker.tree.as_ref() {
        picker.items = flatten_session_tree(tree);
    }
    if let Some(selected_id) = selected_id {
        if let Some(index) = picker
            .items
            .iter()
            .position(|item| item.entry_id == Some(selected_id))
        {
            picker.selected = index;
        } else if let Some(tree) = picker.tree.as_ref() {
            let mut cursor = tree.nodes.get(&selected_id).and_then(|node| node.parent_id);
            while let Some(id) = cursor {
                if let Some(index) = picker
                    .items
                    .iter()
                    .position(|item| item.entry_id == Some(id))
                {
                    picker.selected = index;
                    break;
                }
                cursor = tree.nodes.get(&id).and_then(|node| node.parent_id);
            }
        }
    }
    picker.selected = picker.selected.min(picker.items.len().saturating_sub(1));
}

fn session_tree_fold_or_up(picker: &mut BranchPicker) {
    let Some(id) = picker
        .items
        .get(picker.selected)
        .and_then(|item| item.entry_id)
    else {
        return;
    };
    let Some(tree) = picker.tree.as_mut() else {
        return;
    };
    let foldable = tree
        .nodes
        .get(&id)
        .is_some_and(|node| !node.children.is_empty());
    if foldable && !tree.folded.contains(&id) {
        tree.folded.insert(id);
        refresh_branch_picker_tree(picker);
        return;
    }
    let parent = tree.nodes.get(&id).and_then(|node| node.parent_id);
    if let Some(parent) = parent
        && let Some(index) = picker
            .items
            .iter()
            .position(|item| item.entry_id == Some(parent))
    {
        picker.selected = index;
    }
}

fn session_tree_unfold_or_down(picker: &mut BranchPicker) {
    let Some(id) = picker
        .items
        .get(picker.selected)
        .and_then(|item| item.entry_id)
    else {
        return;
    };
    let Some(tree) = picker.tree.as_mut() else {
        return;
    };
    if tree.folded.remove(&id) {
        refresh_branch_picker_tree(picker);
        return;
    }
    let child = tree
        .nodes
        .get(&id)
        .and_then(|node| node.children.first().copied());
    if let Some(child) = child
        && let Some(index) = picker
            .items
            .iter()
            .position(|item| item.entry_id == Some(child))
    {
        picker.selected = index;
    }
}

fn open_branch_tree(app: &mut App, store: Option<&SessionStore>, session_id: Option<SessionId>) {
    let (Some(store), Some(session_id)) = (store, session_id) else {
        app.status = "Session tree is available for local tabs".to_owned();
        return;
    };
    let snapshot = match store.load(session_id) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            app.status = format!("Could not load session: {error:#}");
            return;
        }
    };
    let mut tool_names = HashMap::new();
    for entry in &snapshot.entries {
        if entry.kind != "message"
            || entry.data.get("type").and_then(Value::as_str) != Some("assistant")
        {
            continue;
        }
        let Some(calls) = entry
            .data
            .get("payload")
            .and_then(|payload| payload.get("tool_calls"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for call in calls {
            if let (Some(id), Some(name)) = (
                call.get("id").and_then(Value::as_str),
                call.get("name").and_then(Value::as_str),
            ) {
                tool_names.insert(id.to_owned(), name.to_owned());
            }
        }
    }
    let ids = snapshot
        .entries
        .iter()
        .map(|entry| entry.id)
        .collect::<HashSet<_>>();
    let mut children_by_parent = HashMap::<EntryId, Vec<EntryId>>::new();
    let mut roots = Vec::new();
    let mut nodes = HashMap::new();
    for entry in &snapshot.entries {
        let (text, label) = session_tree_entry_text(&entry.kind, &entry.data, &tool_names);
        nodes.insert(
            entry.id,
            SessionTreeNode {
                id: entry.id,
                parent_id: entry.parent_id,
                children: Vec::new(),
                text,
                label,
            },
        );
        if let Some(parent) = entry.parent_id.filter(|parent| ids.contains(parent)) {
            children_by_parent.entry(parent).or_default().push(entry.id);
        } else {
            roots.push(entry.id);
        }
    }
    let mut active_path = HashSet::new();
    let mut cursor = snapshot.active_leaf;
    while let Some(id) = cursor {
        if !active_path.insert(id) {
            break;
        }
        cursor = nodes.get(&id).and_then(|node| node.parent_id);
    }
    for node in nodes.values_mut() {
        if let Some(mut children) = children_by_parent.remove(&node.id) {
            session_tree_sort_active_first(&mut children, &active_path);
            node.children = children;
        }
    }
    session_tree_sort_active_first(&mut roots, &active_path);
    let tree = SessionTreeState {
        nodes,
        roots,
        active_path,
        folded: HashSet::new(),
        leaf: snapshot.active_leaf,
        filter: SessionTreeFilter::Default,
        search_query: String::new(),
    };
    let items = flatten_session_tree(&tree);
    if items.is_empty() {
        app.status = "No session entries to show".to_owned();
        return;
    }
    let selected = tree
        .leaf
        .and_then(|leaf| items.iter().position(|item| item.entry_id == Some(leaf)))
        .unwrap_or(0);
    app.branch_picker = Some(BranchPicker {
        session_id,
        kind: BranchPickerKind::Tree,
        items,
        selected,
        tree: Some(tree),
    });
    app.status = "Session tree · ↑/↓ move · PgUp/PgDn page · Ctrl/Alt+←/→ branch · type to search · Ctrl+T/U/A filter · Enter open · Esc cancel"
        .to_owned();
}

fn handle_tui_tree_command(
    app: &mut App,
    store: Option<&SessionStore>,
    session_id: Option<SessionId>,
    prompt: &str,
) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/tree") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    open_branch_tree(app, store, session_id);
    clear_submitted_command(app, prompt);
    true
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClipboardPasteTarget {
    Prompt,
    Interaction,
}

#[derive(Clone, Debug)]
enum ClipboardPayload {
    Text(String),
    Image(Vec<u8>),
    Empty,
    Error(String),
}

fn write_clipboard_system(text: &str) -> std::result::Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.set_text(text.to_owned()))
        .map_err(|error| error.to_string())
}

fn write_osc52_clipboard(text: &str) -> std::result::Result<(), String> {
    let encoded = STANDARD.encode(text.as_bytes());
    let mut stdout = io::stdout();
    if write!(stdout, "\x1b]52;c;{encoded}\x07").is_err() || stdout.flush().is_err() {
        Err("OSC 52 clipboard write failed".to_owned())
    } else {
        Ok(())
    }
}

fn is_question_interaction(app: &App) -> bool {
    app.state == RunState::AwaitingInteraction
        && app
            .current_interaction()
            .is_some_and(|request| matches!(request.kind(), InteractionKind::Question { .. }))
}

fn prompt_paste_target_available(app: &App) -> bool {
    matches!(app.state, RunState::Editing | RunState::Running)
        && app.current_interaction().is_none()
        && !app.has_pending_session_operation()
        && prompt_editor_active(app)
}

fn clipboard_paste_target(app: &App) -> Option<ClipboardPasteTarget> {
    if app.is_view_only() {
        return None;
    }
    if is_question_interaction(app) {
        return Some(ClipboardPasteTarget::Interaction);
    }
    if app.login.is_some()
        || app.access_panel.is_some()
        || app.model_picker.is_some()
        || app.theme_picker.is_some()
        || app.thinking_picker.is_some()
        || app.session_picker.is_some()
        || app.settings_picker.is_some()
        || app.scoped_models_editor.is_some()
        || app.durable_panel.is_some()
        || app.branch_picker.is_some()
        || app.tool_detail_focus.is_some()
        || app.show_todos
    {
        return None;
    }
    prompt_paste_target_available(app).then_some(ClipboardPasteTarget::Prompt)
}

fn choose_clipboard_payload(image: Option<Vec<u8>>, text: Option<String>) -> ClipboardPayload {
    if let Some(image) = image {
        return ClipboardPayload::Image(image);
    }
    match text.filter(|text| !text.is_empty()) {
        Some(text) => ClipboardPayload::Text(text),
        None => ClipboardPayload::Empty,
    }
}

fn read_clipboard_payload(allow_image: bool) -> ClipboardPayload {
    let mut clipboard = match arboard::Clipboard::new() {
        Ok(clipboard) => clipboard,
        Err(error) => {
            return ClipboardPayload::Error(format!(
                "Could not open the system clipboard: {}",
                sanitize_terminal_text(&error.to_string())
            ));
        }
    };
    let image = if allow_image {
        match clipboard.get_image() {
            Ok(image) => match clipboard_image_png(image) {
                Ok(png) => Some(png),
                Err(error) => {
                    return ClipboardPayload::Error(format!(
                        "Could not read the clipboard image: {}",
                        sanitize_terminal_text(&format!("{error:#}"))
                    ));
                }
            },
            Err(_) => None,
        }
    } else {
        None
    };
    let text = clipboard
        .get_text()
        .ok()
        .filter(|text| !text.is_empty())
        .map(|text| normalize_bracketed_paste(&text));
    choose_clipboard_payload(image, text)
}

fn apply_clipboard_paste(
    app: &mut App,
    target: ClipboardPasteTarget,
    payload: ClipboardPayload,
) -> bool {
    match payload {
        ClipboardPayload::Image(png) => {
            if target == ClipboardPasteTarget::Interaction {
                app.status = "Clipboard images can only be attached to a prompt".to_owned();
                return false;
            }
            if !prompt_paste_target_available(app) {
                app.status =
                    "Clipboard paste is available while editing or answering a question".to_owned();
                return false;
            }
            attach_clipboard_image(app, png)
        }
        ClipboardPayload::Text(text) => {
            let text = normalize_bracketed_paste(&text);
            if text.is_empty() {
                app.status = "Clipboard is empty or contains no supported text or image".to_owned();
                return false;
            }
            match target {
                ClipboardPasteTarget::Interaction => {
                    if !is_question_interaction(app) {
                        app.status = "The interaction changed before the clipboard paste completed"
                            .to_owned();
                        return false;
                    }
                    for character in text.chars() {
                        app.insert_interaction_char(character);
                    }
                    app.status = "Pasted clipboard text".to_owned();
                    false
                }
                ClipboardPasteTarget::Prompt => {
                    if !prompt_paste_target_available(app) {
                        app.status =
                            "Clipboard paste is available while editing or answering a question"
                                .to_owned();
                        return false;
                    }
                    app.insert_prompt_paste(&text);
                    app.pending_paste_autocomplete = true;
                    app.status = "Pasted clipboard text".to_owned();
                    true
                }
            }
        }
        ClipboardPayload::Empty => {
            app.status = "Clipboard is empty or contains no supported text or image".to_owned();
            false
        }
        ClipboardPayload::Error(message) => {
            app.status = sanitize_terminal_text(&message);
            false
        }
    }
}

fn spawn_clipboard_paste(
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    tab_id: usize,
    target: ClipboardPasteTarget,
) {
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let payload = tokio::task::spawn_blocking(move || {
            read_clipboard_payload(target == ClipboardPasteTarget::Prompt)
        })
        .await
        .unwrap_or_else(|error| {
            ClipboardPayload::Error(format!("Clipboard read task failed: {error}"))
        });
        let _ = event_tx.send((tab_id, UiEvent::ClipboardPasteFinished { target, payload }));
    });
}

fn spawn_clipboard_copy(
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    tab_id: usize,
    text: String,
    truncated: bool,
) {
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let write_text = text.clone();
        let system_error = tokio::task::spawn_blocking(move || write_clipboard_system(&write_text))
            .await
            .unwrap_or_else(|error| Err(format!("Clipboard write task failed: {error}")))
            .err();
        let _ = event_tx.send((
            tab_id,
            UiEvent::ClipboardCopyFinished {
                text,
                truncated,
                system_error,
            },
        ));
    });
}

fn clipboard_image_png(image: arboard::ImageData<'_>) -> Result<Vec<u8>> {
    let width = u32::try_from(image.width).context("clipboard image width")?;
    let height = u32::try_from(image.height).context("clipboard image height")?;
    let rgba = image::RgbaImage::from_raw(width, height, image.bytes.into_owned())
        .context("clipboard image data is not RGBA")?;
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(rgba)
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .context("encode clipboard image")?;
    Ok(png)
}

fn attach_clipboard_image(app: &mut App, png: Vec<u8>) -> bool {
    if app.pending_images.len() >= MAX_PROMPT_IMAGES {
        app.status = format!("At most {MAX_PROMPT_IMAGES} images can be attached to one prompt");
        return false;
    }
    let total_source_bytes = app.pending_image_source_bytes.saturating_add(png.len());
    if total_source_bytes > MAX_PROMPT_IMAGE_SOURCE_BYTES {
        app.status = format!(
            "Attached images exceed the {} MiB combined source limit",
            MAX_PROMPT_IMAGE_SOURCE_BYTES / (1024 * 1024)
        );
        return false;
    }
    match RawImageContent::from_image_bytes(&png) {
        Ok(image) => {
            app.pending_images.push(image);
            app.pending_image_source_bytes = total_source_bytes;
            app.status = format!(
                "Pasted image from clipboard · {} image(s) ready for the next prompt",
                app.pending_images.len()
            );
            true
        }
        Err(error) => {
            app.status = format!(
                "Could not attach the clipboard image: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
            false
        }
    }
}

fn handle_tui_copy_command(
    app: &mut App,
    session_reader: Option<&SessionReadHandle>,
    prompt: &str,
    tab_id: usize,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) -> bool {
    if prompt.trim() != "/copy" {
        return false;
    }
    let mut read_error = None;
    let text = match session_reader {
        Some(reader) => match reader.load() {
            Ok(snapshot) => snapshot.last_assistant_text,
            Err(error) => {
                read_error = Some(format!("{error:#}"));
                app.last_assistant_text.clone()
            }
        },
        None => app.last_assistant_text.clone(),
    };
    let Some(text) = text.filter(|text| !text.trim().is_empty()) else {
        app.status = match read_error {
            Some(error) => format!("Could not read the last message: {error}"),
            None => "No assistant message to copy".to_owned(),
        };
        clear_submitted_command(app, prompt);
        return true;
    };
    const MAX_COPY_BYTES: usize = 100_000;
    let (text, truncated) = if text.len() > MAX_COPY_BYTES {
        let mut end = MAX_COPY_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        (&text[..end], true)
    } else {
        (text.as_str(), false)
    };
    let text = text.to_owned();
    app.status = "Copying last assistant message…".to_owned();
    spawn_clipboard_copy(event_tx, tab_id, text, truncated);
    clear_submitted_command(app, prompt);
    true
}

fn handle_tui_hotkeys_command(app: &mut App, prompt: &str) -> bool {
    if prompt.trim() != "/hotkeys" {
        return false;
    }
    app.finish_assistant_markdown();
    app.transcript.push('\n');
    app.transcript.begin_markdown();
    let keymap = app.keymap.current();
    let keys = |action| keymap.display_keys(action);
    app.transcript.push_str("### Keyboard shortcuts\n");
    app.transcript
        .push_str("- `Enter` send · `Shift+Enter` newline\n");
    app.transcript
        .push_str("- `Ctrl+C` clear · `Ctrl+C` twice exit · `Ctrl+D` exit\n");
    app.transcript.push_str(&format!(
        "- `Esc` interrupt · {} thinking · {} model forward · {} model backward\n",
        keys(keymap::THINKING_CYCLE),
        keys(keymap::MODEL_CYCLE_FORWARD),
        keys(keymap::MODEL_CYCLE_BACKWARD)
    ));
    app.transcript.push_str(&format!(
        "- {} model selector · {} paste clipboard · {} copy last message\n",
        keys(keymap::MODEL_SELECT),
        keys(keymap::CLIPBOARD_PASTE_IMAGE),
        keys(keymap::MESSAGE_COPY)
    ));
    app.transcript.push_str(&format!(
        "- {} new tab · {} switch · {} close\n",
        keys(keymap::TAB_NEW),
        keys(keymap::TAB_NEXT),
        keys(keymap::TAB_CLOSE)
    ));
    app.transcript.push_str(
        "- `Esc` twice opens the session tree · `↑/↓` move · `PgUp/PgDn` page · `Ctrl/Alt+←/→` fold/unfold\n",
    );
    app.transcript.push_str(&format!(
        "- {} tool details · `F4` browse tools · {} goal/TODO · {} thinking blocks\n",
        keys(keymap::TOOLS_EXPAND),
        keys(keymap::PROGRESS_TOGGLE),
        keys(keymap::THINKING_TOGGLE)
    ));
    app.transcript.push_str(&format!(
        "- {} queue follow-up · {} restore queued messages · {} external editor\n",
        keys(keymap::MESSAGE_FOLLOW_UP),
        keys(keymap::MESSAGE_DEQUEUE),
        keys(keymap::EDITOR_EXTERNAL)
    ));
    app.transcript.push_str(&format!(
        "- {} save thinking level (session only; not persisted) · {} suspend\n",
        keys(keymap::THINKING_SAVE),
        keys(keymap::SUSPEND)
    ));
    app.transcript
        .push_str("- `Ctrl+-` undo · `Ctrl+Shift+Z` redo · `Ctrl+W` delete word\n");
    app.transcript.push_str(
        "- `/settings` · `/model` · `/copy` · `/thinking` · `/name` · `/session` · `/todos` · `/theme`\n",
    );
    app.transcript.push_str(
        "- `/compact` · `/auto-compact` · `/auto-retry` · `/image` · `/steer` · `/follow-up`\n",
    );
    app.transcript.push_str(
        "- `/tree` · `/fork` · `/resume` · `/clone` · `/reload` (themes, prompt templates, skills)\n",
    );
    app.transcript.push_str(
        "- `/scoped-models` · ↑/↓ select · Space/Enter toggle · a all · c clear · s save · Esc close\n",
    );
    app.transcript.push_str(
        "- `/durable` (remote owner) · ↑/↓ select · Enter details · n next page · r refresh · Esc back/close · read-only\n",
    );
    app.transcript.push_str(&format!(
        "- Keybindings: `{}` · object of action id -> key string or array · `/reload` re-reads it\n",
        app.keymap
            .path()
            .map_or_else(|| "~/.vanora/keybindings.json".to_owned(), |path| path.display().to_string())
    ));
    app.transcript.end_markdown();
    app.transcript.push('\n');
    app.status = "Keyboard shortcuts".to_owned();
    app.follow_output();
    clear_submitted_command(app, prompt);
    true
}

fn handle_tui_export_command(
    app: &mut App,
    session_reader: Option<&SessionReadHandle>,
    prompt: &str,
) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/export") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    let output_path = argument.trim();
    let Some(reader) = session_reader else {
        app.status = "Session export is unavailable for this tab".to_owned();
        clear_submitted_command(app, prompt);
        return true;
    };
    match reader.export_html((!output_path.is_empty()).then_some(output_path)) {
        Ok(path) => {
            app.status = format!("Exported session to {}", path.display());
            app.transcript
                .push_str(&format!("\n[session exported: {}]\n", path.display()));
        }
        Err(error) => {
            app.status = format!(
                "Could not export session: {}",
                sanitize_terminal_text(&format!("{error:#}"))
            );
        }
    }
    app.follow_output();
    clear_submitted_command(app, prompt);
    true
}

fn handle_tui_theme_command(app: &mut App, prompt: &str) -> bool {
    let Some(parsed) = parse_tui_theme_command(prompt) else {
        return false;
    };
    match parsed {
        Err(message) => {
            app.status = message;
            clear_submitted_command(app, prompt);
        }
        Ok(ThemeCommand::Show) => {
            app.status = format!(
                "Theme: {} · active palette: {}",
                theme::active_setting(),
                theme::active_name()
            );
            clear_submitted_command(app, prompt);
        }
        Ok(ThemeCommand::Open) => {
            let items = theme::available_settings();
            let current_setting = theme::active_setting();
            let current_name = theme::active_name();
            let selected = items
                .iter()
                .position(|item| item == &current_setting)
                .or_else(|| items.iter().position(|item| item == &current_name))
                .unwrap_or(0);
            app.theme_picker = Some(ThemePicker { items, selected });
            app.scroll_from_bottom = 0;
            app.status = "Choose a theme · ↑/↓ preview · Enter save · Esc cancel".to_owned();
            clear_submitted_command(app, prompt);
        }
        Ok(ThemeCommand::Reload) => match theme::reload_custom_themes() {
            Ok(reload) => {
                let warnings = if reload.warnings.is_empty() {
                    String::new()
                } else {
                    format!(
                        " · {} warning(s): {}",
                        reload.warnings.len(),
                        reload.warnings.join("; ")
                    )
                };
                app.status = if reload.fell_back_to_system {
                    format!(
                        "Reloaded {} custom theme(s) · selected theme unavailable; switched to system and saved preference{warnings}",
                        reload.loaded
                    )
                } else {
                    format!("Reloaded {} custom theme(s){warnings}", reload.loaded)
                };
                clear_submitted_command(app, prompt);
            }
            Err(error) => {
                app.status = format!(
                    "Could not reload themes: {}",
                    sanitize_terminal_text(&format!("{error:#}"))
                );
            }
        },
        Ok(ThemeCommand::Set(setting)) => match theme::save_setting(&setting) {
            Ok(name) => {
                app.status = format!("Theme set to {name}");
                clear_submitted_command(app, prompt);
            }
            Err(error) => {
                app.status = format!(
                    "Could not set theme: {}",
                    sanitize_terminal_text(&format!("{error:#}"))
                );
            }
        },
    }
    true
}

fn available_settings_rows(app: &App) -> Vec<SettingsRow> {
    if app.is_view_only() {
        return vec![SettingsRow::Theme];
    }
    vec![
        SettingsRow::Model,
        SettingsRow::ThinkingLevel,
        SettingsRow::Theme,
        SettingsRow::AutoCompaction,
        SettingsRow::AutoRetry,
        SettingsRow::SteeringMode,
        SettingsRow::FollowUpMode,
    ]
}

fn settings_row_value(app: &App, row: SettingsRow) -> String {
    match row {
        SettingsRow::Model => app
            .current_model_value
            .clone()
            .unwrap_or_else(|| app.model_label.clone()),
        SettingsRow::ThinkingLevel => thinking_selection_label(app.thinking_selection).to_owned(),
        SettingsRow::Theme => theme::active_setting(),
        SettingsRow::AutoCompaction => {
            if app.auto_compaction_enabled {
                "on".to_owned()
            } else {
                "off".to_owned()
            }
        }
        SettingsRow::AutoRetry => {
            if app.auto_retry_enabled {
                "on".to_owned()
            } else {
                "off".to_owned()
            }
        }
        SettingsRow::SteeringMode => queue_mode_label(app.steering_mode).to_owned(),
        SettingsRow::FollowUpMode => queue_mode_label(app.follow_up_mode).to_owned(),
    }
}

fn open_settings_picker(app: &mut App) {
    let items = available_settings_rows(app);
    app.settings_picker = Some(SettingsPicker { items, selected: 0 });
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status = "Settings · ↑/↓ select · Enter/Space change · Esc close".to_owned();
}

fn handle_tui_settings_command(app: &mut App, prompt: &str) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/settings") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    if !argument.trim().is_empty() {
        app.status = "Use /settings without arguments".to_owned();
    } else {
        open_settings_picker(app);
    }
    clear_submitted_command(app, prompt);
    true
}

fn scoped_model_key(provider: &str, model_id: &str) -> String {
    format!("{provider}/{model_id}")
}

fn scoped_selection_is_enabled(enabled: Option<&[String]>, key: &str) -> bool {
    enabled.is_none_or(|ids| ids.iter().any(|id| id == key))
}

fn scoped_selection_toggle(
    enabled: Option<&[String]>,
    all_ids: &[String],
    key: &str,
) -> Option<Vec<String>> {
    let ids = match enabled {
        None => all_ids
            .iter()
            .filter(|id| id.as_str() != key)
            .cloned()
            .collect::<Vec<_>>(),
        Some(ids) => {
            let mut ids = ids.to_vec();
            if let Some(index) = ids.iter().position(|id| id == key) {
                ids.remove(index);
            } else {
                ids.push(key.to_owned());
            }
            ids
        }
    };
    if ids.len() == all_ids.len() && all_ids.iter().all(|id| ids.contains(id)) {
        None
    } else {
        Some(ids)
    }
}

fn scoped_selection_from_scope(
    scope: &[ScopedModel],
    options: &[ScopedModelOption],
) -> Option<Vec<String>> {
    if scope.is_empty() {
        return None;
    }
    let all_ids = options
        .iter()
        .map(ScopedModelOption::key)
        .collect::<Vec<_>>();
    let enabled = scope
        .iter()
        .map(|model| scoped_model_key(&model.provider, &model.model_id))
        .filter(|key| all_ids.iter().any(|id| id == key))
        .collect::<Vec<_>>();
    if enabled.len() == all_ids.len() && all_ids.iter().all(|id| enabled.contains(id)) {
        None
    } else {
        Some(enabled)
    }
}

fn scoped_scope_from_selection(
    enabled: Option<&[String]>,
    options: &[ScopedModelOption],
) -> Vec<ScopedModel> {
    let Some(ids) = enabled else {
        return Vec::new();
    };
    let scope = ids
        .iter()
        .filter_map(|id| {
            options.iter().find_map(|option| {
                (option.key() == *id).then(|| ScopedModel {
                    provider: option.provider.clone(),
                    model_id: option.model_id.clone(),
                    thinking_level: None,
                })
            })
        })
        .collect::<Vec<_>>();
    if scope.is_empty() || scope.len() == options.len() {
        Vec::new()
    } else {
        scope
    }
}

#[derive(Debug, Eq, PartialEq)]
enum ScopedModelsSave {
    Clear,
    Persist(Vec<String>),
}

fn scoped_models_save_action(
    enabled: Option<&[String]>,
    options: &[ScopedModelOption],
) -> ScopedModelsSave {
    let Some(ids) = enabled else {
        return ScopedModelsSave::Clear;
    };
    let patterns = ids
        .iter()
        .filter(|id| options.iter().any(|option| option.key() == **id))
        .cloned()
        .collect::<Vec<_>>();
    if patterns.is_empty()
        || options
            .iter()
            .all(|option| patterns.contains(&option.key()))
    {
        ScopedModelsSave::Clear
    } else {
        ScopedModelsSave::Persist(patterns)
    }
}

fn scoped_selection_label(enabled: Option<&[String]>, total: usize) -> String {
    match enabled {
        None => format!("all {total} enabled"),
        Some(ids) => format!("{}/{} enabled", ids.len(), total),
    }
}

fn open_scoped_models_editor(app: &mut App) {
    if app.remote_access.is_some() {
        app.status = if app.is_view_only() {
            "Model scope is server-side and unavailable for view-only remote tabs".to_owned()
        } else {
            "Model scope is server-side and unavailable from remote tabs".to_owned()
        };
        return;
    }
    if app.scoped_model_options.is_empty() {
        app.status = "No authenticated chat models are available for this session".to_owned();
        return;
    }
    let all_ids = app
        .scoped_model_options
        .iter()
        .map(ScopedModelOption::key)
        .collect::<Vec<_>>();
    let enabled_ids = scoped_selection_from_scope(&app.scoped_models, &app.scoped_model_options);
    let current_model = app.current_model_value.clone();
    let items = app
        .scoped_model_options
        .iter()
        .map(|option| ScopedModelsEditorItem {
            provider: option.provider.clone(),
            model_id: option.model_id.clone(),
            key: option.key(),
            name: option.name.clone(),
            current: current_model.as_deref() == Some(option.key().as_str()),
        })
        .collect::<Vec<_>>();
    let selected = items
        .iter()
        .position(|item| item.current)
        .unwrap_or_default();
    let label = scoped_selection_label(enabled_ids.as_deref(), all_ids.len());
    app.scoped_models_editor = Some(ScopedModelsEditor {
        items,
        selected,
        enabled_ids,
        dirty: false,
    });
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status = format!(
        "Model scope · {label} · Space/Enter toggle · a all · c clear · s save · Esc close"
    );
}

fn parse_tui_scoped_models_command(prompt: &str) -> Option<std::result::Result<(), String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/scoped-models")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    if argument.trim().is_empty() {
        Some(Ok(()))
    } else {
        Some(Err("Use /scoped-models without arguments".to_owned()))
    }
}

fn handle_tui_scoped_models_command(app: &mut App, prompt: &str) -> bool {
    let Some(parsed) = parse_tui_scoped_models_command(prompt) else {
        return false;
    };
    match parsed {
        Ok(()) => open_scoped_models_editor(app),
        Err(message) => app.status = message,
    }
    clear_submitted_command(app, prompt);
    true
}

fn durable_task_status(task: &RemoteDurableTask) -> &str {
    task.state
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
}

fn durable_task_row(task: &RemoteDurableTask) -> String {
    let blocked = task
        .blocked_reason
        .as_deref()
        .filter(|reason| !reason.trim().is_empty())
        .map(|reason| format!(" · blocked: {}", sanitize_single_line(reason)))
        .unwrap_or_default();
    format!(
        "#{} · {} v{} · {} · restarts {}{blocked}",
        task.id,
        sanitize_single_line(&task.kind),
        task.version,
        sanitize_single_line(durable_task_status(task)),
        task.restarts
    )
}

fn durable_entry_row(entry: &RemoteDurableEntry) -> String {
    let by_task = entry
        .by_task_id
        .map(|task_id| format!(" · task #{task_id}"))
        .unwrap_or_default();
    let data = entry
        .data
        .as_ref()
        .map(|data| format!(" · {}", sanitize_single_line(&data.to_string())))
        .unwrap_or_default();
    format!(
        "#{} · {}{by_task}{data}",
        entry.id,
        sanitize_single_line(&entry.kind)
    )
}

fn durable_detail_begin_next_page(detail: &mut DurableTaskDetail) -> Option<i64> {
    if detail.loading {
        return None;
    }
    let after = detail.next_after?;
    detail.loading = true;
    Some(after)
}

fn durable_detail_append_page(detail: &mut DurableTaskDetail, page: RemoteDurableEntriesPage) {
    for entry in page.entries {
        if !detail
            .entries
            .iter()
            .any(|existing| existing.id == entry.id)
        {
            detail.entries.push(entry);
        }
    }
    detail.next_after = page.next_after;
    detail.loading = false;
}

fn request_durable_tasks(
    client: RemoteServerClient,
    tab_id: usize,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    tokio::spawn(async move {
        let result = client
            .list_durable_tasks()
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((tab_id, UiEvent::DurableTasksLoaded { result }));
    });
}

fn request_durable_task_detail(
    client: RemoteServerClient,
    tab_id: usize,
    task_id: i64,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    tokio::spawn(async move {
        let result = async {
            let task = client.get_durable_task(task_id).await?;
            let page = client
                .get_durable_conversation_entries_page(task.conversation_id, None, Some(50))
                .await?;
            Ok::<_, anyhow::Error>((task, page))
        }
        .await
        .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((tab_id, UiEvent::DurableTaskDetailLoaded { task_id, result }));
    });
}

fn request_durable_entries_page(
    client: RemoteServerClient,
    tab_id: usize,
    task_id: i64,
    conversation_id: i64,
    after: i64,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    tokio::spawn(async move {
        let result = client
            .get_durable_conversation_entries_page(conversation_id, Some(after), Some(50))
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((
            tab_id,
            UiEvent::DurableEntriesPageLoaded { task_id, result },
        ));
    });
}

fn parse_tui_durable_command(prompt: &str) -> Option<std::result::Result<(), String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/durable")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    if argument.trim().is_empty() {
        Some(Ok(()))
    } else {
        Some(Err("Use /durable without arguments".to_owned()))
    }
}

fn handle_tui_durable_command(
    app: &mut App,
    tab_id: usize,
    remote: Option<(RemoteServerClient, RemoteAccess)>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
) -> bool {
    let Some(parsed) = parse_tui_durable_command(prompt) else {
        return false;
    };
    match parsed {
        Err(message) => app.status = message,
        Ok(()) => match remote {
            Some((client, RemoteAccess::Owner)) => {
                app.durable_panel = Some(DurablePanel {
                    tasks: Vec::new(),
                    selected: 0,
                    loading: true,
                    detail: None,
                });
                app.scroll_from_bottom = 0;
                app.status = "Loading Durable tasks…".to_owned();
                request_durable_tasks(client, tab_id, event_tx.clone());
            }
            Some((_, RemoteAccess::Grant { .. })) => {
                app.status =
                    "Durable is owner/server-only · grant tokens cannot view Durable tasks"
                        .to_owned();
            }
            None => {
                app.status =
                    "Durable is owner/server-only · connect to a Vanora server as its owner"
                        .to_owned();
            }
        },
    }
    clear_submitted_command(app, prompt);
    true
}

fn render_durable_panel(panel: &DurablePanel) -> String {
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

fn durable_detail_fields(detail: &DurableTaskDetail) -> Vec<(&'static str, String)> {
    let task = &detail.task;
    let mut fields = vec![
        ("id", task.id.to_string()),
        ("conversation", task.conversation_id.to_string()),
        (
            "kind",
            format!("{} v{}", sanitize_single_line(&task.kind), task.version),
        ),
        ("status", durable_task_status(task).to_owned()),
        ("restarts", task.restarts.to_string()),
        ("background", task.background.to_string()),
        ("abort requested", task.abort_requested.to_string()),
    ];
    if let Some(request_id) = &task.request_id {
        fields.push(("request id", sanitize_single_line(request_id)));
    }
    if let Some(owner) = task.owner {
        fields.push(("owner", owner.to_string()));
    }
    if let Some(reason) = &task.blocked_reason {
        fields.push(("blocked", sanitize_single_line(reason)));
    }
    if let Some(reason) = &task.abort_reason {
        fields.push(("abort reason", sanitize_single_line(reason)));
    }
    if let Some(abandon) = task.abandon_on_restart {
        fields.push(("abandon on restart", abandon.to_string()));
    }
    if let Some(started) = task.started_at_ms {
        fields.push(("started at", format!("{started} ms")));
    }
    if let Some(ended) = task.ended_at_ms {
        fields.push(("ended at", format!("{ended} ms")));
    }
    fields.push(("input", sanitize_single_line(&task.input.to_string())));
    fields.push(("state", sanitize_single_line(&task.state.to_string())));
    if !task.memos.is_empty() {
        fields.push((
            "memos",
            sanitize_single_line(&serde_json::to_string(&task.memos).unwrap_or_default()),
        ));
    }
    fields
}

fn handle_tui_queue_mode_command(
    app: &mut App,
    queue: Option<&AgentQueueHandle>,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    mode: QueueInputMode,
    value: QueueMode,
) -> bool {
    if app.is_view_only() {
        app.status = format!(
            "View-only guest · {} mode changes are disabled",
            mode.label()
        );
        return true;
    }
    if let Some(queue) = queue {
        match mode {
            QueueInputMode::Steer => queue.set_steering_mode(value),
            QueueInputMode::FollowUp => queue.set_follow_up_mode(value),
        }
        let status = queue.status();
        app.steering_mode = status.steering_mode;
        app.follow_up_mode = status.follow_up_mode;
        app.queue_modes_initialized = true;
        app.status = format!(
            "{} mode: {} · queued messages use the updated boundary",
            mode.label(),
            queue_mode_label(value)
        );
        return true;
    }
    match setting_tx.send(SessionSettingRequest::QueueMode { mode, value }) {
        Ok(()) => {
            app.status = format!("{} mode: {}…", mode.label(), queue_mode_label(value));
        }
        Err(_) => {
            app.status = format!(
                "Session unavailable · {} mode change was not sent",
                mode.label()
            );
        }
    }
    true
}

fn discover_prompt_resources(
    tool_dir: &Path,
    agent_user_dir: &Path,
) -> (Arc<PromptTemplates>, Arc<SkillCatalog>) {
    let user_data_dir = agent_user_dir.parent();
    let user_prompt_dir = user_data_dir.map(|dir| dir.join("prompts"));
    let user_skill_dirs = user_data_dir
        .map(|dir| {
            let mut dirs = vec![dir.join("skills")];
            if let Some(parent) = dir.parent() {
                dirs.push(parent.join(".agents/skills"));
            }
            dirs
        })
        .unwrap_or_default();
    (
        Arc::new(PromptTemplates::discover(
            Some(tool_dir),
            user_prompt_dir.as_deref(),
            &[],
        )),
        Arc::new(SkillCatalog::discover(
            Some(tool_dir),
            &user_skill_dirs,
            &[],
        )),
    )
}

fn reload_block_reason(app: &App) -> Option<&'static str> {
    if app.manual_compaction_pending {
        Some("Reload is unavailable while compaction is active")
    } else if matches!(
        app.state,
        RunState::Running
            | RunState::AwaitingInteraction
            | RunState::Cancelling
            | RunState::Uncertain
            | RunState::Connecting
    ) {
        Some("Reload is unavailable while a run is active")
    } else if app.bash_running {
        Some("Reload is unavailable while a bash command is running")
    } else if app.has_pending_session_operation() {
        Some("Reload is unavailable while a session operation is pending")
    } else {
        None
    }
}

fn reload_warning_summary(warnings: &[String]) -> String {
    if warnings.is_empty() {
        String::new()
    } else {
        format!(" · {} warning(s): {}", warnings.len(), warnings.join("; "))
    }
}

fn handle_tui_reload_command(tab: &mut Tab, mode: &mut SessionMode, prompt: &str) -> bool {
    let trimmed = prompt.trim();
    let Some(argument) = trimmed.strip_prefix("/reload") else {
        return false;
    };
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return false;
    }
    if !argument.trim().is_empty() {
        tab.app.status = "Use /reload without arguments".to_owned();
        clear_submitted_command(&mut tab.app, prompt);
        return true;
    }
    // Refuse before touching any resource so a busy session never observes a
    // partial reload (for example keybindings without their matching theme).
    if let Some(reason) = reload_block_reason(&tab.app) {
        tab.app.status = reason.to_owned();
        clear_submitted_command(&mut tab.app, prompt);
        return true;
    }
    let reloaded_keymap = tab.app.keymap.reload();
    let mut warnings = reloaded_keymap.diagnostics().to_vec();
    let keymap_summary = if reloaded_keymap.diagnostics().is_empty() {
        "keybindings reloaded".to_owned()
    } else {
        format!(
            "keybindings reloaded with {} warning(s)",
            reloaded_keymap.diagnostics().len()
        )
    };
    let app = &mut tab.app;
    match mode {
        SessionMode::Local(local) => {
            let (templates, skills) =
                discover_prompt_resources(&local.settings.tool_dir, &local.settings.agent_user_dir);
            let template_count = templates.commands().count();
            let skill_count = skills.iter().count();
            let autocomplete_items =
                prompt_resource_autocomplete_items(templates.commands(), skills.iter());
            let autocomplete_count = autocomplete_items.len();
            app.prompt_resource_items = autocomplete_items;
            local.settings.prompt_templates = Arc::clone(&templates);
            local.settings.skills = Arc::clone(&skills);
            let theme_result = theme::reload_custom_themes();
            let session_updated = tab
                .setting_tx
                .send(SessionSettingRequest::ReloadResources { templates, skills })
                .is_ok();
            let theme_summary = match theme_result {
                Ok(reload) => {
                    warnings.extend(reload.warnings.iter().cloned());
                    if reload.fell_back_to_system {
                        format!(
                            "{} custom theme(s); selected theme unavailable, using system",
                            reload.loaded
                        )
                    } else {
                        format!("{} custom theme(s)", reload.loaded)
                    }
                }
                Err(error) => format!(
                    "theme reload failed: {}",
                    sanitize_terminal_text(&format!("{error:#}"))
                ),
            };
            let session_summary = if session_updated {
                if app.state == RunState::Editing {
                    "session catalogs refreshed"
                } else {
                    "session catalogs refresh after the current turn"
                }
            } else {
                "session unavailable; autocomplete refreshed only"
            };
            app.status = format!(
                "Reloaded {template_count} prompt template(s) · {skill_count} skill(s) · {autocomplete_count} autocomplete command(s) · {theme_summary} · {keymap_summary} · {session_summary} · settings and context/instruction files require a new session{}",
                reload_warning_summary(&warnings)
            );
        }
        SessionMode::Remote(_) => {
            match tab
                .setting_tx
                .send(SessionSettingRequest::PromptCommandsRefresh)
            {
                Ok(()) => {
                    app.status = format!(
                        "Refreshing remote slash commands… · {keymap_summary}{} · context/instruction files require a new session",
                        reload_warning_summary(&warnings)
                    );
                }
                Err(_) => {
                    app.status =
                        "Remote session unavailable · slash commands were not refreshed".to_owned();
                }
            }
        }
    }
    clear_submitted_command(app, prompt);
    true
}

fn parse_tui_session_name_command(prompt: &str) -> Option<SessionNameRequest> {
    let command = prompt.trim();
    let argument = command.strip_prefix("/name")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let name = argument.trim();
    let (name, normalized) = normalize_session_name(name);
    Some(SessionNameRequest {
        command: command.to_owned(),
        name: (!name.is_empty()).then_some(name),
        normalized,
    })
}

fn normalize_session_name(name: &str) -> (String, bool) {
    let mut normalized = String::with_capacity(name.len());
    let mut in_newline_run = false;
    for character in name.chars() {
        if matches!(character, '\r' | '\n') {
            if !in_newline_run {
                normalized.push(' ');
                in_newline_run = true;
            }
        } else {
            normalized.push(character);
            in_newline_run = false;
        }
    }
    let normalized = normalized.trim().to_owned();
    let changed = normalized != name;
    (normalized, changed)
}

fn handle_tui_session_info_command(
    app: &mut App,
    tab_id: usize,
    reader: Option<SessionReadHandle>,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
) -> bool {
    if prompt.trim() != "/session" {
        return false;
    }
    if app.session_info_pending {
        app.status = "Session information is already being loaded".to_owned();
        return true;
    }

    let request = SessionInfoRequest {
        session_name: app.session_name.clone(),
    };
    if let Some(reader) = reader {
        let event_tx = event_tx.clone();
        app.session_info_pending = true;
        app.status = "Reading session information…".to_owned();
        clear_submitted_command(app, prompt);
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || reader.load()).await;
            let event = match result {
                Ok(Ok(snapshot)) => UiEvent::SessionInfoFinished {
                    session_name: snapshot.session_name,
                    stats: Some(snapshot.stats),
                    error: None,
                    uncertain: false,
                },
                Ok(Err(error)) => UiEvent::SessionInfoFinished {
                    session_name: None,
                    stats: None,
                    error: Some(format!("{error:#}")),
                    uncertain: false,
                },
                Err(error) => UiEvent::SessionInfoFinished {
                    session_name: None,
                    stats: None,
                    error: Some(format!("session reader task failed: {error}")),
                    uncertain: false,
                },
            };
            let _ = event_tx.send((tab_id, event));
        });
    } else {
        match setting_tx.send(SessionSettingRequest::SessionInfo(request)) {
            Ok(()) => {
                app.session_info_pending = true;
                app.status = "Reading remote session information…".to_owned();
                clear_submitted_command(app, prompt);
            }
            Err(_) => {
                app.status =
                    "Session unavailable · session information request was not sent".to_owned();
            }
        }
    }
    true
}

fn handle_tui_session_name_command(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    prompt: &str,
) -> bool {
    let Some(request) = parse_tui_session_name_command(prompt) else {
        return false;
    };
    if request.name.is_some() && app.is_view_only() {
        app.status = "View-only guest · session name changes are disabled".to_owned();
        return true;
    }
    if app.has_pending_session_operation() {
        app.status =
            "Wait for the current session operation to finish before changing its name".to_owned();
        return true;
    }
    if app.state != RunState::Editing || app.current_interaction().is_some() {
        app.status =
            "Session names can be queried or changed after the current turn settles".to_owned();
        return true;
    }
    match setting_tx.send(SessionSettingRequest::Name(request.clone())) {
        Ok(()) => {
            app.session_name_pending = true;
            app.status = if request.name.is_some() {
                "Setting session name…".to_owned()
            } else {
                "Reading session name…".to_owned()
            };
        }
        Err(_) => {
            app.status = "Session unavailable · session name request was not sent".to_owned();
        }
    }
    true
}

#[derive(Debug, Eq, PartialEq)]
enum ModelCommand {
    Open,
    Set { provider: String, model_id: String },
}

fn parse_tui_model_command(prompt: &str) -> Option<std::result::Result<ModelCommand, String>> {
    let trimmed = prompt.trim();
    let argument = trimmed.strip_prefix("/model")?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let argument = argument.trim();
    let usage =
        "Use /model to choose a model, or /model <provider>/<model-id> to switch this tab's model";
    if argument.is_empty() {
        return Some(Ok(ModelCommand::Open));
    }
    if argument.eq_ignore_ascii_case("help") {
        return Some(Err(usage.to_owned()));
    }
    if argument.chars().any(char::is_whitespace) {
        return Some(Err(format!(
            "{usage}; provider and model ID cannot contain spaces"
        )));
    }
    let Some((provider, model_id)) = argument.split_once('/') else {
        return Some(Err(format!("{usage}; expected provider/model-id")));
    };
    if provider.is_empty() || model_id.is_empty() {
        return Some(Err(format!("{usage}; provider and model ID are required")));
    }
    Some(Ok(ModelCommand::Set {
        provider: provider.to_owned(),
        model_id: model_id.to_owned(),
    }))
}

fn filtered_model_picker_items<'a>(
    items: &'a [PromptAutocompleteItem],
    query: &str,
) -> Vec<&'a PromptAutocompleteItem> {
    let query = query.trim();
    let mut matches = items
        .iter()
        .filter_map(|item| {
            let searchable = if item.description.is_empty() {
                item.value.clone()
            } else {
                format!("{} {}", item.value, item.description)
            };
            autocomplete_fuzzy_score(&searchable, query)
                .map(|score| (score, item.value.to_lowercase(), item))
        })
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    matches.into_iter().map(|(_, _, item)| item).collect()
}

fn model_switch_blocker(app: &App) -> Option<String> {
    if app.is_view_only() {
        return Some("View-only guest · model changes are disabled".to_owned());
    }
    if app.has_pending_session_operation() {
        return Some(
            "Wait for the current session operation to finish before switching models".to_owned(),
        );
    }
    if app.state != RunState::Editing || app.current_interaction().is_some() {
        return Some(
            "Model changes are available after the current turn and interaction settle".to_owned(),
        );
    }
    None
}

fn open_model_picker(app: &mut App) {
    if app.access_panel.is_some() {
        app.status = "Close the access panel before choosing a model".to_owned();
        return;
    }
    if let Some(message) = model_switch_blocker(app) {
        app.status = message;
        return;
    }
    let items = app.model_autocomplete_items.clone();
    if items.is_empty() {
        app.status = "No models are available for this session".to_owned();
        return;
    }
    let selected = app
        .current_model_value
        .as_deref()
        .and_then(|current| items.iter().position(|item| item.value == current))
        .unwrap_or(0);
    app.model_picker = Some(ModelPicker {
        items,
        query: String::new(),
        selected,
    });
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status =
        "Select a model · type to filter · ↑/↓ select · Enter switch · Esc cancel".to_owned();
}

fn select_tui_model(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    value: &str,
) {
    let command = format!("/model {value}");
    handle_tui_model_command(app, setting_tx, &command);
}

fn handle_tui_model_command(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    prompt: &str,
) -> bool {
    let Some(parsed) = parse_tui_model_command(prompt) else {
        return false;
    };
    let (provider, model_id) = match parsed {
        Ok(ModelCommand::Open) => {
            open_model_picker(app);
            clear_submitted_command(app, prompt);
            return true;
        }
        Ok(ModelCommand::Set { provider, model_id }) => (provider, model_id),
        Err(message) => {
            app.status = message;
            return true;
        }
    };
    if let Some(message) = model_switch_blocker(app) {
        app.status = message;
        return true;
    }

    let command = prompt.trim().to_owned();
    match setting_tx.send(SessionSettingRequest::Model(ModelSwitchRequest {
        command,
        provider: provider.clone(),
        model_id: model_id.clone(),
    })) {
        Ok(()) => {
            app.model_switch_pending = true;
            app.status = format!("Switching model to {provider}/{model_id}…");
        }
        Err(_) => {
            app.status = "Session unavailable · model switch was not sent".to_owned();
        }
    }
    true
}

enum ThinkingCommand {
    Show,
    Set(ThinkingSelection),
}

fn parse_tui_thinking_command(
    prompt: &str,
) -> Option<std::result::Result<ThinkingCommand, String>> {
    let trimmed = prompt.trim();
    let argument = trimmed
        .strip_prefix("/thinking")
        .or_else(|| trimmed.strip_prefix("/think"))?;
    if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let argument = argument.trim();
    if argument.is_empty() {
        return Some(Ok(ThinkingCommand::Show));
    }
    let usage = "Use /thinking <off|minimal|low|medium|high|xhigh|max> to set reasoning effort";
    if argument.chars().any(char::is_whitespace) {
        return Some(Err(format!("{usage}; provide exactly one level")));
    }
    let selection = match argument.to_ascii_lowercase().as_str() {
        "off" => ThinkingSelection::Off,
        "minimal" => ThinkingSelection::Level(ThinkingLevel::Minimal),
        "low" => ThinkingSelection::Level(ThinkingLevel::Low),
        "medium" => ThinkingSelection::Level(ThinkingLevel::Medium),
        "high" => ThinkingSelection::Level(ThinkingLevel::High),
        "xhigh" => ThinkingSelection::Level(ThinkingLevel::Xhigh),
        "max" => ThinkingSelection::Level(ThinkingLevel::Max),
        _ => return Some(Err(format!("{usage}; unknown level {argument:?}"))),
    };
    Some(Ok(ThinkingCommand::Set(selection)))
}

fn thinking_selection_label(selection: ThinkingSelection) -> &'static str {
    match selection {
        ThinkingSelection::Unspecified => "provider default",
        ThinkingSelection::Off => "off",
        ThinkingSelection::Level(ThinkingLevel::Minimal) => "minimal",
        ThinkingSelection::Level(ThinkingLevel::Low) => "low",
        ThinkingSelection::Level(ThinkingLevel::Medium) => "medium",
        ThinkingSelection::Level(ThinkingLevel::High) => "high",
        ThinkingSelection::Level(ThinkingLevel::Xhigh) => "xhigh",
        ThinkingSelection::Level(ThinkingLevel::Max) => "max",
    }
}

fn parse_thinking_level_name(level: &str) -> Option<ThinkingSelection> {
    match level {
        "off" => Some(ThinkingSelection::Off),
        "minimal" => Some(ThinkingSelection::Level(ThinkingLevel::Minimal)),
        "low" => Some(ThinkingSelection::Level(ThinkingLevel::Low)),
        "medium" => Some(ThinkingSelection::Level(ThinkingLevel::Medium)),
        "high" => Some(ThinkingSelection::Level(ThinkingLevel::High)),
        "xhigh" => Some(ThinkingSelection::Level(ThinkingLevel::Xhigh)),
        "max" => Some(ThinkingSelection::Level(ThinkingLevel::Max)),
        _ => None,
    }
}

fn thinking_theme_token(selection: ThinkingSelection) -> &'static str {
    match selection {
        ThinkingSelection::Unspecified | ThinkingSelection::Off => "thinkingOff",
        ThinkingSelection::Level(ThinkingLevel::Minimal) => "thinkingMinimal",
        ThinkingSelection::Level(ThinkingLevel::Low) => "thinkingLow",
        ThinkingSelection::Level(ThinkingLevel::Medium) => "thinkingMedium",
        ThinkingSelection::Level(ThinkingLevel::High) => "thinkingHigh",
        ThinkingSelection::Level(ThinkingLevel::Xhigh) => "thinkingXhigh",
        ThinkingSelection::Level(ThinkingLevel::Max) => "thinkingMax",
    }
}

fn rpc_thinking_selection(level: Option<RpcThinkingLevel>) -> ThinkingSelection {
    match level {
        None => ThinkingSelection::Unspecified,
        Some(RpcThinkingLevel::Off) => ThinkingSelection::Off,
        Some(RpcThinkingLevel::Minimal) => ThinkingSelection::Level(ThinkingLevel::Minimal),
        Some(RpcThinkingLevel::Low) => ThinkingSelection::Level(ThinkingLevel::Low),
        Some(RpcThinkingLevel::Medium) => ThinkingSelection::Level(ThinkingLevel::Medium),
        Some(RpcThinkingLevel::High) => ThinkingSelection::Level(ThinkingLevel::High),
        Some(RpcThinkingLevel::Xhigh) => ThinkingSelection::Level(ThinkingLevel::Xhigh),
        Some(RpcThinkingLevel::Max) => ThinkingSelection::Level(ThinkingLevel::Max),
    }
}

fn rpc_thinking_level(selection: ThinkingSelection) -> Option<RpcThinkingLevel> {
    match selection {
        ThinkingSelection::Unspecified => None,
        ThinkingSelection::Off => Some(RpcThinkingLevel::Off),
        ThinkingSelection::Level(ThinkingLevel::Minimal) => Some(RpcThinkingLevel::Minimal),
        ThinkingSelection::Level(ThinkingLevel::Low) => Some(RpcThinkingLevel::Low),
        ThinkingSelection::Level(ThinkingLevel::Medium) => Some(RpcThinkingLevel::Medium),
        ThinkingSelection::Level(ThinkingLevel::High) => Some(RpcThinkingLevel::High),
        ThinkingSelection::Level(ThinkingLevel::Xhigh) => Some(RpcThinkingLevel::Xhigh),
        ThinkingSelection::Level(ThinkingLevel::Max) => Some(RpcThinkingLevel::Max),
    }
}

fn open_thinking_picker(app: &mut App) {
    let items = if app.thinking_autocomplete_items.is_empty() {
        prompt_model_thinking_items(false, None)
    } else {
        app.thinking_autocomplete_items.clone()
    };
    let current = match app.thinking_selection {
        ThinkingSelection::Unspecified => None,
        selection => Some(thinking_selection_label(selection)),
    };
    let selected = current
        .and_then(|current| items.iter().position(|item| item.value == current))
        .unwrap_or(0);
    app.thinking_picker = Some(ThinkingPicker { items, selected });
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status = format!(
        "Thinking level · current: {} · ↑/↓ select · Enter apply · Esc cancel",
        thinking_selection_label(app.thinking_selection)
    );
}

fn close_thinking_picker(app: &mut App) {
    app.thinking_picker = None;
    app.status = format!(
        "Thinking level: {} · Enter opens the level selector",
        thinking_selection_label(app.thinking_selection)
    );
}

fn request_thinking_selection(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    selection: ThinkingSelection,
    command: &str,
) -> bool {
    if app.is_view_only() {
        app.status = "View-only guest · thinking level changes are disabled".to_owned();
        return false;
    }
    if app.has_pending_session_operation() {
        app.status =
            "Wait for the current session operation to finish before changing it".to_owned();
        return false;
    }
    if app.state != RunState::Editing || app.current_interaction().is_some() {
        app.status =
            "Thinking level changes are available after the current turn and interaction settle"
                .to_owned();
        return false;
    }
    match setting_tx.send(SessionSettingRequest::Thinking(ThinkingLevelRequest {
        command: command.to_owned(),
        selection,
    })) {
        Ok(()) => {
            app.thinking_switch_pending = true;
            app.status = format!(
                "Setting thinking level to {}…",
                thinking_selection_label(selection)
            );
            true
        }
        Err(_) => {
            app.status = "Session unavailable · thinking level change was not sent".to_owned();
            false
        }
    }
}

fn thinking_save_status(app: &App) -> String {
    format!(
        "Thinking level is {} for this session. Saving it as the defaultThinkingLevel setting is not supported: the TUI has no settings-file writer. Add defaultThinkingLevel to ~/.vanora/settings.json manually.",
        thinking_selection_label(app.thinking_selection)
    )
}

fn default_status_hint(keymap: &keymap::Keymap) -> String {
    let keys = |action| keymap.display_keys(action);
    format!(
        "Enter to send · Ctrl+C clear · Ctrl+D exit · {} thinking · {} model · {} back · {} models · {} paste · {} thinking blocks · {} follow-up · {} restore · /settings · /scoped-models · /durable · /name · /login · /model · /thinking · /theme · /todos · /tree · /reload · /compact · /auto-compact · /auto-retry · /image · {} tool details · {} goal/TODO · {} new · {} switch · {} close · Ctrl+W delete word",
        keys(keymap::THINKING_CYCLE),
        keys(keymap::MODEL_CYCLE_FORWARD),
        keys(keymap::MODEL_CYCLE_BACKWARD),
        keys(keymap::MODEL_SELECT),
        keys(keymap::CLIPBOARD_PASTE_IMAGE),
        keys(keymap::THINKING_TOGGLE),
        keys(keymap::MESSAGE_FOLLOW_UP),
        keys(keymap::MESSAGE_DEQUEUE),
        keys(keymap::TOOLS_EXPAND),
        keys(keymap::PROGRESS_TOGGLE),
        keys(keymap::TAB_NEW),
        keys(keymap::TAB_NEXT),
        keys(keymap::TAB_CLOSE),
    )
}

fn handle_tui_thinking_command(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    prompt: &str,
) -> bool {
    let Some(parsed) = parse_tui_thinking_command(prompt) else {
        return false;
    };
    let raw_command = prompt.trim().to_owned();
    let selection = match parsed {
        Ok(ThinkingCommand::Show) => {
            open_thinking_picker(app);
            if app.prompt_matches(&raw_command) {
                app.clear_prompt_text();
                app.cursor = 0;
                app.exit_prompt_history_browsing();
                app.reset_prompt_undo_after_submit();
            }
            return true;
        }
        Ok(ThinkingCommand::Set(selection)) => selection,
        Err(message) => {
            app.status = message;
            return true;
        }
    };
    request_thinking_selection(app, setting_tx, selection, prompt.trim());
    true
}

fn cycle_tui_model(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    direction: ModelCycleDirection,
) {
    if app.is_view_only() {
        app.status = "View-only guest · model changes are disabled".to_owned();
        return;
    }
    if app.has_pending_session_operation() {
        app.status =
            "Wait for the current session operation to finish before cycling models".to_owned();
        return;
    }
    if app.state != RunState::Editing || app.current_interaction().is_some() {
        app.status =
            "Model cycling is available after the current turn and interaction settle".to_owned();
        return;
    }
    match setting_tx.send(SessionSettingRequest::CycleModel(direction)) {
        Ok(()) => {
            app.model_switch_pending = true;
            app.status = match direction {
                ModelCycleDirection::Forward => "Cycling model…".to_owned(),
                ModelCycleDirection::Backward => "Cycling model backward…".to_owned(),
            };
        }
        Err(_) => {
            app.status = "Session unavailable · model cycle was not sent".to_owned();
        }
    }
}

fn cycle_tui_thinking_level(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
) {
    if app.is_view_only() {
        app.status = "View-only guest · thinking level changes are disabled".to_owned();
        return;
    }
    if app.has_pending_session_operation() {
        app.status =
            "Wait for the current session operation to finish before cycling thinking levels"
                .to_owned();
        return;
    }
    if app.state != RunState::Editing || app.current_interaction().is_some() {
        app.status =
            "Thinking level changes are available after the current turn and interaction settle"
                .to_owned();
        return;
    }
    match setting_tx.send(SessionSettingRequest::CycleThinkingLevel) {
        Ok(()) => {
            app.thinking_switch_pending = true;
            app.status = "Cycling thinking level…".to_owned();
        }
        Err(_) => {
            app.status = "Session unavailable · thinking level cycle was not sent".to_owned();
        }
    }
}

enum AgentSettingCommand {
    Show(AutoAgentSetting),
    Set(AutoAgentSetting, bool),
}

fn parse_tui_agent_setting_command(
    prompt: &str,
) -> Option<std::result::Result<AgentSettingCommand, String>> {
    let trimmed = prompt.trim();
    let (argument, setting) = [
        ("/auto-compact", AutoAgentSetting::Compaction),
        ("/auto-retry", AutoAgentSetting::Retry),
    ]
    .into_iter()
    .find_map(|(prefix, setting)| {
        let argument = trimmed.strip_prefix(prefix)?;
        if !argument.is_empty() && !argument.chars().next().is_some_and(char::is_whitespace) {
            return None;
        }
        Some((argument.trim(), setting))
    })?;
    if argument.is_empty() {
        return Some(Ok(AgentSettingCommand::Show(setting)));
    }
    if argument.chars().any(char::is_whitespace) {
        return Some(Err(
            "Use /auto-compact [on|off] or /auto-retry [on|off]".to_string()
        ));
    }
    let enabled = match argument.to_ascii_lowercase().as_str() {
        "on" => true,
        "off" => false,
        _ => {
            return Some(Err(
                "Use /auto-compact [on|off] or /auto-retry [on|off]".to_string()
            ));
        }
    };
    Some(Ok(AgentSettingCommand::Set(setting, enabled)))
}

fn handle_tui_agent_setting_command(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    prompt: &str,
    sync_id: u64,
) -> bool {
    let Some(parsed) = parse_tui_agent_setting_command(prompt) else {
        return false;
    };
    let raw_command = prompt.trim().to_owned();
    let (setting, enabled) = match parsed {
        Ok(AgentSettingCommand::Show(setting)) => {
            let enabled = match setting {
                AutoAgentSetting::Compaction => app.auto_compaction_enabled,
                AutoAgentSetting::Retry => app.auto_retry_enabled,
            };
            app.status = format!(
                "{}: {} · use /{} on|off to change",
                setting.label(),
                if enabled { "on" } else { "off" },
                match setting {
                    AutoAgentSetting::Compaction => "auto-compact",
                    AutoAgentSetting::Retry => "auto-retry",
                }
            );
            if app.prompt_matches(&raw_command) {
                app.clear_prompt_text();
                app.cursor = 0;
                app.exit_prompt_history_browsing();
                app.reset_prompt_undo_after_submit();
            }
            return true;
        }
        Ok(AgentSettingCommand::Set(setting, enabled)) => (setting, enabled),
        Err(message) => {
            app.status = message;
            return true;
        }
    };
    if app.is_view_only() {
        app.status = format!("View-only guest · {} changes are disabled", setting.label());
        return true;
    }
    if app.has_pending_session_operation() {
        app.status =
            "Wait for the current session operation to finish before changing it".to_owned();
        return true;
    }
    if let Some(pending) = app.shared_agent_setting_pending {
        app.status = format!(
            "Wait for {} to settle in Tab {} before changing shared settings",
            pending.setting.label(),
            pending.owner_tab_id
        );
        return true;
    }
    if app.state != RunState::Editing || app.current_interaction().is_some() {
        app.status = "Session settings are available after the current turn and interaction settle"
            .to_owned();
        return true;
    }
    match setting_tx.send(SessionSettingRequest::Agent(AgentSettingRequest {
        command: raw_command,
        sync_id,
        setting,
        enabled,
    })) {
        Ok(()) => {
            app.agent_setting_pending = Some(setting);
            app.agent_setting_sync_id = Some(sync_id);
            app.status = format!(
                "Setting {} to {}…",
                setting.label(),
                if enabled { "on" } else { "off" }
            );
        }
        Err(_) => {
            app.status = "Session unavailable · setting change was not sent".to_owned();
        }
    }
    true
}

fn parse_tui_manual_compaction_command(prompt: &str) -> Option<ManualCompactionRequest> {
    let command = prompt.trim();
    let rest = command.strip_prefix("/compact")?;
    if !rest.is_empty() && !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let instructions = rest.trim();
    Some(ManualCompactionRequest {
        command: command.to_owned(),
        custom_instructions: (!instructions.is_empty()).then(|| instructions.to_owned()),
    })
}

fn handle_tui_manual_compaction_command(
    app: &mut App,
    setting_tx: &mpsc::UnboundedSender<SessionSettingRequest>,
    prompt: &str,
) -> bool {
    let Some(request) = parse_tui_manual_compaction_command(prompt) else {
        return false;
    };
    if app.is_view_only() {
        app.status = "View-only guest · manual compaction is disabled".to_owned();
        return true;
    }
    if app.has_pending_session_operation() {
        app.status =
            "Wait for the current session operation to finish before compacting".to_owned();
        return true;
    }
    if app.state != RunState::Editing || app.current_interaction().is_some() {
        app.status = "Manual compaction is available after the current turn settles".to_owned();
        return true;
    }
    match setting_tx.send(SessionSettingRequest::Compact(request)) {
        Ok(()) => {
            app.manual_compaction_pending = true;
            app.status = "Compacting context… · Esc or Ctrl+C to interrupt".to_owned();
        }
        Err(_) => {
            app.status = "Session unavailable · manual compaction was not sent".to_owned();
        }
    }
    true
}

fn parse_tui_queue_input_command(
    prompt: &str,
) -> Option<std::result::Result<(QueueInputMode, String), String>> {
    let command = prompt.trim();
    let (rest, mode) = [
        ("/follow-up", QueueInputMode::FollowUp),
        ("/followup", QueueInputMode::FollowUp),
        ("/steer", QueueInputMode::Steer),
    ]
    .into_iter()
    .find_map(|(prefix, mode)| {
        let rest = command.strip_prefix(prefix)?;
        if !rest.is_empty() && !rest.chars().next().is_some_and(char::is_whitespace) {
            return None;
        }
        Some((rest.trim(), mode))
    })?;
    if rest.is_empty() {
        return Some(Err(format!(
            "Use {} <message> while the agent is running",
            mode.command()
        )));
    }
    Some(Ok((mode, rest.to_owned())))
}

fn handle_tui_queue_input_command(
    app: &mut App,
    queue_tx: &mpsc::UnboundedSender<QueuedInputRequest>,
    prompt: &str,
    remote: bool,
) -> bool {
    if app.state != RunState::Running {
        return false;
    }
    if app.pending_queue_input.is_some() {
        app.status = "Wait for the current queue request to be acknowledged".to_owned();
        return true;
    }
    let command = prompt.trim().to_owned();
    let (mode, message) = match parse_tui_queue_input_command(&command) {
        Some(Ok(parsed)) => parsed,
        Some(Err(message)) => {
            app.status = message;
            return true;
        }
        None => {
            app.status = "While running, use /steer <message> or /follow-up <message>".to_owned();
            return true;
        }
    };
    send_tui_queued_input(app, queue_tx, remote, mode, message, command)
}

fn send_tui_queued_input(
    app: &mut App,
    queue_tx: &mpsc::UnboundedSender<QueuedInputRequest>,
    remote: bool,
    mode: QueueInputMode,
    message: String,
    command: String,
) -> bool {
    if remote {
        if message.len() > MAX_WEBSOCKET_MESSAGE_BYTES {
            app.status = format!(
                "Remote queued input exceeds the {} MiB WebSocket request limit; shorten it or remove attachments.",
                MAX_WEBSOCKET_MESSAGE_BYTES / (1024 * 1024)
            );
            return true;
        }
        let id = Some("x".repeat(MAX_TUI_RPC_CORRELATION_ID_BYTES));
        let images = rpc_image_values(&app.pending_images);
        let command = match mode {
            QueueInputMode::Steer => RpcCommand::Steer {
                id,
                message: message.clone(),
                images,
            },
            QueueInputMode::FollowUp => RpcCommand::FollowUp {
                id,
                message: message.clone(),
                images,
            },
        };
        if let Some(error) = remote_record_size_error(&RpcInputRecord::Command(command)) {
            app.status = error;
            return true;
        }
    }
    let request = QueuedInputRequest {
        mode,
        command: command.clone(),
        message,
        images: app.pending_images.clone(),
        image_source_bytes: app.pending_image_source_bytes,
    };
    match queue_tx.send(request.clone()) {
        Ok(()) => {
            app.pending_queue_input = Some(request);
            app.add_prompt_history(&command);
            app.clear_prompt_text();
            app.cursor = 0;
            app.pending_images.clear();
            app.pending_image_source_bytes = 0;
            app.exit_prompt_history_browsing();
            app.reset_prompt_undo_after_submit();
            app.status = format!("Queueing {} input…", mode.label());
        }
        Err(_) => {
            app.status = "Session unavailable · queued input was not sent".to_owned();
        }
    }
    true
}

fn queue_follow_up_prompt(
    app: &mut App,
    queue_tx: &mpsc::UnboundedSender<QueuedInputRequest>,
    remote: bool,
) -> bool {
    if app.state != RunState::Running {
        return false;
    }
    if app.pending_queue_input.is_some() {
        app.status = "Wait for the current queue request to be acknowledged".to_owned();
        return true;
    }
    let message = app.expanded_prompt().trim().to_owned();
    if message.is_empty() {
        app.status = "Type a follow-up message before queueing".to_owned();
        return true;
    }
    send_tui_queued_input(
        app,
        queue_tx,
        remote,
        QueueInputMode::FollowUp,
        message.clone(),
        message,
    )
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

fn collapsed_todo_list_preview(output: &str) -> Option<(Vec<&str>, usize)> {
    const MAX_VISIBLE_ITEMS: usize = 5;

    let mut output_lines = output.lines();
    let heading = output_lines.next()?;
    if heading == "No TODO items." {
        return Some((vec![heading], 0));
    }
    if !heading.starts_with("TODOs (") || !heading.ends_with(" completed):") {
        return None;
    }

    let mut preview = vec![heading];
    let mut visible_items = 0;
    let mut omitted_items = 0;
    let mut include_details = false;
    for line in output_lines {
        if line.starts_with("- [") {
            if visible_items < MAX_VISIBLE_ITEMS {
                visible_items += 1;
                preview.push(line);
                include_details = true;
            } else {
                omitted_items += 1;
                include_details = false;
            }
        } else if include_details {
            preview.push(line);
        }
    }
    Some((preview, omitted_items))
}

fn collapsed_bash_preview(
    output: &str,
    width: usize,
    tool_details_key: &str,
) -> (Vec<String>, Option<String>) {
    const MAX_VISUAL_LINES: usize = 5;

    if output.is_empty() {
        return (Vec::new(), None);
    }
    let sanitized = output
        .lines()
        .map(sanitize_terminal_text)
        .collect::<Vec<_>>()
        .join("\n");
    let visual_lines = wrap_text(&sanitized, width);
    let omitted_lines = visual_lines.len().saturating_sub(MAX_VISUAL_LINES);
    let preview = visual_lines
        .into_iter()
        .skip(omitted_lines)
        .collect::<Vec<_>>();
    let notice = (omitted_lines > 0)
        .then(|| format!("… {omitted_lines} earlier lines · {tool_details_key} to expand"));
    (preview, notice)
}

fn collapsed_search_preview(
    output: &str,
    max_lines: usize,
    tool_details_key: &str,
) -> (Vec<String>, Option<String>) {
    if output.is_empty() {
        return (Vec::new(), None);
    }
    let output_lines = output.lines().collect::<Vec<_>>();
    let preview = output_lines
        .iter()
        .take(max_lines)
        .map(|line| sanitize_terminal_text(line))
        .collect::<Vec<_>>();
    let omitted_lines = output_lines.len().saturating_sub(max_lines);
    let notice = (omitted_lines > 0)
        .then(|| format!("… {omitted_lines} more lines · {tool_details_key} to expand"));
    (preview, notice)
}

fn collapsed_write_preview(
    detail: &ToolCallDetails,
    tool_details_key: &str,
) -> (Vec<String>, Option<String>) {
    let Some(content) = detail.input.get("content").and_then(Value::as_str) else {
        return (Vec::new(), None);
    };
    if content.is_empty() {
        return (Vec::new(), None);
    }
    let mut lines = content.lines().collect::<Vec<_>>();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let total_lines = lines.len();
    let preview = lines
        .iter()
        .take(10)
        .map(|line| sanitize_terminal_text(line))
        .collect::<Vec<_>>();
    let remaining = total_lines.saturating_sub(preview.len());
    let notice = (remaining > 0).then(|| {
        format!("… {remaining} more lines, {total_lines} total · {tool_details_key} to expand")
    });
    (preview, notice)
}

fn collapsed_read_preview(
    output: &str,
    is_error: bool,
    tool_details_key: &str,
) -> (Vec<String>, Option<String>) {
    const MAX_ERROR_LINES: usize = 10;

    if !is_error || output.is_empty() {
        return (Vec::new(), None);
    }
    let output_lines = output.lines().collect::<Vec<_>>();
    let preview = output_lines
        .iter()
        .take(MAX_ERROR_LINES)
        .map(|line| sanitize_terminal_text(line))
        .collect::<Vec<_>>();
    let omitted_lines = output_lines.len().saturating_sub(MAX_ERROR_LINES);
    let notice = (omitted_lines > 0)
        .then(|| format!("… {omitted_lines} more lines · {tool_details_key} to expand"));
    (preview, notice)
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

fn render_tool_call_details(
    detail: &ToolCallDetails,
    show_details: bool,
    focused: bool,
    width: usize,
    workspace_root: Option<&Path>,
    tool_details_key: &str,
) -> String {
    let (status, status_color, background) = match (detail.finished, detail.is_error) {
        (false, _) => ("running", "warning", "toolPendingBg"),
        (true, true) => ("failed", "error", "toolErrorBg"),
        (true, false) => ("completed", "success", "toolSuccessBg"),
    };
    let duration = detail
        .duration_ms
        .map(|duration| format!(" · {duration} ms"))
        .unwrap_or_default();
    if !show_details {
        let output_preview = detail.output.as_deref().unwrap_or_default();
        let output_lines = output_preview.lines().collect::<Vec<_>>();
        let remaining_lines = output_lines.len().saturating_sub(3);
        let generic_preview_lines = output_lines
            .iter()
            .take(3)
            .map(|line| (*line).to_owned())
            .collect::<Vec<_>>();
        let is_todo_list = detail.name == "todo"
            && detail.input.get("action").and_then(Value::as_str) == Some("list");
        let (preview_start_notice, preview_lines, more_notice) = if is_todo_list {
            if let Some((preview, omitted_items)) = collapsed_todo_list_preview(output_preview) {
                let more_notice =
                    (omitted_items > 0).then(|| format!("… {omitted_items} more TODO item(s)"));
                (
                    None,
                    preview.into_iter().map(str::to_owned).collect(),
                    more_notice,
                )
            } else {
                let more_notice =
                    (remaining_lines > 0).then(|| format!("+{remaining_lines} more lines"));
                (None, generic_preview_lines, more_notice)
            }
        } else if detail.name == "bash" {
            let (preview, omitted_notice) =
                collapsed_bash_preview(output_preview, width, tool_details_key);
            (omitted_notice, preview, None)
        } else if detail.name == "read" {
            let (preview, omitted_notice) =
                collapsed_read_preview(output_preview, detail.is_error, tool_details_key);
            (None, preview, omitted_notice)
        } else if detail.name == "find" {
            let (preview, omitted_notice) =
                collapsed_search_preview(output_preview, 20, tool_details_key);
            (None, preview, omitted_notice)
        } else if detail.name == "grep" {
            let (preview, omitted_notice) =
                collapsed_search_preview(output_preview, 15, tool_details_key);
            (None, preview, omitted_notice)
        } else if detail.name == "ls" {
            let (preview, omitted_notice) =
                collapsed_search_preview(output_preview, 20, tool_details_key);
            (None, preview, omitted_notice)
        } else if detail.name == "write" {
            let (preview, omitted_notice) = collapsed_write_preview(detail, tool_details_key);
            (None, preview, omitted_notice)
        } else {
            let more_notice =
                (remaining_lines > 0).then(|| format!("+{remaining_lines} more lines"));
            (None, generic_preview_lines, more_notice)
        };
        let title = format!(
            "{}{}",
            if focused { "› " } else { "  " },
            tool_call_summary(detail, workspace_root)
        );
        let mut collapsed = format!(
            "{}{}",
            theme::styled(Some("toolTitle"), Some(background), &title),
            theme::styled(
                Some(status_color),
                Some(background),
                &format!(" · {status}{duration} · + Show details")
            )
        );
        if let Some(preview_start_notice) = preview_start_notice {
            collapsed.push('\n');
            collapsed.push_str(&theme::foreground("muted", &preview_start_notice));
        }
        if !preview_lines.is_empty() {
            collapsed.push('\n');
            collapsed.push_str(
                &preview_lines
                    .iter()
                    .map(|line| {
                        theme::styled(
                            Some(if detail.is_error {
                                "error"
                            } else {
                                "toolOutput"
                            }),
                            Some(background),
                            &sanitize_terminal_text(line),
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            if let Some(more_notice) = more_notice {
                collapsed.push_str(&format!("\n{}", theme::foreground("muted", &more_notice)));
            }
        }
        if detail.name == "write"
            && detail.is_error
            && let Some(output) = detail.output.as_deref().filter(|output| !output.is_empty())
        {
            let (preview, notice) = collapsed_search_preview(output, 10, tool_details_key);
            if !preview.is_empty() {
                collapsed.push('\n');
                collapsed.push_str(
                    &preview
                        .iter()
                        .map(|line| theme::foreground("error", line))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            if let Some(notice) = notice {
                collapsed.push_str(&format!("\n{}", theme::foreground("muted", &notice)));
            }
        }
        if detail.output_truncated {
            collapsed.push_str(&format!(
                "\n{}",
                theme::foreground("muted", "… earlier live output omitted")
            ));
        }
        if let Some(preview_details) = detail.preview_details.as_ref() {
            for line in render_tool_result_details(preview_details) {
                collapsed.push('\n');
                collapsed.push_str(&line);
            }
        }
        return collapsed;
    }

    let input = serde_json::to_string_pretty(&detail.input).unwrap_or_else(|_| "{}".to_owned());
    let title = format!(
        "{}{}",
        if focused { "› " } else { "  " },
        sanitize_single_line(&detail.name)
    );
    let mut expanded = format!(
        "{}{}\n{}\n{}\n",
        theme::styled(Some("toolTitle"), Some(background), &title),
        theme::styled(
            Some(status_color),
            Some(background),
            &format!(" · {status}{duration} · − Hide details")
        ),
        theme::styled(Some("muted"), Some(background), "Input:"),
        theme::styled(
            Some("toolOutput"),
            Some(background),
            &sanitize_terminal_text(&input)
        )
    );
    if let Some(output) = detail.output.as_deref() {
        let label = if detail.is_error {
            "tool error"
        } else {
            "tool result"
        };
        let label_color = if detail.is_error { "error" } else { "success" };
        expanded.push_str(&format!(
            "{}\n{}\n",
            theme::styled(
                Some(label_color),
                Some(background),
                &format!(
                    "[{label}: {}{duration}]",
                    sanitize_single_line(&detail.name)
                )
            ),
            theme::styled(
                Some(if detail.is_error {
                    "error"
                } else {
                    "toolOutput"
                }),
                Some(background),
                &sanitize_terminal_text(output)
            )
        ));
    }
    if let Some(result_details) = detail.result_details.as_ref() {
        for line in render_tool_result_details(result_details) {
            expanded.push_str(&line);
            expanded.push('\n');
        }
    }
    if let Some(preview_details) = detail.preview_details.as_ref() {
        for line in render_tool_result_details(preview_details) {
            expanded.push_str(&line);
            expanded.push('\n');
        }
    }
    if detail.output_truncated {
        expanded.push_str(&theme::foreground(
            "muted",
            "[Earlier live output omitted from this preview.]",
        ));
        expanded.push('\n');
    }
    for image_preview in &detail.image_previews {
        expanded.push_str(image_preview);
        if !image_preview.ends_with('\n') {
            expanded.push('\n');
        }
    }
    expanded
}

fn render_tool_result_details(details: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(calls) = details.get("calls").and_then(Value::as_array) {
        let start = calls.len().saturating_sub(8);
        if start > 0 {
            lines.push(theme::foreground(
                "muted",
                &format!("… {start} earlier call(s)"),
            ));
        }
        let mut total_cost = 0.0;
        let mut priced_calls = 0usize;
        for call in calls.iter().skip(start) {
            let status = call
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("running");
            let (icon, color) = match status {
                "ok" => ("✓", "success"),
                "error" => ("✗", "error"),
                "cancelled" => ("⊘", "muted"),
                _ => ("…", "warning"),
            };
            let name = call.get("name").and_then(Value::as_str).unwrap_or("?");
            let args = call.get("args").and_then(Value::as_str).unwrap_or("");
            let duration = call
                .get("durationMs")
                .and_then(Value::as_u64)
                .map(|ms| format!(" · {ms} ms"))
                .unwrap_or_default();
            let cost = call.get("cost").and_then(Value::as_f64);
            if let Some(cost) = cost {
                total_cost += cost;
                priced_calls += 1;
            }
            let mut line = format!(
                "{} {}{}{}",
                theme::foreground(color, icon),
                theme::foreground("toolTitle", name),
                if args.is_empty() {
                    String::new()
                } else {
                    format!(
                        " {}",
                        theme::foreground("muted", &sanitize_single_line(args))
                    )
                },
                duration,
            );
            if let Some(cost) = cost {
                line.push_str(&theme::foreground("dim", &format!(" · ${cost:.4}")));
            }
            lines.push(line);
            if let Some(error) = call.get("error").and_then(Value::as_str) {
                for line in error.lines() {
                    lines.push(format!(
                        "    {}",
                        theme::foreground("error", &sanitize_terminal_text(line))
                    ));
                }
            }
        }
        if priced_calls > 1 {
            lines.push(theme::foreground(
                "muted",
                &format!("Model calls: ${total_cost:.4}"),
            ));
        }
    }
    if let Some(path) = details.get("fullOutputPath").and_then(Value::as_str) {
        lines.push(theme::foreground(
            "muted",
            &format!("[Full output: {}]", sanitize_single_line(path)),
        ));
    }
    if let Some(truncation) = details.get("truncation")
        && truncation
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        let omitted_bytes = truncation
            .get("omittedBytes")
            .and_then(Value::as_u64)
            .map(|bytes| format!(" · {bytes} bytes omitted"))
            .unwrap_or_default();
        let omitted_lines = truncation
            .get("omittedLines")
            .and_then(Value::as_u64)
            .filter(|count| *count > 0)
            .map(|count| format!(" · {count} lines omitted"))
            .unwrap_or_default();
        lines.push(format!("[Output truncated{omitted_bytes}{omitted_lines}]"));
        if let Some(full_output) = truncation.get("fullOutput") {
            if full_output
                .get("available")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                if let Some(path) = full_output.get("path").and_then(Value::as_str) {
                    lines.push(format!("[Full output: {}]", sanitize_single_line(path)));
                }
            } else if let Some(reason) = full_output.get("reason").and_then(Value::as_str) {
                lines.push(format!(
                    "[Full output unavailable: {}]",
                    sanitize_single_line(reason)
                ));
            }
        }
    }

    if let Some(edit_diff) = details.get("editDiff") {
        let path = edit_diff.get("path").and_then(Value::as_str).unwrap_or("?");
        let replacements = edit_diff
            .get("replacementCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let added = edit_diff
            .get("addedLines")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let removed = edit_diff
            .get("removedLines")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        lines.push(format!(
            "{}{}{}{}{}",
            theme::foreground(
                "muted",
                &format!(
                    "[Edit: {} · {replacements} replacement(s) · ",
                    sanitize_single_line(path)
                )
            ),
            theme::foreground("toolDiffAdded", &format!("+{added}")),
            theme::foreground("muted", "/"),
            theme::foreground("toolDiffRemoved", &format!("−{removed}")),
            theme::foreground("muted", " lines]")
        ));
        if let Some(diff) = edit_diff
            .get("diff")
            .or_else(|| details.get("diff"))
            .and_then(Value::as_str)
        {
            for line in diff.lines() {
                let sanitized = sanitize_terminal_text(line);
                let color = match line.as_bytes().first() {
                    Some(b'+') => "toolDiffAdded",
                    Some(b'-') => "toolDiffRemoved",
                    Some(b' ') => "toolDiffContext",
                    _ => "muted",
                };
                lines.push(theme::foreground(color, &sanitized));
            }
        }
    }

    if lines.is_empty() && !details.as_object().is_some_and(serde_json::Map::is_empty) {
        let details = serde_json::to_string_pretty(details).unwrap_or_else(|_| "{}".to_owned());
        lines.push(format!(
            "[Tool details: {}]",
            sanitize_terminal_text(&details)
        ));
    }
    lines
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
    agent_setting_pending: Option<AutoAgentSetting>,
    agent_setting_sync_id: Option<u64>,
    agent_setting_sync_owner: Option<usize>,
    shared_agent_setting_pending: Option<SharedAgentSettingPending>,
    agent_setting_uncertain: HashSet<AutoAgentSetting>,
    manual_compaction_pending: bool,
    manual_compaction_uncertain: bool,
    pending_queue_input: Option<QueuedInputRequest>,
    uncertain_queue_drafts: Vec<QueuedInputRequest>,
    queue_input_uncertain: bool,
    prompt: String,
    keymap: keymap::KeymapCell,
    show_thinking_blocks: bool,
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
    last_assistant_text: Option<String>,
    pending_images: Vec<RawImageContent>,
    pending_image_source_bytes: usize,
    transcript: Transcript,
    status: String,
    last_cache_hit_rate: Option<f64>,
    context_window: Option<u64>,
    context_percent: Option<f64>,
    session_usage: Option<SessionUsageTotals>,
    spinner_frame: usize,
    streaming_tool_calls: BTreeMap<usize, StreamingToolCall>,
    streaming_thinking: BTreeMap<usize, String>,
    streaming_text_content: Option<StreamingTextContent>,
    retry_stream_start_offset: Option<usize>,
    assistant_markdown_open: bool,
    state: RunState,
    goal_state: GoalState,
    todo_state: TodoState,
    show_progress_details: bool,
    show_todos: bool,
    todos_scroll_from_bottom: usize,
    expanded_tool_details: HashSet<u64>,
    tool_detail_focus: Option<usize>,
    reveal_focused_tool_detail: bool,
    show_streaming_tool_details: bool,
    scroll_from_bottom: usize,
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
    pending_branch: Option<(SessionId, BranchPoint, Option<String>)>,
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
        session.set_prompt_templates(Arc::clone(&settings.prompt_templates));
        session.set_skill_catalog(Arc::clone(&settings.skills));
        let prompt_resource_items = prompt_resource_autocomplete_items(
            settings.prompt_templates.commands(),
            settings.skills.iter(),
        );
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
        app.keymap = keymap;
        if !app.keymap.current().diagnostics().is_empty() {
            app.status = format!(
                "{} · Keybindings: {}",
                app.status,
                app.keymap.current().diagnostics().join(" · ")
            );
        }
        app.model_autocomplete_items = model_autocomplete_items;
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

    if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == tab_id) {
        tab.app.handle_worker_event(event);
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
        let initial_status = default_status_hint(&keymap.current());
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
            agent_setting_pending: None,
            agent_setting_sync_id: None,
            agent_setting_sync_owner: None,
            shared_agent_setting_pending: None,
            agent_setting_uncertain: HashSet::new(),
            manual_compaction_pending: false,
            manual_compaction_uncertain: false,
            pending_queue_input: None,
            uncertain_queue_drafts: Vec::new(),
            queue_input_uncertain: false,
            keymap,
            show_thinking_blocks: true,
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
            last_assistant_text: None,
            pending_images: Vec::new(),
            pending_image_source_bytes: 0,
            prompt,
            transcript,
            status: initial_status,
            last_cache_hit_rate: None,
            context_window: None,
            context_percent: None,
            session_usage: None,
            spinner_frame: 0,
            streaming_tool_calls: BTreeMap::new(),
            streaming_thinking: BTreeMap::new(),
            streaming_text_content: None,
            retry_stream_start_offset: None,
            assistant_markdown_open: false,
            state: RunState::Editing,
            goal_state: GoalState::default(),
            todo_state: TodoState::default(),
            show_progress_details: false,
            show_todos: false,
            todos_scroll_from_bottom: 0,
            expanded_tool_details: HashSet::new(),
            tool_detail_focus: None,
            reveal_focused_tool_detail: false,
            show_streaming_tool_details: false,
            scroll_from_bottom: 0,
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
            pending_branch: None,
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

    #[allow(unreachable_patterns)]
    fn handle_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::AgentStart => {
                self.streaming_tool_calls.clear();
                self.retry_stream_start_offset = None;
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
                    }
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
                self.status = format!(
                    "Retrying request {attempt}/{max_attempts} in {} ms…",
                    delay_ms
                );
                self.follow_output();
            }
            AgentEvent::AutoRetryEnd {
                success,
                final_error,
                ..
            } => {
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
            AgentEvent::AgentError { .. } => {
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
        self.transcript.push_str("[thinking]\n");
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
        self.transcript.push_str("[/thinking]\n\n");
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
            UiEvent::AgentState { goal, todos } => {
                self.goal_state = goal;
                self.todo_state = todos;
            }
            UiEvent::SessionNameInfo(name) => {
                self.session_name = name;
            }
            UiEvent::SessionInfoFinished {
                session_name,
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
                    append_session_info(&mut self.transcript, session_name.as_deref(), &stats);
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
                    self.transcript.push_str(&format!(
                        "\n{}\n",
                        theme::foreground("dim", &format!("$ {command}"))
                    ));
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
                        self.transcript.push_str(&format!(
                            "{}\n",
                            theme::foreground("error", &format!("[exit code {code}]"))
                        ));
                    }
                    if result.cancelled {
                        self.transcript.push_str(&format!(
                            "{}\n",
                            theme::foreground("warning", "[command aborted]")
                        ));
                    }
                    if let Some(path) = result.full_output_path.as_deref() {
                        self.transcript.push_str(&format!(
                            "{}\n",
                            theme::foreground("dim", &format!("[full output: {path}]"))
                        ));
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
            }
            UiEvent::ClipboardPasteFinished { target, payload } => {
                apply_clipboard_paste(self, target, payload);
            }
            UiEvent::ClipboardCopyFinished {
                text,
                truncated,
                system_error,
            } => {
                self.status = match system_error {
                    None => {
                        if truncated {
                            "Copied last assistant message to the system clipboard (truncated to 100 KB)"
                                .to_owned()
                        } else {
                            "Copied last assistant message to the system clipboard".to_owned()
                        }
                    }
                    Some(system_error) => match write_osc52_clipboard(&text) {
                        Ok(()) => {
                            if truncated {
                                "Copied last assistant message to the terminal clipboard (OSC 52) (truncated to 100 KB)"
                                    .to_owned()
                            } else {
                                "Copied last assistant message to the terminal clipboard (OSC 52)"
                                    .to_owned()
                            }
                        }
                        Err(osc_error) => format!(
                            "Could not copy the last assistant message: system clipboard unavailable ({system_error}); {osc_error}"
                        ),
                    },
                };
            }
            UiEvent::RemoteHistoryLoaded(history) => {
                self.transcript.merge_history_after_header(history);
                if self.pending_interactions.is_empty() && self.state == RunState::Connecting {
                    self.state = RunState::Editing;
                    self.status = default_status_hint(&self.keymap.current());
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
                if !self.status.starts_with("Interrupted · queued") && !self.queue_input_uncertain
                {
                    self.status = "Interrupted · enter another prompt".to_owned();
                }
            }
            UiEvent::RemotePromptFailed(message) => {
                self.abandon_interactions();
                self.pending_remote_prompt = None;
                self.remote_turn_uncertain = false;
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
                            self.status = format!(
                                "Durable tasks · {} task(s) · ↑/↓ select · Enter details · r refresh · Esc close",
                                panel.tasks.len()
                            );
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
                                    "Durable task #{} · {} · {} transcript entr(y/ies) · n next page · Esc back",
                                    detail.task.id,
                                    durable_task_status(&detail.task),
                                    detail.entries.len()
                                )
                            } else {
                                format!(
                                    "Durable task #{} · {} · {} transcript entr(y/ies) · end of transcript · Esc back",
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
                            format!(
                                "Durable transcript · {} entr(y/ies) · n next page · Esc back",
                                detail.entries.len()
                            )
                        } else {
                            format!(
                                "Durable transcript · {} entr(y/ies) · end of transcript · Esc back",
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
        self.transcript.tool_detail_ids_in_order()
    }

    fn focused_tool_detail_id(&self) -> Option<u64> {
        self.tool_detail_focus
            .and_then(|index| self.tool_detail_ids().get(index).copied())
    }

    fn toggle_tool_details(&mut self) {
        let ids = self.tool_detail_ids();
        let selected = self
            .tool_detail_focus
            .and_then(|index| ids.get(index).copied());
        let key = self.keymap.current().display_keys(keymap::TOOLS_EXPAND);
        if let Some(id) = selected {
            if !self.expanded_tool_details.remove(&id) {
                self.expanded_tool_details.insert(id);
                self.status = format!("Tool details shown · {key} to hide · F4 to browse calls");
            } else {
                self.status = format!("Tool details hidden · {key} to show · F4 to browse calls");
            }
        } else if !self.streaming_tool_calls.is_empty() {
            self.show_streaming_tool_details = !self.show_streaming_tool_details;
            self.status = if self.show_streaming_tool_details {
                format!("Streaming tool details shown · {key} to hide")
            } else {
                format!("Streaming tool details hidden · {key} to show")
            };
        } else if let Some(id) = ids.last().copied() {
            if !self.expanded_tool_details.remove(&id) {
                self.expanded_tool_details.insert(id);
                self.status = format!("Tool details shown · {key} to hide · F4 to browse calls");
            } else {
                self.status = format!("Tool details hidden · {key} to show · F4 to browse calls");
            }
        } else {
            self.status = "No tool call details available".to_owned();
        }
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
    keyboard_enhancement_pushed: bool,
    modify_other_keys_active: bool,
}

impl TerminalIo {
    fn lock(&self) -> MutexGuard<'_, TerminalState> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn restore(&self) {
        let mut state = self.lock();
        if !state.restored {
            state.restored = true;
            restore_terminal(
                state.keyboard_enhancement_pushed,
                state.modify_other_keys_active,
            );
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
        if let Err(error) = execute!(
            stdout,
            EnterAlternateScreen,
            Hide,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
            restore_terminal(keyboard_enhancement_pushed, modify_other_keys_active);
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
                restore_terminal(false, modify_other_keys_active);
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
                    restore_terminal(keyboard_enhancement_pushed, false);
                    return Err(error).context("enable modifyOtherKeys fallback");
                }
                modify_other_keys_active = true;
            }
        }
        #[cfg(unix)]
        if let Err(error) = execute!(stdout, Print("\x1b[?1003l\x1b[?1002l")) {
            restore_terminal(keyboard_enhancement_pushed, modify_other_keys_active);
            return Err(error).context("limit terminal mouse events to clicks and wheel input");
        }
        let mut state = self.terminal_io.lock();
        state.restored = false;
        state.keyboard_enhancement_pushed = keyboard_enhancement_pushed;
        state.modify_other_keys_active = modify_other_keys_active;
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

fn restore_terminal(_keyboard_enhancement_pushed: bool, modify_other_keys_active: bool) {
    let mut stdout = io::stdout();
    // Restore each terminal mode independently so one failed escape write does
    // not prevent the remaining best-effort cleanup actions.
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
        let store = SessionStore::project(&args.tool_dir);
        let vanora_settings = VanoraSettings::load(&args.tool_dir, &user_config_dir()?);
        if let Some(id) = args.resume {
            restore_session_model_selection(&mut args, &store, id)?;
        }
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
            let (selected_provider, selected_model) =
                vanora_core::select_configured_chat_model(&candidates).with_context(|| {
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
        let thinking_selection = args
            .thinking
            .map(ThinkingArg::selection)
            .unwrap_or(ThinkingSelection::Unspecified);
        let project_agent_dir = args.tool_dir.join(".vanora").join("agents");
        let agent_user_dir = user_agent_dir()?;
        let user_data_dir = agent_user_dir.parent().map(Path::to_path_buf);
        let user_prompt_dir = user_data_dir.as_ref().map(|dir| dir.join("prompts"));
        let user_skill_dirs = user_data_dir
            .as_ref()
            .map(|dir| {
                let mut dirs = vec![dir.join("skills")];
                if let Some(parent) = dir.parent() {
                    dirs.push(parent.join(".agents/skills"));
                }
                dirs
            })
            .unwrap_or_default();
        let prompt_templates = Arc::new(PromptTemplates::discover(
            Some(&args.tool_dir),
            user_prompt_dir.as_deref(),
            &[],
        ));
        let skills = Arc::new(SkillCatalog::discover(
            Some(&args.tool_dir),
            &user_skill_dirs,
            &[],
        ));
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
            tool_dir: args.tool_dir.clone(),
            agent_user_dir,
            agent_project_dir: project_agent_dir,
            store: store.clone(),
            permission_mode: args.permission_mode,
            mcp: vanora_core::McpConfig::load_for_project(&args.tool_dir)?,
            prompt_templates,
            skills,
            scoped_models,
        };
        let display_api = args
            .api
            .or_else(|| model_record.as_ref()?.api.parse::<ProviderApi>().ok())
            .or_else(|| provider.chat_apis().first().copied());
        let (session, resumed_transcript) = match args.resume {
            Some(id) => (
                AgentSession::resume(settings.run_config(), store.clone(), id)?,
                Some(transcript_from_session(&store, id)?),
            ),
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
    let terminal = TerminalSession::enter()?;
    let terminal_io = terminal.terminal_io();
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
    let mut ticker = time::interval(Duration::from_millis(50));
    let mut deferred_events = VecDeque::new();
    let mut deferred_terminal_events = VecDeque::new();

    loop {
        while let Some((tab_id, event)) = deferred_events.pop_front() {
            dispatch_worker_event(&mut tabs, tab_id, event);
        }
        while let Ok((tab_id, event)) = event_rx.try_recv() {
            dispatch_worker_event(&mut tabs, tab_id, event);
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
            }
        }
        for tab in &mut tabs {
            login::poll(&mut tab.app);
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
            dispatch_worker_event(&mut tabs, tab_id, event);
        }

        if let Some(message) = theme::reload_if_changed() {
            tabs[active_tab].app.status = message;
        }

        let (width, height) = terminal::size().context("read terminal size")?;
        let (tool_detail_rows, tab_hits) = draw(
            &tabs[active_tab].app,
            &tabs,
            active_tab,
            width,
            height,
            &terminal_io,
        )?;

        if let Some(terminal_event) = next_terminal_event(&mut deferred_terminal_events)? {
            match terminal_event {
                Event::Key(key)
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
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
                            let remote_durable = match &mode {
                                SessionMode::Remote(remote) => {
                                    Some((remote.client.clone(), remote.access.clone()))
                                }
                                SessionMode::Local(_) => None,
                            };
                            if handle_tui_todos_command(&mut tabs[active_tab].app, &prompt)
                                || handle_tui_hotkeys_command(&mut tabs[active_tab].app, &prompt)
                                || login::handle_login_command(&mut tabs[active_tab].app, &prompt)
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
                                || handle_tui_resume_command(
                                    &mut tabs[active_tab].app,
                                    match &mode {
                                        SessionMode::Local(local) => Some(&local.settings.store),
                                        SessionMode::Remote(_) => None,
                                    },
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
                                || handle_tui_tree_command(
                                    &mut tabs[active_tab].app,
                                    match &mode {
                                        SessionMode::Local(local) => Some(&local.settings.store),
                                        SessionMode::Remote(_) => None,
                                    },
                                    session_id,
                                    &prompt,
                                )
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
                                terminal.terminal_io().restore();
                                let pid = std::process::id().to_string();
                                let _ = std::process::Command::new("kill")
                                    .args(["-TSTP", &pid])
                                    .status();
                                terminal.reenter()?;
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
                        Action::OpenTree => {
                            let session_id = tabs[active_tab].session_id;
                            open_branch_tree(
                                &mut tabs[active_tab].app,
                                match &mode {
                                    SessionMode::Local(local) => Some(&local.settings.store),
                                    SessionMode::Remote(_) => None,
                                },
                                session_id,
                            );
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
                            handle_tui_resume_command(
                                &mut tabs[active_tab].app,
                                match &mode {
                                    SessionMode::Local(local) => Some(&local.settings.store),
                                    SessionMode::Remote(_) => None,
                                },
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
                            }
                        }
                        Action::SelectModel(value) => {
                            let setting_tx = tabs[active_tab].setting_tx.clone();
                            select_tui_model(&mut tabs[active_tab].app, &setting_tx, &value);
                        }
                        Action::PasteClipboard => {
                            match clipboard_paste_target(&tabs[active_tab].app) {
                                Some(target) => {
                                    tabs[active_tab].app.status = "Reading clipboard…".to_owned();
                                    spawn_clipboard_paste(&event_tx, tabs[active_tab].id, target);
                                }
                                None => {
                                    tabs[active_tab].app.status =
                                        "Clipboard paste is available while editing or answering a question"
                                            .to_owned();
                                }
                            }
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
                            tabs[active_tab].app.toggle_tool_details();
                        }
                        Action::ToggleThinkingBlocks => {
                            let app = &mut tabs[active_tab].app;
                            app.show_thinking_blocks = !app.show_thinking_blocks;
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
                            app.status = thinking_save_status(app);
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
                            run_external_editor(&mut tabs[active_tab].app, &terminal);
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
                        if mouse.row == 1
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
                        } else if let Some((detail_id, _)) =
                            tool_detail_rows.iter().find(|(_, row)| *row == mouse.row)
                        {
                            tabs[active_tab].app.toggle_tool_detail_by_id(*detail_id);
                        }
                    }
                    MouseEventKind::ScrollUp => {
                        tabs[active_tab].app.scroll_from_bottom =
                            tabs[active_tab].app.scroll_from_bottom.saturating_add(3);
                    }
                    MouseEventKind::ScrollDown => {
                        tabs[active_tab].app.scroll_from_bottom =
                            tabs[active_tab].app.scroll_from_bottom.saturating_sub(3);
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

        tokio::select! {
            _ = ticker.tick() => {
                tabs[active_tab].app.spinner_frame =
                    tabs[active_tab].app.spinner_frame.wrapping_add(1);
            }
            event = event_rx.recv() => {
                if let Some((tab_id, event)) = event {
                    dispatch_worker_event(&mut tabs, tab_id, event);
                }
            }
        }
    }

    // Restore the user's terminal before waiting for background workers to
    // settle; graceful shutdown may take longer than a single event-loop tick.
    termination_listener.abort();
    drop(terminal);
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

fn tab_activity(tab: &Tab) -> TabActivity {
    if tab.app.current_interaction().is_some() {
        TabActivity::Waiting
    } else if matches!(
        tab.app.state,
        RunState::Connecting | RunState::Running | RunState::Cancelling
    ) {
        TabActivity::Running
    } else if matches!(tab.app.state, RunState::Uncertain | RunState::Unavailable) {
        TabActivity::Error
    } else {
        TabActivity::Idle
    }
}

fn tab_status_glyph(tab: &Tab, tick: usize) -> (String, &'static str) {
    match tab_activity(tab) {
        TabActivity::Running => {
            const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            (SPINNER[tick % SPINNER.len()].to_owned(), "accent")
        }
        TabActivity::Waiting => match tab
            .app
            .current_interaction()
            .map(UiInteractionRequest::kind)
        {
            Some(InteractionKind::Permission { .. }) => ("!".to_owned(), "warning"),
            _ => ("?".to_owned(), "warning"),
        },
        TabActivity::Error => ("✗".to_owned(), "error"),
        TabActivity::Idle => ("·".to_owned(), "muted"),
    }
}

fn marquee_tab_title(title: &str, width: usize, offset: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let graphemes = title.graphemes(true).collect::<Vec<_>>();
    if graphemes.is_empty() {
        return String::new();
    }
    let gap = 3usize;
    let period = graphemes.len() + gap;
    let start = offset % period;
    let mut rendered = String::new();
    let mut columns = 0usize;
    for step in 0..period.saturating_mul(2) {
        let index = (start + step) % period;
        let grapheme = graphemes.get(index).copied().unwrap_or(" ");
        let grapheme_width = display_width(grapheme);
        if columns + grapheme_width > width {
            break;
        }
        rendered.push_str(grapheme);
        columns += grapheme_width;
    }
    rendered
}

fn tab_title_for_width(title: &str, width: usize, tick: usize, active: bool) -> String {
    if width == 0 {
        return String::new();
    }
    if display_width(title) <= width {
        return title.to_owned();
    }
    if active {
        marquee_tab_title(title, width, tick / 12)
    } else {
        truncate_to_width(title, width, "…", false)
    }
}

fn render_tab_label(
    title: &str,
    glyph: &str,
    glyph_token: &str,
    active: bool,
    tab_width: usize,
    tick: usize,
) -> String {
    let tab_width = tab_width.max(1);
    let title_width = tab_width.saturating_sub(6);
    let title = tab_title_for_width(title, title_width, tick, active);
    let padded_title = format!(
        "{title}{}",
        " ".repeat(title_width.saturating_sub(display_width(&title)))
    );
    let border_token = if active { "accent" } else { "borderMuted" };
    let title_token = if active { "text" } else { "muted" };
    format!(
        "{}{}{}{} {}╮",
        theme::foreground(border_token, "╭"),
        theme::foreground(glyph_token, glyph),
        theme::foreground(border_token, " "),
        theme::foreground(title_token, &padded_title),
        theme::foreground(border_token, "×")
    )
}

fn tab_widths(tabs: &[Tab], width: usize) -> Vec<usize> {
    let cap = if tabs.len() > 1 {
        (width / tabs.len()).saturating_sub(1)
    } else {
        width
    };
    let title_cap = cap.saturating_sub(6).clamp(1, 18);
    tabs.iter()
        .map(|tab| {
            let title_width = display_width(&tab.title).max(1).min(title_cap);
            6 + title_width
        })
        .collect()
}

fn compose_tab_window(
    labels: &[String],
    widths: &[usize],
    first: usize,
    last: usize,
    left_overflow: usize,
    right_overflow: usize,
) -> String {
    let mut parts = Vec::with_capacity(last - first + 3);
    if left_overflow > 0 {
        parts.push(theme::foreground("muted", &format!("‹{left_overflow}")));
    }
    for label in &labels[first..=last] {
        parts.push(label.clone());
    }
    if right_overflow > 0 {
        parts.push(theme::foreground("muted", &format!("{right_overflow}›")));
    }
    let _ = widths;
    parts.join(" ")
}

fn tab_window_width(widths: &[usize], first: usize, last: usize) -> usize {
    let mut total = widths[first..=last].iter().sum::<usize>();
    total = total.saturating_add(last.saturating_sub(first));
    if first > 0 {
        total = total.saturating_add(1 + first.to_string().len());
    }
    if last + 1 < widths.len() {
        total = total.saturating_add(1 + (widths.len() - last - 1).to_string().len());
    }
    total
}

fn render_tab_strip(
    tabs: &[Tab],
    active_tab: usize,
    width: usize,
    tick: usize,
) -> (String, Vec<TabHit>) {
    if tabs.is_empty() {
        return (String::new(), Vec::new());
    }
    let width = width.max(1);
    let selected = active_tab.min(tabs.len() - 1);
    let mut widths = tab_widths(tabs, width);
    if widths[selected] > width {
        widths[selected] = width.max(1);
    }
    let labels = tabs
        .iter()
        .enumerate()
        .map(|(index, tab)| {
            let (glyph, glyph_token) = tab_status_glyph(tab, tick);
            render_tab_label(
                &tab.title,
                &glyph,
                glyph_token,
                index == selected,
                widths[index],
                tick,
            )
        })
        .collect::<Vec<_>>();

    let mut first = selected;
    let mut last = selected;
    loop {
        let left_count = selected - first;
        let right_count = last - selected;
        let prefer_left = left_count <= right_count;
        let candidates = if prefer_left {
            [
                first.checked_sub(1).map(|index| (index, last)),
                (last + 1 < tabs.len()).then_some((first, last + 1)),
            ]
        } else {
            [
                (last + 1 < tabs.len()).then_some((first, last + 1)),
                first.checked_sub(1).map(|index| (index, last)),
            ]
        };
        let mut added = false;
        for candidate in candidates.into_iter().flatten() {
            if tab_window_width(&widths, candidate.0, candidate.1) <= width {
                first = candidate.0;
                last = candidate.1;
                added = true;
                break;
            }
        }
        if !added {
            break;
        }
    }

    let rendered = compose_tab_window(&labels, &widths, first, last, first, tabs.len() - last - 1);
    let mut hits = Vec::new();
    let mut column = 0usize;
    if first > 0 {
        column = column.saturating_add(1 + first.to_string().len() + 1);
    }
    for (offset, label_width) in widths[first..=last].iter().enumerate() {
        let index = first + offset;
        let label_width = *label_width;
        let close_column = column.saturating_add(label_width.saturating_sub(2));
        hits.push(TabHit {
            index,
            start: column.min(usize::from(u16::MAX)) as u16,
            end: column
                .saturating_add(label_width)
                .saturating_sub(1)
                .min(usize::from(u16::MAX)) as u16,
            close_start: close_column.min(usize::from(u16::MAX)) as u16,
            close_end: close_column.min(usize::from(u16::MAX)) as u16,
        });
        column = column.saturating_add(label_width + 1);
    }
    (clip_width(&rendered, width), hits)
}

fn transcript_from_session(
    store: &vanora_core::SessionStore,
    id: vanora_core::SessionId,
) -> Result<Transcript> {
    let snapshot = store.load(id)?;
    let mut transcript = Transcript::default();
    let mut tool_names = std::collections::HashMap::new();
    for entry in snapshot.active_branch()? {
        if entry.kind != "message" {
            continue;
        }
        let Some(kind) = entry.data.get("type").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let payload = entry.data.get("payload");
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
    Ok(transcript)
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
    transcript.push_str("[thinking]\n");
    transcript.push_str(&thinking);
    if !transcript.ends_with('\n') {
        transcript.push('\n');
    }
    transcript.push_str("[/thinking]\n");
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
    if let UiInteractionRequest::Local(request) = request
        && matches!(request.kind(), InteractionKind::Permission { .. })
    {
        let _ = request.respond(InteractionResponse::Permission(PermissionDecision::Deny));
    }
    // Remote interactions are left unresolved when this tab detaches.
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
                            event_tx
                                .send((tab_id, UiEvent::AgentState { goal, todos }))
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
                        SessionSettingRequest::SessionInfo(_request) => {
                            let result = session
                                .session_read_handle()
                                .map(|reader| reader.load())
                                .unwrap_or_else(|| {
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
    CopyLastMessage,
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

fn prompt_editor_active(app: &App) -> bool {
    if app.is_view_only()
        || app.access_panel.is_some()
        || app.tool_detail_focus.is_some()
        || app.login.is_some()
        || app.model_picker.is_some()
        || app.theme_picker.is_some()
        || app.thinking_picker.is_some()
        || app.session_picker.is_some()
        || app.settings_picker.is_some()
        || app.branch_picker.is_some()
        || app.scoped_models_editor.is_some()
        || app.durable_panel.is_some()
    {
        return false;
    }
    match app.state {
        RunState::Editing => true,
        RunState::Running => !app.has_pending_session_operation(),
        RunState::AwaitingInteraction
        | RunState::Cancelling
        | RunState::Connecting
        | RunState::Uncertain
        | RunState::Unavailable => false,
    }
}

/// Translate configured Pi selection actions to the canonical keys handled by
/// pickers. Canonical selection keys that were remapped away become no-ops so a
/// user override fully replaces the old key instead of shadowing it.
fn remap_selection_key(keymap: &keymap::Keymap, key: &KeyEvent) -> KeyEvent {
    let canonical = if keymap.matches(key, keymap::SELECT_UP) {
        Some(KeyCode::Up)
    } else if keymap.matches(key, keymap::SELECT_DOWN) {
        Some(KeyCode::Down)
    } else if keymap.matches(key, keymap::SELECT_PAGE_UP) {
        Some(KeyCode::PageUp)
    } else if keymap.matches(key, keymap::SELECT_PAGE_DOWN) {
        Some(KeyCode::PageDown)
    } else if keymap.matches(key, keymap::SELECT_CONFIRM) {
        Some(KeyCode::Enter)
    } else if keymap.matches(key, keymap::SELECT_CANCEL) {
        Some(KeyCode::Esc)
    } else {
        None
    };
    if let Some(canonical) = canonical {
        return KeyEvent::new(canonical, KeyModifiers::NONE);
    }
    if matches!(
        key.code,
        KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Enter
            | KeyCode::Esc
    ) {
        return KeyEvent::new(KeyCode::Null, KeyModifiers::NONE);
    }
    *key
}

fn prompt_jump_direction(key: &KeyEvent, keymap: &keymap::Keymap) -> Option<PromptJumpDirection> {
    if keymap.matches(key, keymap::EDITOR_JUMP_FORWARD) {
        Some(PromptJumpDirection::Forward)
    } else if keymap.matches(key, keymap::EDITOR_JUMP_BACKWARD) {
        Some(PromptJumpDirection::Backward)
    } else {
        None
    }
}

fn replace_backslash_enter_with_newline(app: &mut App) -> bool {
    let cursor = app.cursor.min(app.prompt.graphemes(true).count());
    if app.prompt.graphemes(true).take(cursor).last() != Some("\\") {
        return false;
    }

    app.delete_before_cursor();
    app.insert_char('\n');
    true
}

fn prompt_autocomplete_separator(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '，' | '．'
                | '：'
                | '；'
                | '！'
                | '？'
                | '（'
                | '）'
                | '［'
                | '］'
                | '｛'
                | '｝'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '…'
                | '—'
        )
}

fn prompt_path_delimiter(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '"' | '\'' | '=') || prompt_autocomplete_separator(ch)
}

fn prompt_is_wrapper(ch: char) -> bool {
    matches!(ch, '(' | '[' | '{' | '<' | '`')
}

fn prompt_autocomplete_token_start(text: &str, at_byte: usize) -> bool {
    let before_at = &text[..at_byte];
    let mut token_start = before_at.len();
    for (byte, ch) in before_at.char_indices().rev() {
        if prompt_is_wrapper(ch) {
            token_start = byte;
        } else {
            break;
        }
    }
    token_start == 0
        || before_at[..token_start]
            .chars()
            .next_back()
            .is_some_and(prompt_autocomplete_separator)
}

fn extract_prompt_at_prefix(prompt: &str, cursor_byte: usize) -> Option<PromptAutocompleteKey> {
    let prompt_before_cursor = prompt.get(..cursor_byte)?;
    let line_start = prompt_before_cursor
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let text = &prompt_before_cursor[line_start..];

    let mut open_quote = None;
    let mut in_quotes = false;
    for (byte, ch) in text.char_indices() {
        if ch == '"' {
            in_quotes = !in_quotes;
            open_quote = in_quotes.then_some(byte);
        }
    }
    if in_quotes
        && let Some(quote_byte) = open_quote
        && quote_byte > 0
        && text[..quote_byte].ends_with('@')
    {
        let at_byte = quote_byte - 1;
        if prompt_autocomplete_token_start(text, at_byte) {
            let prefix = &text[at_byte..];
            return Some(PromptAutocompleteKey {
                prefix: prefix.to_owned(),
                replacement_start: line_start + at_byte,
                cursor_byte,
                context: PromptAutocompleteContext::Path,
            });
        }
    }

    let mut token_start = 0;
    for (byte, ch) in text.char_indices() {
        if prompt_path_delimiter(ch) {
            token_start = byte + ch.len_utf8();
        }
    }
    while text[token_start..]
        .chars()
        .next()
        .is_some_and(prompt_is_wrapper)
    {
        token_start += text[token_start..].chars().next()?.len_utf8();
    }
    if !text[token_start..].starts_with('@') {
        return None;
    }

    Some(PromptAutocompleteKey {
        prefix: text[token_start..].to_owned(),
        replacement_start: line_start + token_start,
        cursor_byte,
        context: PromptAutocompleteContext::Path,
    })
}

fn prompt_model_autocomplete_item(
    provider: &str,
    model: &str,
    name: Option<&str>,
) -> PromptAutocompleteItem {
    let value = format!("{provider}/{model}");
    let description = name
        .filter(|name| !name.is_empty() && *name != model)
        .unwrap_or_default()
        .to_owned();
    PromptAutocompleteItem {
        label: value.clone(),
        value,
        description,
        is_directory: false,
    }
}

fn remote_model_autocomplete_items(
    models: impl IntoIterator<Item = RemoteModel>,
) -> Vec<PromptAutocompleteItem> {
    let mut seen = HashSet::new();
    models
        .into_iter()
        .filter_map(|model| {
            let item =
                prompt_model_autocomplete_item(&model.provider, &model.id, Some(&model.name));
            seen.insert(item.value.clone()).then_some(item)
        })
        .collect()
}

fn prompt_resource_autocomplete_items<'a>(
    templates: impl Iterator<Item = &'a PromptTemplateCommand>,
    skills: impl Iterator<Item = &'a Skill>,
) -> Vec<PromptAutocompleteItem> {
    let templates = templates.map(|command| {
        let description = match command.argument_hint.as_deref() {
            Some(hint) if !hint.is_empty() && !command.description.is_empty() => {
                format!("{hint} · {}", command.description)
            }
            Some(hint) if !hint.is_empty() => hint.to_owned(),
            _ if !command.description.is_empty() => command.description.clone(),
            _ => "Prompt template".to_owned(),
        };
        PromptAutocompleteItem {
            value: command.name.clone(),
            label: format!("/{}", command.name),
            description,
            is_directory: false,
        }
    });
    let skills = skills.map(|skill| PromptAutocompleteItem {
        value: format!("skill:{}", skill.name),
        label: format!("/skill:{}", skill.name),
        description: if skill.description.is_empty() {
            "Skill".to_owned()
        } else {
            skill.description.clone()
        },
        is_directory: false,
    });
    templates.chain(skills).collect()
}

fn prompt_resource_commands_from_rpc_metadata(data: &Value) -> Vec<PromptAutocompleteItem> {
    data.get("commands")
        .and_then(Value::as_array)
        .map(|commands| {
            commands
                .iter()
                .filter_map(|command| {
                    let name = command.get("name").and_then(Value::as_str)?;
                    if name.is_empty() {
                        return None;
                    }
                    let source = command
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or("prompt");
                    let description = command
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let fallback = match source {
                        "skill" => "Skill",
                        _ => "Prompt template",
                    };
                    Some(PromptAutocompleteItem {
                        value: name.to_owned(),
                        label: format!("/{name}"),
                        description: if description.is_empty() {
                            fallback.to_owned()
                        } else {
                            description.to_owned()
                        },
                        is_directory: false,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn prompt_model_thinking_items(
    reasoning: bool,
    thinking_level_map: Option<&BTreeMap<String, Option<String>>>,
) -> Vec<PromptAutocompleteItem> {
    const LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
    if !reasoning {
        return vec![PromptAutocompleteItem {
            value: "off".to_owned(),
            label: "off".to_owned(),
            description: String::new(),
            is_directory: false,
        }];
    }

    LEVELS
        .iter()
        .filter_map(|level| {
            let mapped = thinking_level_map.and_then(|levels| levels.get(*level));
            let explicitly_unavailable = mapped.is_some_and(|value| value.is_none());
            let requires_explicit_mapping = matches!(*level, "xhigh" | "max");
            if explicitly_unavailable || (requires_explicit_mapping && mapped.is_none()) {
                return None;
            }

            Some(PromptAutocompleteItem {
                value: (*level).to_owned(),
                label: (*level).to_owned(),
                description: String::new(),
                is_directory: false,
            })
        })
        .collect()
}

fn prompt_command_argument_values(command: &str) -> Option<&'static [&'static str]> {
    match command {
        "login" => Some(&[]),
        "model" => Some(&[]),
        "think" | "thinking" => Some(&[]),
        "auto-compact" | "auto-retry" => Some(&["on", "off"]),
        _ => None,
    }
}

fn extract_prompt_slash_key(
    prompt: &str,
    cursor_byte: usize,
    state: RunState,
) -> Option<PromptAutocompleteKey> {
    let prompt_before_cursor = prompt.get(..cursor_byte)?;
    let line_start = prompt_before_cursor
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let line = &prompt_before_cursor[line_start..];
    let leading_bytes = line.len().saturating_sub(line.trim_start().len());
    let command_text = &line[leading_bytes..];
    let command_start = line_start + leading_bytes;
    let command_body = command_text.strip_prefix('/')?;

    let Some(separator_byte) = command_body.find(char::is_whitespace) else {
        return Some(PromptAutocompleteKey {
            prefix: command_body.to_owned(),
            replacement_start: command_start + 1,
            cursor_byte,
            context: PromptAutocompleteContext::SlashCommand,
        });
    };

    let command = &command_body[..separator_byte];
    let available_while_running = matches!(command, "steer" | "follow-up" | "followup");
    if state == RunState::Running {
        if !available_while_running {
            return None;
        }
    } else if available_while_running {
        return None;
    }

    prompt_command_argument_values(command)?;
    let after_command = &command_body[separator_byte..];
    let argument_whitespace_bytes = after_command
        .len()
        .saturating_sub(after_command.trim_start().len());
    let argument_prefix_start = separator_byte + argument_whitespace_bytes;
    let argument_prefix = &command_body[argument_prefix_start..];
    if argument_prefix.chars().any(char::is_whitespace) {
        return None;
    }

    Some(PromptAutocompleteKey {
        prefix: argument_prefix.to_owned(),
        replacement_start: command_start + 1 + argument_prefix_start,
        cursor_byte,
        context: PromptAutocompleteContext::CommandArgument {
            command: command.to_owned(),
        },
    })
}

fn extract_prompt_autocomplete_key(
    prompt: &str,
    cursor_byte: usize,
    state: RunState,
) -> Option<PromptAutocompleteKey> {
    extract_prompt_slash_key(prompt, cursor_byte, state)
        .or_else(|| extract_prompt_at_prefix(prompt, cursor_byte))
}

fn extract_prompt_tab_autocomplete_key(
    prompt: &str,
    cursor_byte: usize,
    state: RunState,
) -> Option<PromptAutocompleteKey> {
    if let Some(key) = extract_prompt_autocomplete_key(prompt, cursor_byte, state) {
        return Some(key);
    }

    let prompt_before_cursor = prompt.get(..cursor_byte)?;
    let line_start = prompt_before_cursor
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let text = &prompt_before_cursor[line_start..];
    if text.trim_start().starts_with('/') {
        return None;
    }

    let mut open_quote = None;
    for (byte, ch) in text.char_indices() {
        if matches!(ch, '"' | '\'') {
            match open_quote {
                Some((_, quote)) if quote == ch => open_quote = None,
                None => open_quote = Some((byte, ch)),
                Some(_) => {}
            }
        }
    }
    if let Some((quote_byte, _)) = open_quote
        && prompt_autocomplete_token_start(text, quote_byte)
    {
        return Some(PromptAutocompleteKey {
            prefix: text[quote_byte..].to_owned(),
            replacement_start: line_start + quote_byte,
            cursor_byte,
            context: PromptAutocompleteContext::FilePath,
        });
    }

    let mut token_start = 0;
    for (byte, ch) in text.char_indices() {
        if prompt_path_delimiter(ch) {
            token_start = byte + ch.len_utf8();
        }
    }
    while text[token_start..]
        .chars()
        .next()
        .is_some_and(prompt_is_wrapper)
    {
        token_start += text[token_start..].chars().next()?.len_utf8();
    }

    Some(PromptAutocompleteKey {
        prefix: text[token_start..].to_owned(),
        replacement_start: line_start + token_start,
        cursor_byte,
        context: PromptAutocompleteContext::FilePath,
    })
}

fn autocomplete_fuzzy_score(candidate: &str, query: &str) -> Option<usize> {
    let candidate_lower = candidate.to_lowercase();
    let query_lower = query.to_lowercase();
    if query_lower.is_empty() {
        return Some(0);
    }

    let candidate_chars = candidate_lower.chars().collect::<Vec<_>>();
    let mut search_from = 0;
    let mut skipped = 0;
    for query_char in query_lower.chars() {
        let relative = candidate_chars[search_from..]
            .iter()
            .position(|candidate_char| *candidate_char == query_char)?;
        skipped += relative;
        search_from += relative + 1;
    }

    let prefix_penalty = usize::from(!candidate_lower.starts_with(&query_lower))
        .saturating_mul(candidate_chars.len().saturating_add(1));
    Some(prefix_penalty.saturating_add(skipped))
}

fn rank_prompt_autocomplete_items(
    prefix: &str,
    items: impl IntoIterator<Item = PromptAutocompleteItem>,
) -> Vec<PromptAutocompleteItem> {
    let mut matches = items
        .into_iter()
        .filter_map(|item| {
            autocomplete_fuzzy_score(&item.value, prefix)
                .map(|score| (score, item.value.to_lowercase(), item))
        })
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    matches.into_iter().map(|(_, _, item)| item).collect()
}

fn prompt_command_suggestions(
    prefix: &str,
    state: RunState,
    resource_items: &[PromptAutocompleteItem],
) -> Vec<PromptAutocompleteItem> {
    const COMMANDS: &[(&str, &str, &str, bool)] = &[
        (
            "auto-compact",
            "Show or change automatic compaction",
            "on|off",
            false,
        ),
        (
            "auto-retry",
            "Show or change automatic retry",
            "on|off",
            false,
        ),
        (
            "compact",
            "Manually compact the session context",
            "[instructions]",
            false,
        ),
        (
            "clone",
            "Duplicate the current session in a new tab",
            "",
            false,
        ),
        ("copy", "Copy the last assistant message", "", false),
        (
            "durable",
            "Inspect server Durable tasks (owner only, read-only)",
            "",
            false,
        ),
        (
            "export",
            "Export the session as standalone HTML",
            "[path]",
            false,
        ),
        (
            "follow-up",
            "Queue a follow-up message while the agent is running",
            "<message>",
            true,
        ),
        ("followup", "Alias for /follow-up", "<message>", true),
        ("fork", "Fork from a previous user message", "", false),
        ("hotkeys", "Show keyboard shortcuts", "", false),
        (
            "image",
            "Attach an image or clear pending attachments",
            "<path>|clear",
            false,
        ),
        ("login", "Sign in to a provider", "[provider]", false),
        (
            "model",
            "Switch this tab's model",
            "<provider>/<model-id>",
            false,
        ),
        ("name", "Show or change the session name", "[name]", false),
        ("new", "Start a new session tab", "", false),
        ("quit", "Quit Vanora", "", false),
        ("resume", "Resume a saved session", "[session-id]", false),
        (
            "scoped-models",
            "Enable or disable models for Ctrl+P cycling",
            "",
            false,
        ),
        ("session", "Show session details and usage", "", false),
        ("steer", "Steer the current turn", "<message>", true),
        ("theme", "Choose the TUI theme", "", false),
        ("todos", "Show the session TODO list", "", false),
        ("tree", "Open the indented session tree", "", false),
        (
            "thinking",
            "Show or set the thinking level",
            "<level>",
            false,
        ),
    ];

    let builtin_values = COMMANDS
        .iter()
        .map(|(name, _, _, _)| *name)
        .collect::<HashSet<_>>();
    let items = COMMANDS
        .iter()
        .filter_map(|(name, description, hint, running_only)| {
            if (*running_only) != (state == RunState::Running) {
                return None;
            }
            let description = if hint.is_empty() {
                (*description).to_owned()
            } else {
                format!("{hint} · {description}")
            };
            Some(PromptAutocompleteItem {
                value: (*name).to_owned(),
                label: format!("/{name}"),
                description,
                is_directory: false,
            })
        })
        .chain(
            resource_items
                .iter()
                .filter(|item| {
                    state != RunState::Running && !builtin_values.contains(item.value.as_str())
                })
                .cloned(),
        );
    rank_prompt_autocomplete_items(prefix, items)
}

fn prompt_command_argument_suggestions(
    command: &str,
    prefix: &str,
    model_items: &[PromptAutocompleteItem],
    thinking_items: &[PromptAutocompleteItem],
) -> Vec<PromptAutocompleteItem> {
    if command == "login" {
        return login::provider_argument_suggestions(prefix);
    }
    if command == "model" {
        return rank_prompt_autocomplete_items(prefix, model_items.iter().cloned());
    }
    if matches!(command, "think" | "thinking") {
        return rank_prompt_autocomplete_items(prefix, thinking_items.iter().cloned());
    }
    let Some(values) = prompt_command_argument_values(command) else {
        return Vec::new();
    };
    rank_prompt_autocomplete_items(
        prefix,
        values.iter().map(|value| PromptAutocompleteItem {
            value: (*value).to_owned(),
            label: (*value).to_owned(),
            description: String::new(),
            is_directory: false,
        }),
    )
}

fn schedule_prompt_autocomplete(
    app: &mut App,
    tab_id: usize,
    root: Option<PathBuf>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    explicit_tab: bool,
) {
    let key = if prompt_editor_active(app) && app.theme_picker.is_none() {
        if explicit_tab {
            extract_prompt_tab_autocomplete_key(&app.prompt, app.prompt_cursor_byte(), app.state)
        } else {
            extract_prompt_autocomplete_key(&app.prompt, app.prompt_cursor_byte(), app.state)
        }
    } else {
        None
    };
    let Some(key) = key else {
        if app.prompt_autocomplete_request.is_some()
            || app.prompt_autocomplete_task.is_some()
            || app.prompt_autocomplete_menu.is_some()
        {
            app.cancel_prompt_autocomplete();
        }
        return;
    };
    if matches!(
        &key.context,
        PromptAutocompleteContext::Path | PromptAutocompleteContext::FilePath
    ) && root.is_none()
    {
        app.cancel_prompt_autocomplete();
        return;
    }
    if !explicit_tab && app.prompt_autocomplete_request.as_ref() == Some(&key) {
        return;
    }

    app.cancel_prompt_autocomplete();
    let request_id = app.prompt_autocomplete_request_id;
    let state = app.state;
    let model_items = app.model_autocomplete_items.clone();
    let thinking_items = app.thinking_autocomplete_items.clone();
    let resource_items = app.prompt_resource_items.clone();
    app.prompt_autocomplete_request = Some(key.clone());
    let event_tx = event_tx.clone();
    let task = tokio::spawn(async move {
        if !explicit_tab {
            time::sleep(Duration::from_millis(20)).await;
        }
        let items = match &key.context {
            PromptAutocompleteContext::Path | PromptAutocompleteContext::FilePath => {
                match root.as_ref() {
                    Some(root) => prompt_path_suggestions(root, &key).await,
                    None => Vec::new(),
                }
            }
            PromptAutocompleteContext::SlashCommand => {
                prompt_command_suggestions(&key.prefix, state, &resource_items)
            }
            PromptAutocompleteContext::CommandArgument { command } => {
                prompt_command_argument_suggestions(
                    command,
                    &key.prefix,
                    &model_items,
                    &thinking_items,
                )
            }
        };
        let _ = event_tx.send((
            tab_id,
            UiEvent::PromptAutocompleteResults {
                request_id,
                key,
                items,
                explicit_tab,
            },
        ));
    });
    app.prompt_autocomplete_task = Some(task.abort_handle());
}

async fn prompt_path_suggestions(
    root: &Path,
    key: &PromptAutocompleteKey,
) -> Vec<PromptAutocompleteItem> {
    const MAX_WALK_ENTRIES: usize = 20_000;
    const MAX_SUGGESTIONS: usize = 20;

    let (raw_query, is_quoted, at_prefix, quote) = match &key.context {
        PromptAutocompleteContext::Path => {
            if let Some(query) = key.prefix.strip_prefix("@\"") {
                (query, true, true, '"')
            } else if let Some(query) = key.prefix.strip_prefix('@') {
                (query, false, true, '"')
            } else {
                return Vec::new();
            }
        }
        PromptAutocompleteContext::FilePath => {
            if let Some(query) = key.prefix.strip_prefix('"') {
                (query, true, false, '"')
            } else if let Some(query) = key.prefix.strip_prefix('\'') {
                (query, true, false, '\'')
            } else {
                (key.prefix.as_str(), false, false, '"')
            }
        }
        PromptAutocompleteContext::SlashCommand
        | PromptAutocompleteContext::CommandArgument { .. } => return Vec::new(),
    };
    if raw_query.starts_with('/') || raw_query.starts_with('~') {
        return Vec::new();
    }

    let (display_base, search_base, name_query) =
        if let Some((directory, name)) = raw_query.rsplit_once('/') {
            let display_base = format!("{directory}/");
            let search_base = display_base.trim_start_matches("./").to_owned();
            (display_base, search_base, name.to_owned())
        } else {
            (String::new(), String::new(), raw_query.to_owned())
        };
    if PathBuf::from(&search_base).components().any(|component| {
        matches!(
            component,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    }) {
        return Vec::new();
    }

    let workspace_path = ToolPath::new(root.to_string_lossy().into_owned());
    let walk = match LocalToolFileSystem
        .walk_entries(&workspace_path, MAX_WALK_ENTRIES)
        .await
    {
        Ok(walk) => walk,
        Err(_) => return Vec::new(),
    };
    let query_lower = name_query.to_lowercase();
    let query_is_case_sensitive = name_query.chars().any(char::is_uppercase);
    let base_prefix = if search_base.is_empty() {
        String::new()
    } else if search_base.ends_with('/') {
        search_base.clone()
    } else {
        format!("{search_base}/")
    };
    let mut matches = Vec::new();
    for entry in walk.entries {
        let Some(relative_path) = entry.relative_path.strip_prefix(&base_prefix) else {
            continue;
        };
        if relative_path.is_empty() {
            continue;
        }
        let basename = relative_path.rsplit('/').next().unwrap_or(relative_path);
        let matches_query = if query_is_case_sensitive {
            basename.contains(&name_query)
        } else {
            basename.to_lowercase().contains(&query_lower)
        };
        if !query_lower.is_empty() && !matches_query {
            continue;
        }

        let lower_name = basename.to_lowercase();
        let score = (if query_lower.is_empty() {
            1
        } else if lower_name == query_lower {
            100
        } else if lower_name.starts_with(&query_lower) {
            80
        } else if lower_name.contains(&query_lower) {
            50
        } else if relative_path.to_lowercase().contains(&query_lower) {
            30
        } else {
            0
        }) + if entry.is_directory { 10 } else { 0 };
        let display_path = format!("{display_base}{relative_path}");
        let depth = relative_path.matches('/').count();
        matches.push((
            score,
            depth,
            display_path.len(),
            display_path,
            basename.to_owned(),
            entry.is_directory,
        ));
    }
    matches.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
            .then_with(|| left.3.cmp(&right.3))
    });

    matches
        .into_iter()
        .take(MAX_SUGGESTIONS)
        .map(|(_, _, _, display_path, basename, is_directory)| {
            let completion_path = if is_directory {
                format!("{display_path}/")
            } else {
                display_path.clone()
            };
            let needs_quotes =
                is_quoted || completion_path.chars().any(prompt_autocomplete_separator);
            let path_value = if needs_quotes {
                format!("{quote}{completion_path}{quote}")
            } else {
                completion_path
            };
            let value = if at_prefix {
                format!("@{path_value}")
            } else {
                path_value
            };
            PromptAutocompleteItem {
                value,
                label: if is_directory {
                    format!("{basename}/")
                } else {
                    basename
                },
                description: display_path,
                is_directory,
            }
        })
        .collect()
}

fn handle_prompt_autocomplete_key(app: &mut App, key: KeyEvent) -> Option<Action> {
    if !prompt_editor_active(app) {
        if app.prompt_autocomplete_menu.is_some()
            || app.prompt_autocomplete_task.is_some()
            || app.prompt_autocomplete_request.is_some()
        {
            app.cancel_prompt_autocomplete();
        }
        return None;
    }
    app.prompt_autocomplete_menu.as_ref()?;
    let keymap = app.keymap.current();
    let tab = keymap.matches(&key, keymap::INPUT_TAB);
    let key = remap_selection_key(&keymap, &key);
    let key = if key.code == KeyCode::Tab {
        if tab {
            key
        } else {
            KeyEvent::new(KeyCode::Null, KeyModifiers::NONE)
        }
    } else if tab {
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)
    } else {
        key
    };
    match key.code {
        KeyCode::Esc if key.modifiers.is_empty() => {
            app.cancel_prompt_autocomplete();
            Some(Action::None)
        }
        KeyCode::Up if key.modifiers.is_empty() => {
            if let Some(menu) = &mut app.prompt_autocomplete_menu {
                menu.selected = if menu.selected == 0 {
                    menu.items.len().saturating_sub(1)
                } else {
                    menu.selected - 1
                };
            }
            Some(Action::None)
        }
        KeyCode::Down if key.modifiers.is_empty() => {
            if let Some(menu) = &mut app.prompt_autocomplete_menu {
                menu.selected = if menu.selected + 1 >= menu.items.len() {
                    0
                } else {
                    menu.selected + 1
                };
            }
            Some(Action::None)
        }
        KeyCode::PageUp if key.modifiers.is_empty() => {
            if let Some(menu) = &mut app.prompt_autocomplete_menu {
                menu.selected = menu.selected.saturating_sub(5);
            }
            Some(Action::None)
        }
        KeyCode::PageDown if key.modifiers.is_empty() => {
            if let Some(menu) = &mut app.prompt_autocomplete_menu {
                menu.selected = (menu.selected + 5).min(menu.items.len().saturating_sub(1));
            }
            Some(Action::None)
        }
        KeyCode::Tab if key.modifiers.is_empty() => {
            let menu = app.prompt_autocomplete_menu.as_ref()?;
            let item = menu.items.get(menu.selected)?.clone();
            let key = app.prompt_autocomplete_request.clone()?;
            apply_prompt_autocomplete(app, &key, &item);
            app.cancel_prompt_autocomplete();
            Some(Action::None)
        }
        KeyCode::Enter if key.modifiers.is_empty() => {
            let menu = app.prompt_autocomplete_menu.as_ref()?;
            let item = menu.items.get(menu.selected)?.clone();
            let completion_key = app.prompt_autocomplete_request.clone()?;
            let submits_command = matches!(
                &completion_key.context,
                PromptAutocompleteContext::SlashCommand
            );
            apply_prompt_autocomplete(app, &completion_key, &item);
            app.cancel_prompt_autocomplete();
            if submits_command {
                None
            } else {
                Some(Action::None)
            }
        }
        _ => None,
    }
}

fn apply_prompt_autocomplete(
    app: &mut App,
    key: &PromptAutocompleteKey,
    item: &PromptAutocompleteItem,
) {
    let cursor_byte = key.cursor_byte.min(app.prompt.len());
    let after_cursor = &app.prompt[cursor_byte..];
    let (replacement, cursor_offset) = match &key.context {
        PromptAutocompleteContext::Path | PromptAutocompleteContext::FilePath => {
            let quote = match &key.context {
                PromptAutocompleteContext::Path if item.value.starts_with("@\"") => Some('"'),
                PromptAutocompleteContext::FilePath if item.value.starts_with('"') => Some('"'),
                PromptAutocompleteContext::FilePath if item.value.starts_with('\'') => Some('\''),
                _ => None,
            };
            let after_cursor = if quote
                .is_some_and(|quote| item.value.ends_with(quote) && after_cursor.starts_with(quote))
            {
                &after_cursor[1..]
            } else {
                after_cursor
            };
            let suffix = if item.is_directory { "" } else { " " };
            let cursor_offset =
                if item.is_directory && quote.is_some_and(|quote| item.value.ends_with(quote)) {
                    item.value.len().saturating_sub(1)
                } else {
                    item.value.len()
                } + suffix.len();
            (
                format!("{}{suffix}{after_cursor}", item.value),
                cursor_offset,
            )
        }
        PromptAutocompleteContext::SlashCommand => {
            let replacement = format!("{} {after_cursor}", item.value);
            (replacement, item.value.len() + 1)
        }
        PromptAutocompleteContext::CommandArgument { .. } => {
            (format!("{}{after_cursor}", item.value), item.value.len())
        }
    };
    app.record_prompt_atomic_edit();
    app.exit_prompt_history_browsing();
    app.prompt
        .replace_range(key.replacement_start..cursor_byte, &replacement);
    app.cursor = app.prompt_cursor_at_byte(key.replacement_start + cursor_offset);
}

fn submit_prompt_action(app: &mut App) -> Action {
    if replace_backslash_enter_with_newline(app) {
        return Action::None;
    }
    let prompt = app.expanded_prompt().trim().to_owned();
    if app.state == RunState::Editing
        && let Some(bash) = parse_bash_prompt(&prompt)
    {
        if app.remote_access.is_some() {
            app.status = "Bash mode is available for local tabs".to_owned();
            return Action::None;
        }
        if app.bash_running {
            app.status = "Wait for the running command to finish".to_owned();
            return Action::None;
        }
        return match bash {
            Ok((command, exclude_from_context)) => Action::SubmitBash {
                command,
                exclude_from_context,
            },
            Err(message) => {
                app.status = message;
                Action::None
            }
        };
    }
    if prompt == "/quit" {
        Action::Quit
    } else if prompt == "/new" {
        Action::NewTab
    } else if app.state == RunState::Running {
        Action::Submit(prompt)
    } else if prompt.is_empty() && app.pending_images.is_empty() {
        app.status = "Enter a prompt before sending".to_owned();
        Action::None
    } else {
        Action::Submit(prompt)
    }
}

fn handle_key(app: &mut App, key: KeyEvent, input_width: usize) -> Action {
    let keymap = app.keymap.current();
    if app.show_todos {
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            app.show_todos = false;
            app.todos_scroll_from_bottom = 0;
            app.status = "Closed TODO list".to_owned();
            return Action::None;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                app.todos_scroll_from_bottom = app.todos_scroll_from_bottom.saturating_add(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.todos_scroll_from_bottom = app.todos_scroll_from_bottom.saturating_sub(1);
            }
            KeyCode::PageUp => {
                app.todos_scroll_from_bottom = app.todos_scroll_from_bottom.saturating_add(5);
            }
            KeyCode::PageDown => {
                app.todos_scroll_from_bottom = app.todos_scroll_from_bottom.saturating_sub(5);
            }
            KeyCode::Home => app.todos_scroll_from_bottom = usize::MAX,
            KeyCode::End => app.todos_scroll_from_bottom = 0,
            _ => {}
        }
        return Action::None;
    }

    if let Some(mut editor) = app.scoped_models_editor.take() {
        let key = remap_selection_key(&keymap, &key);
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let all_ids = editor
            .items
            .iter()
            .map(|item| item.key.clone())
            .collect::<Vec<_>>();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                app.status = if editor.dirty {
                    "Closed model scope editor · session changes are active but not saved with s"
                        .to_owned()
                } else {
                    "Closed model scope editor".to_owned()
                };
                return Action::None;
            }
            KeyCode::Up | KeyCode::Char('k') if !all_ids.is_empty() => {
                editor.selected = if editor.selected == 0 {
                    all_ids.len() - 1
                } else {
                    editor.selected - 1
                };
            }
            KeyCode::Down | KeyCode::Char('j') if !all_ids.is_empty() => {
                editor.selected = (editor.selected + 1) % all_ids.len();
            }
            KeyCode::PageUp => {
                editor.selected = editor.selected.saturating_sub(10);
            }
            KeyCode::PageDown => {
                editor.selected = (editor.selected + 10).min(all_ids.len().saturating_sub(1));
            }
            KeyCode::Home => editor.selected = 0,
            KeyCode::End => editor.selected = all_ids.len().saturating_sub(1),
            KeyCode::Enter | KeyCode::Char(' ') if all_ids.get(editor.selected).is_some() => {
                let key = all_ids[editor.selected].clone();
                editor.enabled_ids =
                    scoped_selection_toggle(editor.enabled_ids.as_deref(), &all_ids, &key);
                editor.dirty = true;
                let scope = scoped_scope_from_selection(
                    editor.enabled_ids.as_deref(),
                    &app.scoped_model_options,
                );
                app.scoped_models = scope.clone();
                app.status = format!(
                    "Model scope · {} · Space/Enter toggle · a all · c clear · s save · Esc close",
                    scoped_selection_label(editor.enabled_ids.as_deref(), all_ids.len())
                );
                app.scoped_models_editor = Some(editor);
                return Action::ApplyScopedModels(scope);
            }
            KeyCode::Char('a') if plain => {
                editor.enabled_ids = None;
                editor.dirty = true;
                let scope = scoped_scope_from_selection(None, &app.scoped_model_options);
                app.scoped_models = scope.clone();
                app.status = format!(
                    "Model scope · all {} enabled · s save · Esc close",
                    all_ids.len()
                );
                app.scoped_models_editor = Some(editor);
                return Action::ApplyScopedModels(scope);
            }
            KeyCode::Char('c') if plain => {
                editor.enabled_ids = Some(Vec::new());
                editor.dirty = true;
                app.scoped_models.clear();
                app.status =
                    "Model scope · none selected · s clears the saved scope (all models remain available) · Esc close"
                        .to_owned();
                app.scoped_models_editor = Some(editor);
                return Action::ApplyScopedModels(Vec::new());
            }
            KeyCode::Char('s') if plain => {
                let save = scoped_models_save_action(
                    editor.enabled_ids.as_deref(),
                    &app.scoped_model_options,
                );
                app.scoped_models_editor = Some(editor);
                return Action::SaveScopedModels(save);
            }
            _ => {}
        }
        app.scoped_models_editor = Some(editor);
        return Action::None;
    }

    if let Some(mut panel) = app.durable_panel.take() {
        let key = remap_selection_key(&keymap, &key);
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if panel.detail.is_some() {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    panel.detail = None;
                    app.scroll_from_bottom = 0;
                    app.status =
                        "Durable tasks · ↑/↓ select · Enter details · r refresh · Esc close · read-only"
                            .to_owned();
                }
                KeyCode::Char('r') if plain => {
                    let task_id = panel.detail.as_ref().map(|detail| detail.task.id);
                    if let (Some(detail), Some(task_id)) = (panel.detail.as_mut(), task_id) {
                        detail.loading = true;
                        app.status = format!("Reloading Durable task #{task_id}…");
                        app.durable_panel = Some(panel);
                        return Action::Durable(DurableAction::OpenDetail(task_id));
                    }
                }
                KeyCode::Char('n') if plain => {
                    let detail = panel.detail.as_mut().expect("detail checked above");
                    if detail.loading {
                        app.status = "Durable transcript page is already loading".to_owned();
                    } else if let Some(after) = durable_detail_begin_next_page(detail) {
                        let task_id = detail.task.id;
                        let conversation_id = detail.task.conversation_id;
                        app.status = format!("Loading Durable transcript after entry #{after}…");
                        app.durable_panel = Some(panel);
                        return Action::Durable(DurableAction::LoadNextPage {
                            task_id,
                            conversation_id,
                            after,
                        });
                    } else {
                        app.status = "No more Durable transcript entries".to_owned();
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(1);
                }
                KeyCode::PageUp => {
                    app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                }
                KeyCode::PageDown => {
                    app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                }
                KeyCode::Home => app.scroll_from_bottom = usize::MAX,
                KeyCode::End => app.scroll_from_bottom = 0,
                _ => {}
            }
            app.durable_panel = Some(panel);
            return Action::None;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                app.status = "Closed Durable task panel".to_owned();
                return Action::None;
            }
            KeyCode::Up | KeyCode::Char('k') if !panel.tasks.is_empty() => {
                panel.selected = if panel.selected == 0 {
                    panel.tasks.len() - 1
                } else {
                    panel.selected - 1
                };
            }
            KeyCode::Down | KeyCode::Char('j') if !panel.tasks.is_empty() => {
                panel.selected = (panel.selected + 1) % panel.tasks.len();
            }
            KeyCode::PageUp => panel.selected = panel.selected.saturating_sub(10),
            KeyCode::PageDown => {
                panel.selected = (panel.selected + 10).min(panel.tasks.len().saturating_sub(1));
            }
            KeyCode::Home => panel.selected = 0,
            KeyCode::End => panel.selected = panel.tasks.len().saturating_sub(1),
            KeyCode::Char('r') if plain => {
                panel.loading = true;
                app.status = "Refreshing Durable tasks…".to_owned();
                app.durable_panel = Some(panel);
                return Action::Durable(DurableAction::Refresh);
            }
            KeyCode::Enter if !panel.tasks.is_empty() => {
                let task = panel.tasks[panel.selected].clone();
                let task_id = task.id;
                panel.detail = Some(DurableTaskDetail {
                    task,
                    entries: Vec::new(),
                    next_after: None,
                    loading: true,
                });
                app.scroll_from_bottom = 0;
                app.status = format!("Loading Durable task #{task_id}…");
                app.durable_panel = Some(panel);
                return Action::Durable(DurableAction::OpenDetail(task_id));
            }
            _ => {}
        }
        app.durable_panel = Some(panel);
        return Action::None;
    }

    if let Some(mut picker) = app.model_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            app.status = "Model selection cancelled".to_owned();
            return Action::None;
        }
        let filtered = filtered_model_picker_items(&picker.items, &picker.query);
        match key.code {
            KeyCode::Up => {
                picker.selected = if picker.selected == 0 {
                    filtered.len().saturating_sub(1)
                } else {
                    picker.selected - 1
                };
            }
            KeyCode::Down => {
                picker.selected = if filtered.is_empty() {
                    0
                } else {
                    (picker.selected + 1) % filtered.len()
                };
            }
            KeyCode::PageUp => picker.selected = picker.selected.saturating_sub(10),
            KeyCode::PageDown => {
                picker.selected = (picker.selected + 10).min(filtered.len().saturating_sub(1));
            }
            KeyCode::Home => picker.selected = 0,
            KeyCode::End => picker.selected = filtered.len().saturating_sub(1),
            KeyCode::Enter => {
                if let Some(item) = filtered.get(picker.selected) {
                    return Action::SelectModel(item.value.clone());
                }
                app.model_picker = Some(picker);
                app.status = "No matching models".to_owned();
                return Action::None;
            }
            KeyCode::Backspace => {
                picker.query.pop();
                picker.selected = 0;
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                picker.query.push(character);
                picker.selected = 0;
            }
            _ => {}
        }
        drop(filtered);
        app.model_picker = Some(picker);
        return Action::None;
    }

    if let Some(mut picker) = app.settings_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        let len = picker.items.len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                picker.selected = if picker.selected == 0 {
                    len - 1
                } else {
                    picker.selected - 1
                };
            }
            KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                picker.selected = (picker.selected + 1) % len;
            }
            KeyCode::PageUp => picker.selected = picker.selected.saturating_sub(10),
            KeyCode::PageDown => {
                picker.selected = (picker.selected + 10).min(len.saturating_sub(1));
            }
            KeyCode::Home => picker.selected = 0,
            KeyCode::End => picker.selected = len.saturating_sub(1),
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(row) = picker.items.get(picker.selected).copied() {
                    match row {
                        SettingsRow::Model => {
                            app.settings_picker = Some(picker);
                            open_model_picker(app);
                            return Action::None;
                        }
                        SettingsRow::Theme => {
                            app.settings_picker = Some(picker);
                            handle_tui_theme_command(app, "/theme");
                            return Action::None;
                        }
                        _ => {
                            app.settings_picker = Some(picker);
                            return Action::Settings(row);
                        }
                    }
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                app.status = "Settings closed".to_owned();
                return Action::None;
            }
            _ => {}
        }
        app.settings_picker = Some(picker);
        return Action::None;
    }

    if let Some(mut picker) = app.theme_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        let changed = match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                picker.selected = picker.selected.saturating_sub(1);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                picker.selected = (picker.selected + 1).min(picker.items.len().saturating_sub(1));
                true
            }
            KeyCode::Home => {
                picker.selected = 0;
                true
            }
            KeyCode::End => {
                picker.selected = picker.items.len().saturating_sub(1);
                true
            }
            KeyCode::Enter => {
                if let Some(setting) = picker.items.get(picker.selected) {
                    match theme::save_setting(setting) {
                        Ok(name) => {
                            app.status = format!("Theme set to {name}");
                            app.scroll_from_bottom = 0;
                        }
                        Err(error) => {
                            app.status = format!(
                                "Could not save theme: {}",
                                sanitize_terminal_text(&format!("{error:#}"))
                            );
                            app.theme_picker = Some(picker);
                        }
                    }
                }
                return Action::None;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                match theme::restore_active_setting() {
                    Ok(name) => app.status = format!("Theme selection cancelled · restored {name}"),
                    Err(error) => {
                        app.status = format!(
                            "Could not restore theme: {}",
                            sanitize_terminal_text(&format!("{error:#}"))
                        );
                    }
                }
                app.scroll_from_bottom = 0;
                return Action::None;
            }
            _ => {
                app.theme_picker = Some(picker);
                return Action::None;
            }
        };
        if changed && let Some(setting) = picker.items.get(picker.selected) {
            match theme::preview_setting(setting) {
                Ok(name) => {
                    app.status = format!(
                        "Previewing {name} · Enter save · Esc cancel · /theme reload rescans files"
                    );
                }
                Err(error) => {
                    app.status = format!(
                        "Could not preview theme: {}",
                        sanitize_terminal_text(&format!("{error:#}"))
                    );
                }
            }
            app.scroll_from_bottom = 0;
        }
        app.theme_picker = Some(picker);
        return Action::None;
    }

    if let Some(mut picker) = app.thinking_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                picker.selected = picker.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                picker.selected = (picker.selected + 1).min(picker.items.len().saturating_sub(1));
            }
            KeyCode::Home => picker.selected = 0,
            KeyCode::End => picker.selected = picker.items.len().saturating_sub(1),
            KeyCode::Enter => {
                if let Some(item) = picker.items.get(picker.selected)
                    && let Some(selection) = parse_thinking_level_name(&item.value)
                {
                    return Action::SetThinking(selection);
                }
                app.thinking_picker = Some(picker);
                return Action::None;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                close_thinking_picker(app);
                return Action::None;
            }
            _ => {
                app.thinking_picker = Some(picker);
                return Action::None;
            }
        }
        app.thinking_picker = Some(picker);
        return Action::None;
    }

    if let Some(mut picker) = app.session_picker.take() {
        let key = remap_selection_key(&keymap, &key);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                picker.selected = picker.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                picker.selected = (picker.selected + 1).min(picker.items.len().saturating_sub(1));
            }
            KeyCode::Enter => {
                if let Some(item) = picker.items.get(picker.selected) {
                    app.status = format!("Resuming session {}…", item.id);
                    return Action::ResumeTab(item.id);
                }
                app.session_picker = Some(picker);
                return Action::None;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                app.status = "Resume cancelled".to_owned();
                return Action::None;
            }
            _ => {
                app.session_picker = Some(picker);
                return Action::None;
            }
        }
        app.session_picker = Some(picker);
        return Action::None;
    }

    if let Some(mut picker) = app.branch_picker.take() {
        let is_tree = matches!(picker.kind, BranchPickerKind::Tree);
        if is_tree {
            let filter = if keymap.matches(&key, keymap::TREE_FILTER_DEFAULT) {
                Some(SessionTreeFilter::Default)
            } else if keymap.matches(&key, keymap::TREE_FILTER_NO_TOOLS) {
                let current = picker.tree.as_ref().map(|tree| tree.filter);
                Some(if current == Some(SessionTreeFilter::NoTools) {
                    SessionTreeFilter::Default
                } else {
                    SessionTreeFilter::NoTools
                })
            } else if keymap.matches(&key, keymap::TREE_FILTER_USER_ONLY) {
                let current = picker.tree.as_ref().map(|tree| tree.filter);
                Some(if current == Some(SessionTreeFilter::UserOnly) {
                    SessionTreeFilter::Default
                } else {
                    SessionTreeFilter::UserOnly
                })
            } else if keymap.matches(&key, keymap::TREE_FILTER_LABELED_ONLY) {
                let current = picker.tree.as_ref().map(|tree| tree.filter);
                Some(if current == Some(SessionTreeFilter::LabeledOnly) {
                    SessionTreeFilter::Default
                } else {
                    SessionTreeFilter::LabeledOnly
                })
            } else if keymap.matches(&key, keymap::TREE_FILTER_ALL) {
                let current = picker.tree.as_ref().map(|tree| tree.filter);
                Some(if current == Some(SessionTreeFilter::All) {
                    SessionTreeFilter::Default
                } else {
                    SessionTreeFilter::All
                })
            } else if keymap.matches(&key, keymap::TREE_FILTER_CYCLE_FORWARD) {
                picker.tree.as_ref().map(|tree| tree.filter.next())
            } else if keymap.matches(&key, keymap::TREE_FILTER_CYCLE_BACKWARD) {
                picker.tree.as_ref().map(|tree| tree.filter.previous())
            } else {
                None
            };
            if let Some(filter) = filter {
                if let Some(tree) = picker.tree.as_mut() {
                    tree.filter = filter;
                    tree.folded.clear();
                }
                refresh_branch_picker_tree(&mut picker);
                app.status = format!(
                    "Session tree · filter: {}{}{}",
                    filter.label(),
                    if picker
                        .tree
                        .as_ref()
                        .is_some_and(|tree| !tree.search_query.is_empty())
                    {
                        " · search: "
                    } else {
                        ""
                    },
                    picker
                        .tree
                        .as_ref()
                        .map(|tree| sanitize_single_line(&tree.search_query))
                        .unwrap_or_default()
                );
                app.branch_picker = Some(picker);
                return Action::None;
            }
            if keymap.matches(&key, keymap::TREE_FOLD_OR_UP) {
                session_tree_fold_or_up(&mut picker);
                app.branch_picker = Some(picker);
                return Action::None;
            }
            if keymap.matches(&key, keymap::TREE_UNFOLD_OR_DOWN) {
                session_tree_unfold_or_down(&mut picker);
                app.branch_picker = Some(picker);
                return Action::None;
            }
        }

        let cancelled = keymap.matches(&key, keymap::SELECT_CANCEL)
            || (key.code == KeyCode::Char('q')
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT));
        if cancelled {
            let has_query = picker
                .tree
                .as_ref()
                .is_some_and(|tree| !tree.search_query.is_empty());
            if is_tree && has_query {
                if let Some(tree) = picker.tree.as_mut() {
                    tree.search_query.clear();
                    tree.folded.clear();
                }
                refresh_branch_picker_tree(&mut picker);
                app.status = "Session tree search cleared".to_owned();
                app.branch_picker = Some(picker);
                return Action::None;
            }
            app.status = "Branch selection cancelled".to_owned();
            return Action::None;
        }

        if keymap.matches(&key, keymap::SELECT_UP) || (!is_tree && key.code == KeyCode::Char('k')) {
            picker.selected = picker.selected.saturating_sub(1);
        } else if keymap.matches(&key, keymap::SELECT_DOWN)
            || (!is_tree && key.code == KeyCode::Char('j'))
        {
            picker.selected = (picker.selected + 1).min(picker.items.len().saturating_sub(1));
        } else if keymap.matches(&key, keymap::SELECT_PAGE_UP) {
            picker.selected = picker.selected.saturating_sub(10);
        } else if keymap.matches(&key, keymap::SELECT_PAGE_DOWN) {
            picker.selected = (picker.selected + 10).min(picker.items.len().saturating_sub(1));
        } else if key.code == KeyCode::Home {
            picker.selected = 0;
        } else if key.code == KeyCode::End {
            picker.selected = picker.items.len().saturating_sub(1);
        } else if keymap.matches(&key, keymap::SELECT_CONFIRM) {
            if let Some(item) = picker.items.get(picker.selected) {
                let is_current_leaf = matches!(picker.kind, BranchPickerKind::Tree)
                    && picker
                        .tree
                        .as_ref()
                        .is_some_and(|tree| tree.leaf == item.entry_id);
                if is_current_leaf {
                    app.status =
                        "Already at the current session leaf · choose another entry to branch"
                            .to_owned();
                    app.branch_picker = Some(picker);
                    return Action::None;
                }
                app.pending_branch = Some((picker.session_id, item.point, item.prompt.clone()));
                app.status = "Opening branch…".to_owned();
                return Action::None;
            }
            app.branch_picker = Some(picker);
            return Action::None;
        } else if is_tree && key.code == KeyCode::Tab {
            if let Some(id) = picker
                .items
                .get(picker.selected)
                .and_then(|item| item.entry_id)
                && let Some(tree) = picker.tree.as_mut()
            {
                if !tree.folded.remove(&id) {
                    tree.folded.insert(id);
                }
                refresh_branch_picker_tree(&mut picker);
            }
        } else if is_tree && key.code == KeyCode::Backspace {
            let changed = picker.tree.as_mut().is_some_and(|tree| {
                let changed = tree.search_query.pop().is_some();
                if changed {
                    tree.folded.clear();
                }
                changed
            });
            if changed {
                refresh_branch_picker_tree(&mut picker);
            }
        } else if is_tree
            && let KeyCode::Char(character) = key.code
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            if let Some(tree) = picker.tree.as_mut() {
                tree.search_query.push(character);
                tree.folded.clear();
            }
            refresh_branch_picker_tree(&mut picker);
        }
        app.branch_picker = Some(picker);
        return Action::None;
    }

    if let Some(direction) = app.prompt_jump {
        if !prompt_editor_active(app) {
            app.prompt_jump = None;
        } else if prompt_jump_direction(&key, &keymap).is_some() {
            app.prompt_jump = None;
            return Action::None;
        } else if let KeyCode::Char(character) = key.code
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            app.prompt_jump = None;
            app.jump_prompt_to_char(&character.to_string(), direction);
            return Action::None;
        } else {
            app.prompt_jump = None;
        }
    }

    // Tab and global shortcuts only apply to the base prompt editor. Panels,
    // pickers, login, and interactions handle their own keys below.
    if prompt_editor_active(app) {
        if keymap.matches(&key, keymap::TAB_NEXT) {
            return Action::NextTab;
        }
        if keymap.matches(&key, keymap::TAB_PREVIOUS) {
            return Action::PreviousTab;
        }
        if keymap.matches(&key, keymap::TAB_NEW) {
            return Action::NewTab;
        }
        if keymap.matches(&key, keymap::TAB_CLOSE) {
            return Action::CloseTab;
        }
        if keymap.matches(&key, keymap::TOOLS_EXPAND) {
            return Action::ToggleToolDetails;
        }
        if keymap.matches(&key, keymap::THINKING_TOGGLE) {
            return Action::ToggleThinkingBlocks;
        }
        if keymap.matches(&key, keymap::MODEL_SELECT) {
            return Action::OpenModelPicker;
        }
        if keymap.matches(&key, keymap::CLIPBOARD_PASTE_IMAGE) {
            return Action::PasteClipboard;
        }
        if keymap.matches(&key, keymap::MESSAGE_COPY) {
            return Action::CopyLastMessage;
        }
        if keymap.matches(&key, keymap::THINKING_SAVE) {
            return Action::SaveThinkingLevel;
        }
        if keymap.matches(&key, keymap::PROGRESS_TOGGLE) {
            return Action::ToggleProgressDetails;
        }
        if keymap.matches(&key, keymap::SUSPEND) {
            return Action::Suspend;
        }
        if matches!(app.state, RunState::Running) {
            if keymap.matches(&key, keymap::MESSAGE_FOLLOW_UP) {
                return Action::QueueFollowUp;
            }
            if keymap.matches(&key, keymap::MESSAGE_DEQUEUE) {
                return Action::Dequeue;
            }
        }
        if keymap.matches(&key, keymap::EDITOR_EXTERNAL) {
            return Action::ExternalEditor;
        }
        if keymap.matches(&key, keymap::ACCESS_TOGGLE) {
            return if app.access_panel.is_some() {
                Action::Access(AccessAction::Close)
            } else {
                Action::ToggleAccess
            };
        }
        if keymap.matches(&key, keymap::SESSION_NEW) {
            return Action::NewTab;
        }
        if keymap.matches(&key, keymap::SESSION_TREE) {
            return Action::OpenTree;
        }
        if keymap.matches(&key, keymap::SESSION_FORK) {
            return Action::OpenFork;
        }
        if keymap.matches(&key, keymap::SESSION_RESUME) {
            return Action::OpenResume;
        }
    }

    if let Some(panel) = app.access_panel.as_ref() {
        if key.code == KeyCode::Esc
            || key.code == KeyCode::Char('q')
            || keymap.matches(&key, keymap::ACCESS_TOGGLE)
        {
            return Action::Access(AccessAction::Close);
        }
        if panel.revoke_confirmation.is_some() {
            return match key.code {
                KeyCode::Char('y') | KeyCode::Enter => Action::Access(AccessAction::ConfirmRevoke),
                KeyCode::Char('n') => Action::Access(AccessAction::CancelRevoke),
                _ => Action::None,
            };
        }
        if panel.created_token.is_some() && key.code == KeyCode::Char('c') {
            return Action::Access(AccessAction::AcknowledgeToken);
        }
        if matches!(&panel.identity, RemoteAccess::Owner) {
            return match key.code {
                KeyCode::Char('r') => Action::Access(AccessAction::Refresh),
                KeyCode::Char('v') => {
                    Action::Access(AccessAction::Create(RemoteGrantPermission::View))
                }
                KeyCode::Char('f') => {
                    Action::Access(AccessAction::Create(RemoteGrantPermission::Full))
                }
                KeyCode::Up => Action::Access(AccessAction::MoveUp),
                KeyCode::Down => Action::Access(AccessAction::MoveDown),
                KeyCode::Char('d') => Action::Access(AccessAction::BeginRevoke),
                _ => Action::None,
            };
        }
        return Action::None;
    }

    if app.tool_detail_focus.is_some() {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::F(4) => {
                return Action::ExitToolDetailFocus;
            }
            KeyCode::Up | KeyCode::Char('k') => return Action::MoveToolDetailFocus(-1),
            KeyCode::Down | KeyCode::Char('j') => return Action::MoveToolDetailFocus(1),
            KeyCode::Enter => return Action::ToggleFocusedToolDetail,
            KeyCode::Left => return Action::CollapseFocusedToolDetail,
            KeyCode::Right => return Action::ExpandFocusedToolDetail,
            KeyCode::PageUp => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                app.reveal_focused_tool_detail = false;
                return Action::None;
            }
            KeyCode::PageDown => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                app.reveal_focused_tool_detail = false;
                return Action::None;
            }
            _ => return Action::None,
        }
    }

    if prompt_editor_active(app)
        && let Some(direction) = prompt_jump_direction(&key, &keymap)
    {
        app.prompt_jump = Some(direction);
        return Action::None;
    }

    if key.code == KeyCode::F(4) && app.state != RunState::AwaitingInteraction {
        return Action::FocusToolDetails;
    }

    if app.is_view_only() {
        if keymap.matches(&key, keymap::ACCESS_TOGGLE) {
            return Action::ToggleAccess;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return match app.state {
                RunState::Editing => Action::Quit,
                RunState::Connecting | RunState::Uncertain | RunState::Unavailable => {
                    Action::CloseTab
                }
                _ => {
                    app.status = "View-only guest · cancellation is disabled".to_owned();
                    Action::None
                }
            };
        }
        return match (app.state, key.code) {
            (RunState::Editing, KeyCode::Esc) => Action::Quit,
            (RunState::Editing, KeyCode::PageUp)
            | (RunState::Running, KeyCode::PageUp)
            | (RunState::AwaitingInteraction, KeyCode::PageUp)
            | (RunState::Cancelling, KeyCode::PageUp)
            | (RunState::Connecting, KeyCode::PageUp)
            | (RunState::Uncertain, KeyCode::PageUp)
            | (RunState::Unavailable, KeyCode::PageUp) => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                Action::None
            }
            (RunState::Editing, KeyCode::PageDown)
            | (RunState::Running, KeyCode::PageDown)
            | (RunState::AwaitingInteraction, KeyCode::PageDown)
            | (RunState::Cancelling, KeyCode::PageDown)
            | (RunState::Connecting, KeyCode::PageDown)
            | (RunState::Uncertain, KeyCode::PageDown)
            | (RunState::Unavailable, KeyCode::PageDown) => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                Action::None
            }
            (
                RunState::Running
                | RunState::AwaitingInteraction
                | RunState::Cancelling
                | RunState::Uncertain,
                KeyCode::Esc,
            ) => Action::CloseTab,
            (
                RunState::Connecting | RunState::Unavailable,
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter,
            ) => Action::CloseTab,
            (RunState::Editing, KeyCode::Enter) => {
                let prompt = app.expanded_prompt().trim().to_owned();
                if parse_tui_session_name_command(&prompt).is_some()
                    || parse_tui_model_command(&prompt).is_some()
                    || parse_tui_theme_command(&prompt).is_some()
                    || parse_tui_todos_command(&prompt).is_some()
                    || parse_tui_thinking_command(&prompt).is_some()
                    || parse_tui_agent_setting_command(&prompt).is_some()
                    || parse_tui_manual_compaction_command(&prompt).is_some()
                    || parse_tui_scoped_models_command(&prompt).is_some()
                    || parse_tui_durable_command(&prompt).is_some()
                {
                    Action::Submit(prompt)
                } else {
                    app.status = "View-only guest · prompts are disabled".to_owned();
                    Action::None
                }
            }
            _ => Action::None,
        };
    }

    if keymap.matches(&key, keymap::APP_CLEAR) {
        return match app.state {
            // Pi routes Ctrl+C to the active selection; a pending interaction
            // is the closest equivalent and keeps Esc's cancel path.
            RunState::AwaitingInteraction | RunState::Uncertain => Action::Cancel,
            // Session operations such as manual compaction advertise Ctrl+C
            // as an interrupt alongside Esc, so keep that path.
            RunState::Running if app.has_pending_session_operation() => Action::Cancel,
            _ if app.bash_running => Action::Cancel,
            RunState::Cancelling => Action::None,
            _ => {
                let now = Instant::now();
                if app
                    .last_ctrl_c
                    .is_some_and(|last| now.duration_since(last) < Duration::from_millis(500))
                {
                    app.last_ctrl_c = None;
                    Action::Quit
                } else {
                    app.last_ctrl_c = Some(now);
                    let had_draft = app.clear_prompt_draft();
                    app.status = if had_draft {
                        "Draft cleared · Ctrl+C again to exit · Ctrl+D exits when empty".to_owned()
                    } else {
                        "Press Ctrl+C again to exit · Ctrl+D exits when empty".to_owned()
                    };
                    Action::None
                }
            }
        };
    }

    if prompt_editor_active(app) {
        if keymap.matches(&key, keymap::THINKING_CYCLE) {
            return Action::CycleThinkingLevel;
        }
        if keymap.matches(&key, keymap::MODEL_CYCLE_FORWARD) {
            return Action::CycleModel(ModelCycleDirection::Forward);
        }
        if keymap.matches(&key, keymap::MODEL_CYCLE_BACKWARD) {
            return Action::CycleModel(ModelCycleDirection::Backward);
        }
    }

    if app.state == RunState::Running && app.has_pending_session_operation() {
        if keymap.matches(&key, keymap::APP_INTERRUPT) {
            return Action::Cancel;
        }
        if keymap.matches(&key, keymap::EDITOR_PAGE_UP) {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
        } else if keymap.matches(&key, keymap::EDITOR_PAGE_DOWN) {
            app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
        }
        return Action::None;
    }

    match app.state {
        RunState::Editing | RunState::Running => {
            if keymap.matches(&key, keymap::APP_INTERRUPT)
                && (app.state == RunState::Running || app.bash_running)
            {
                return Action::Cancel;
            }
            if keymap.matches(&key, keymap::INPUT_NEW_LINE)
                || (key.modifiers.contains(KeyModifiers::CONTROL)
                    && keymap::ctrl_enter_inserts_newline())
            {
                app.insert_char('\n');
                return Action::None;
            }
            if keymap.matches(&key, keymap::INPUT_SUBMIT) {
                return submit_prompt_action(app);
            }
            if keymap.matches(&key, keymap::APP_EXIT)
                && app.prompt.is_empty()
                && app.pending_images.is_empty()
            {
                return Action::Quit;
            }
            if keymap.matches(&key, keymap::EDITOR_UNDO) {
                app.undo_prompt();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_REDO) {
                app.redo_prompt();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_DELETE_TO_LINE_START) {
                app.delete_prompt_to_line_start();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_DELETE_TO_LINE_END) {
                app.delete_prompt_to_line_end();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_YANK) {
                app.yank_prompt_kill();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_YANK_POP) {
                app.yank_pop_prompt_kill();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_DELETE_WORD_BACKWARD) {
                app.delete_prompt_word_before_cursor();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_DELETE_WORD_FORWARD) {
                app.delete_prompt_word_after_cursor();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_DELETE_CHAR_BACKWARD) {
                app.delete_before_cursor();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_DELETE_CHAR_FORWARD) {
                app.delete_at_cursor();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_WORD_LEFT) {
                app.move_prompt_cursor_word_left();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_WORD_RIGHT) {
                app.move_prompt_cursor_word_right();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_LINE_START) {
                app.move_prompt_cursor_to_line_start();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_LINE_END) {
                app.move_prompt_cursor_to_line_end();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_LEFT) {
                app.move_prompt_cursor_left();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_RIGHT) {
                app.move_prompt_cursor_right();
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_HISTORY_PREVIOUS) {
                app.navigate_prompt_history(-1);
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_HISTORY_NEXT) {
                app.navigate_prompt_history(1);
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_PAGE_UP) {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_PAGE_DOWN) {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_UP) {
                let layout = layout_prompt_input(&app.prompt, app.cursor, input_width);
                if layout.cursor_row == 0 {
                    if app.prompt_history_index.is_some()
                        || app.prompt.is_empty()
                        || layout.cursor_column == 0
                    {
                        app.navigate_prompt_history(-1);
                    } else {
                        let cursor = layout
                            .cursor_positions
                            .iter()
                            .position(|(row, _)| *row == 0)
                            .unwrap_or(0);
                        app.cursor = app.snap_prompt_cursor_to_paste_marker(cursor, -1);
                        app.prompt_vertical_column = None;
                        app.last_prompt_edit_was_word = false;
                        app.reset_prompt_action();
                    }
                } else {
                    app.move_prompt_cursor_to_visual_row(&layout, -1);
                }
                return Action::None;
            }
            if keymap.matches(&key, keymap::EDITOR_CURSOR_DOWN) {
                let layout = layout_prompt_input(&app.prompt, app.cursor, input_width);
                if layout.cursor_row + 1 >= layout.lines.len() {
                    if app.prompt_history_index.is_some() {
                        app.navigate_prompt_history(1);
                    } else {
                        if let Some((index, _)) = layout
                            .cursor_positions
                            .iter()
                            .enumerate()
                            .rfind(|(_, (row, _))| *row == layout.cursor_row)
                        {
                            app.cursor = app.snap_prompt_cursor_to_paste_marker(index, 1);
                        }
                        app.prompt_vertical_column = None;
                        app.last_prompt_edit_was_word = false;
                        app.reset_prompt_action();
                    }
                } else {
                    app.move_prompt_cursor_to_visual_row(&layout, 1);
                }
                return Action::None;
            }
            match key.code {
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    app.insert_char(ch);
                    Action::None
                }
                KeyCode::Esc => {
                    if app.state == RunState::Running || app.bash_running {
                        return Action::None;
                    }
                    if app.prompt.is_empty() && app.pending_images.is_empty() {
                        let now = Instant::now();
                        if app.last_escape.is_some_and(|last| {
                            now.duration_since(last) < Duration::from_millis(500)
                        }) {
                            app.last_escape = None;
                            return Action::OpenTree;
                        }
                        app.last_escape = Some(now);
                    }
                    Action::None
                }
                _ => Action::None,
            }
        }
        RunState::Uncertain => match key.code {
            KeyCode::Esc => Action::CloseTab,
            KeyCode::PageUp => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                Action::None
            }
            KeyCode::PageDown => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                Action::None
            }
            _ => Action::None,
        },
        RunState::AwaitingInteraction => {
            if keymap.matches(&key, keymap::SELECT_CANCEL)
                || keymap.matches(&key, keymap::APP_INTERRUPT)
            {
                return Action::Cancel;
            }
            let kind = app.current_interaction().map(UiInteractionRequest::kind);
            match kind {
                Some(InteractionKind::Question { choices, .. }) => match key.code {
                    KeyCode::Enter
                        if keymap.matches(&key, keymap::INPUT_NEW_LINE)
                            || (key.modifiers.contains(KeyModifiers::CONTROL)
                                && keymap::ctrl_enter_inserts_newline()) =>
                    {
                        app.insert_interaction_char('\n');
                        Action::None
                    }
                    KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        app.insert_interaction_char('\n');
                        Action::None
                    }
                    KeyCode::Enter => {
                        let answer = if app.interaction_input.trim().is_empty() {
                            choices
                                .get(app.interaction_choice)
                                .cloned()
                                .unwrap_or_default()
                        } else {
                            app.interaction_input.trim().to_owned()
                        };
                        if answer.is_empty() {
                            app.status = "Type an answer or select a choice".to_owned();
                            Action::None
                        } else {
                            Action::Respond(InteractionResponse::Answer(answer))
                        }
                    }
                    KeyCode::Up if app.interaction_input.is_empty() && !choices.is_empty() => {
                        app.interaction_choice = app.interaction_choice.saturating_sub(1);
                        Action::None
                    }
                    KeyCode::Down if app.interaction_input.is_empty() && !choices.is_empty() => {
                        app.interaction_choice =
                            (app.interaction_choice + 1).min(choices.len() - 1);
                        Action::None
                    }
                    KeyCode::Up | KeyCode::Down => {
                        let layout = layout_prompt_input(
                            &app.interaction_input,
                            app.interaction_cursor,
                            input_width,
                        );
                        app.move_interaction_cursor_to_visual_row(
                            &layout,
                            if key.code == KeyCode::Up { -1 } else { 1 },
                        );
                        Action::None
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        app.interaction_input.clear();
                        app.interaction_cursor = 0;
                        app.interaction_vertical_column = None;
                        Action::None
                    }
                    KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        app.insert_interaction_char(ch);
                        Action::None
                    }
                    KeyCode::Backspace => {
                        app.delete_interaction_before_cursor();
                        Action::None
                    }
                    KeyCode::Delete => {
                        app.delete_interaction_at_cursor();
                        Action::None
                    }
                    KeyCode::Left => {
                        app.interaction_cursor = app.interaction_cursor.saturating_sub(1);
                        app.interaction_vertical_column = None;
                        Action::None
                    }
                    KeyCode::Right => {
                        app.interaction_cursor = (app.interaction_cursor + 1)
                            .min(app.interaction_input.graphemes(true).count());
                        app.interaction_vertical_column = None;
                        Action::None
                    }
                    KeyCode::Home => {
                        app.move_interaction_cursor_to_line_boundary(true);
                        Action::None
                    }
                    KeyCode::End => {
                        app.move_interaction_cursor_to_line_boundary(false);
                        Action::None
                    }
                    KeyCode::PageUp => {
                        app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                        Action::None
                    }
                    KeyCode::PageDown => {
                        app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                        Action::None
                    }
                    _ => Action::None,
                },
                Some(InteractionKind::Permission { .. }) => {
                    let selected = match key.code {
                        KeyCode::Char('a') | KeyCode::Char('1') => Some(0),
                        KeyCode::Char('s') | KeyCode::Char('2') => Some(1),
                        KeyCode::Char('d') | KeyCode::Char('3') => Some(2),
                        KeyCode::Up => Some(app.interaction_choice.saturating_sub(1)),
                        KeyCode::Down => Some((app.interaction_choice + 1).min(2)),
                        _ => None,
                    };
                    if let Some(choice) = selected {
                        if matches!(key.code, KeyCode::Up | KeyCode::Down) {
                            app.interaction_choice = choice;
                            return Action::None;
                        }
                        return Action::Respond(InteractionResponse::Permission(match choice {
                            0 => PermissionDecision::AllowOnce,
                            1 => PermissionDecision::AllowSession,
                            _ => PermissionDecision::Deny,
                        }));
                    }
                    match key.code {
                        KeyCode::Enter => Action::Respond(InteractionResponse::Permission(
                            match app.interaction_choice {
                                0 => PermissionDecision::AllowOnce,
                                1 => PermissionDecision::AllowSession,
                                _ => PermissionDecision::Deny,
                            },
                        )),
                        KeyCode::PageUp => {
                            app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                            Action::None
                        }
                        KeyCode::PageDown => {
                            app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                            Action::None
                        }
                        _ => Action::None,
                    }
                }
                None => Action::None,
            }
        }
        RunState::Cancelling => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => Action::Quit,
            KeyCode::PageUp => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                Action::None
            }
            KeyCode::PageDown => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                Action::None
            }
            _ => Action::None,
        },
        RunState::Connecting | RunState::Unavailable => match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => Action::CloseTab,
            KeyCode::PageUp => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(5);
                Action::None
            }
            KeyCode::PageDown => {
                app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(5);
                Action::None
            }
            _ => Action::None,
        },
    }
}

fn render_progress_summary(app: &App) -> String {
    let completed = app
        .todo_state
        .items()
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let goal = app.goal_state.current().map_or_else(
        || "Goal: none".to_owned(),
        |goal| {
            let status = match goal.status {
                GoalStatus::Active => "active",
                GoalStatus::Paused => "paused",
                GoalStatus::Completed => "completed",
            };
            format!(
                "Goal #{} [{status}]: {}",
                goal.id,
                sanitize_single_line(&goal.title)
            )
        },
    );
    let details_key = app.keymap.current().display_keys(keymap::PROGRESS_TOGGLE);
    let details = if app.show_progress_details {
        format!("{details_key} hide")
    } else {
        format!("{details_key} details")
    };
    format!(
        " {goal} · Plan {completed}/{} · {details} ",
        app.todo_state.items().len()
    )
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
    if let Some(path) = stats.session_file.as_deref() {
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

fn available_provider_count(app: &App) -> usize {
    app.model_autocomplete_items
        .iter()
        .filter_map(|item| item.value.split_once('/').map(|(provider, _)| provider))
        .collect::<HashSet<_>>()
        .len()
}

fn current_model_provider(app: &App) -> Option<&str> {
    app.current_model_value
        .as_deref()
        .and_then(|value| value.split_once('/'))
        .map(|(provider, _)| provider)
        .or_else(|| {
            (!app.provider_label.is_empty() && app.provider_label != "Remote server")
                .then_some(app.provider_label.as_str())
        })
}

/// Match Pi's footer: qualify the model with its provider only when more than
/// one provider is available and the qualified label still fits.
fn footer_model_right(app: &App, stats_left_width: usize, width: usize) -> String {
    let thinking = match app.thinking_selection {
        ThinkingSelection::Unspecified => String::new(),
        ThinkingSelection::Off => " • thinking off".to_owned(),
        selection => format!(" • {}", thinking_selection_label(selection)),
    };
    let right_side_without_provider =
        format!("{}{thinking}", sanitize_single_line(&app.model_label));
    if available_provider_count(app) > 1
        && let Some(provider) = current_model_provider(app)
    {
        let qualified = format!("({provider}) {right_side_without_provider}");
        if stats_left_width + 2 + display_width(&qualified) <= width {
            return qualified;
        }
    }
    right_side_without_provider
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

fn render_progress_panel(app: &App) -> Vec<String> {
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
            "  {} {}",
            theme::foreground("dim", "└"),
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
    } else {
        lines.push(format!(
            "{} {}",
            theme::foreground("dim", "•"),
            theme::foreground("text", "Goal")
        ));
        lines.push(format!("  {} none", theme::foreground("dim", "└")));
    }

    let items = app.todo_state.items();
    let completed = items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    lines.push(format!(
        "{} {}  {completed}/{} completed",
        theme::foreground("dim", "•"),
        theme::foreground("text", "Plan"),
        items.len()
    ));
    const MAX_VISIBLE_TODO_ITEMS: usize = 6;
    for (index, item) in items.iter().take(MAX_VISIBLE_TODO_ITEMS).enumerate() {
        lines.push(plan_step_line(index == 0, item));
    }
    if items.len() > MAX_VISIBLE_TODO_ITEMS {
        lines.push(format!(
            "    {}",
            theme::foreground(
                "dim",
                &format!(
                    "… {} more plan step(s)",
                    items.len() - MAX_VISIBLE_TODO_ITEMS
                )
            )
        ));
    }
    lines
}

fn render_todos_panel(app: &App) -> String {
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

fn render_access_panel(panel: &AccessPanel) -> String {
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

fn access_panel_controls(panel: &AccessPanel) -> String {
    if panel.revoke_confirmation.is_some() {
        return " y confirm revoke · n cancel · Esc close ".to_owned();
    }
    if panel.created_token.is_some() {
        return " c dismiss visible token · Esc close ".to_owned();
    }
    match &panel.identity {
        RemoteAccess::Owner => {
            " ↑/↓ select · v create view token · f create full token · d revoke · r refresh · Esc close "
                .to_owned()
        }
        RemoteAccess::Grant {
            permission: RemoteGrantPermission::View,
            ..
        } => " View-only guest · prompts and cancellation disabled · Esc close ".to_owned(),
        RemoteAccess::Grant {
            permission: RemoteGrantPermission::Full,
            ..
        } => " Full-access guest · sharing controls require the owner · Esc close ".to_owned(),
    }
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

type DrawnRows = (Vec<(u64, u16)>, Vec<TabHit>);

fn scroll_border(direction: char, hidden: usize, width: usize) -> String {
    let label = format!(" {direction} {hidden} more ");
    let label_width = display_width(&label);
    if label_width + 2 <= width {
        let left = (width - label_width) / 2;
        format!(
            "{}{}{}",
            "─".repeat(left),
            label,
            "─".repeat(width - left - label_width)
        )
    } else {
        let label = format!("─── {direction} {hidden} more ");
        let remaining = width.saturating_sub(display_width(&label));
        format!("{label}{}", "─".repeat(remaining))
    }
}

fn draw(
    app: &App,
    tabs: &[Tab],
    active_tab: usize,
    width: u16,
    height: u16,
    terminal_io: &TerminalIo,
) -> Result<DrawnRows> {
    let terminal_state = terminal_io.lock();
    if terminal_state.restored {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut stdout = io::stdout();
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
        && !app.is_view_only()
        && !app.has_pending_session_operation();
    let prompt_input_width = safe_width.max(1);
    let interaction_label_width = display_width("? ");
    let interaction_input_width = safe_width.saturating_sub(interaction_label_width).max(1);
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
            let visible_items = menu.items.len().min(5);
            let scroll_row = usize::from(menu.items.len() > visible_items);
            visible_items + scroll_row
        })
    } else {
        0
    };
    let autocomplete_rows =
        requested_autocomplete_rows.min(max_editor_content.saturating_sub(input_rows));
    let editor_top_row = editor_bottom_row.saturating_sub(input_rows + autocomplete_rows + 1);
    let editor_content_start = editor_top_row.saturating_add(1);
    let status_row = editor_top_row.saturating_sub(1);
    let chat_bottom_row = status_row.saturating_sub(1);
    let mut transcript_start = 4usize;
    let version = env!("CARGO_PKG_VERSION");
    let keymap = app.keymap.current();
    let header_hint = format!(
        "Ctrl+C clear · Ctrl+D exit · {} new · {} switch · {} model · {} details · {} thinking · {} goal/TODO",
        keymap.display_keys(keymap::TAB_NEW),
        keymap.display_keys(keymap::TAB_NEXT),
        keymap.display_keys(keymap::MODEL_CYCLE_FORWARD),
        keymap.display_keys(keymap::TOOLS_EXPAND),
        keymap.display_keys(keymap::THINKING_TOGGLE),
        keymap.display_keys(keymap::PROGRESS_TOGGLE),
    );
    let header = format!(
        " {} {}  {} ",
        theme::foreground("accent", "Vanora"),
        theme::foreground("dim", &format!("v{version}")),
        theme::foreground("muted", &header_hint)
    );
    queue!(
        stdout,
        Clear(ClearType::All),
        MoveTo(0, 0),
        Print(clip_width(&header, safe_width))
    )?;
    let (tab_strip, tab_hits) = render_tab_strip(tabs, active_tab, safe_width, app.spinner_frame);
    queue!(
        stdout,
        MoveTo(0, 1),
        Print(clip_width(&tab_strip, safe_width)),
        MoveTo(0, 2),
        Print(clip_width(
            &theme::foreground("muted", &render_progress_summary(app)),
            safe_width
        )),
        MoveTo(0, 3),
        Print(theme::foreground("border", &"─".repeat(safe_width)))
    )?;

    if app.show_progress_details && !app.show_todos {
        let panel_lines = render_progress_panel(app);
        let available_rows = status_row.saturating_sub(transcript_start + 2);
        let visible_lines = panel_lines.len().min(available_rows);
        for (index, line) in panel_lines.iter().take(visible_lines).enumerate() {
            queue!(
                stdout,
                MoveTo(
                    0,
                    (transcript_start + index).min(usize::from(u16::MAX)) as u16
                ),
                Print(clip_width(line, safe_width))
            )?;
        }
        transcript_start += visible_lines;
        if visible_lines > 0 && transcript_start < status_row {
            queue!(
                stdout,
                MoveTo(0, transcript_start.min(usize::from(u16::MAX)) as u16),
                Print(theme::foreground("border", &"─".repeat(safe_width)))
            )?;
            transcript_start += 1;
        }
    }
    let output_rows = chat_bottom_row.saturating_sub(transcript_start).max(1);

    let (mut display_text, mut focused_detail_offset, mut tool_detail_offsets) =
        if let Some(panel) = &app.durable_panel {
            (render_durable_panel(panel), None, Vec::new())
        } else if let Some(panel) = &app.access_panel {
            (render_access_panel(panel), None, Vec::new())
        } else {
            let tool_details_key = keymap.display_keys(keymap::TOOLS_EXPAND);
            app.transcript.render(
                &app.expanded_tool_details,
                app.focused_tool_detail_id(),
                safe_width,
                app.workspace_root.as_deref(),
                !app.show_thinking_blocks,
                &tool_details_key,
            )
        };
    if app.access_panel.is_none() && app.durable_panel.is_none() {
        for call in app.streaming_tool_calls.values() {
            if app.show_streaming_tool_details {
                let arguments = streaming_arguments_preview(&call.arguments);
                display_text.push_str(&format!(
                    "\n{}\n{}\n",
                    theme::styled(
                        Some("toolTitle"),
                        Some("toolPendingBg"),
                        &format!(
                            "[preparing tool] {} · Hide details ({})",
                            sanitize_terminal_text(&call.name),
                            app.keymap.current().display_keys(keymap::TOOLS_EXPAND)
                        )
                    ),
                    theme::styled(
                        Some("toolOutput"),
                        Some("toolPendingBg"),
                        &sanitize_terminal_text(&arguments)
                    )
                ));
            } else {
                display_text.push_str(&format!(
                    "\n{}\n",
                    theme::styled(
                        Some("toolTitle"),
                        Some("toolPendingBg"),
                        &format!(
                            "[preparing tool] {} · Show details ({})",
                            sanitize_terminal_text(&call.name),
                            app.keymap.current().display_keys(keymap::TOOLS_EXPAND)
                        )
                    )
                ));
            }
        }
    }
    if app.access_panel.is_none()
        && app.durable_panel.is_none()
        && let Some(request) = app.current_interaction()
    {
        display_text.push_str("\n── Agent interaction ──\n");
        match request.kind() {
            InteractionKind::Question { question, choices } => {
                display_text.push_str(&sanitize_terminal_text(question));
                display_text.push('\n');
                for (index, choice) in choices.iter().enumerate() {
                    let marker = if index == app.interaction_choice {
                        "›"
                    } else {
                        " "
                    };
                    display_text.push_str(&format!(
                        " {marker} {}. {}\n",
                        index + 1,
                        sanitize_terminal_text(choice)
                    ));
                }
                display_text.push_str(
                    "Type a custom answer · Shift+Enter for a new line · Enter to answer.\n",
                );
            }
            InteractionKind::Permission { tool_name, input } => {
                let input = serde_json::to_string_pretty(input).unwrap_or_else(|_| "{}".to_owned());
                display_text.push_str(&format!(
                    "Allow tool {} with input:\n{}\n",
                    sanitize_terminal_text(tool_name),
                    sanitize_terminal_text(&input)
                ));
                for (index, choice) in ["Allow once", "Allow session", "Deny"].iter().enumerate() {
                    let marker = if index == app.interaction_choice {
                        "›"
                    } else {
                        " "
                    };
                    display_text.push_str(&format!(" {marker} {}\n", choice));
                }
                display_text.push_str("Press a/s/d or ↑/↓ and Enter.\n");
            }
        }
    }
    if let Some(picker) = &app.thinking_picker {
        display_text.push_str(&theme::foreground("accent", "\n── Thinking level ──\n"));
        let current = match app.thinking_selection {
            ThinkingSelection::Unspecified => None,
            selection => Some(thinking_selection_label(selection)),
        };
        for (index, item) in picker.items.iter().enumerate() {
            let marker = if index == picker.selected { "›" } else { " " };
            let current_marker = if current == Some(item.value.as_str()) {
                " · current"
            } else {
                ""
            };
            let line = format!("{marker} {}{current_marker}", item.value);
            if index == picker.selected {
                let padding = safe_width.saturating_sub(display_width(&line));
                let line = format!("{line}{}", " ".repeat(padding));
                display_text.push_str(&theme::foreground(
                    "text",
                    &theme::background("selectedBg", &line),
                ));
            } else {
                display_text.push_str(&theme::foreground("muted", &line));
            }
            display_text.push('\n');
        }
    }
    if let Some(picker) = &app.theme_picker {
        display_text.push_str(&theme::foreground("accent", "\n── Theme ──\n"));
        for (index, setting) in picker.items.iter().enumerate() {
            let marker = if index == picker.selected { "›" } else { " " };
            let current = if setting == &theme::active_setting() {
                " · saved"
            } else {
                ""
            };
            let item = format!(
                "{marker} {setting}{current} · {}",
                theme::describe_setting(setting)
            );
            if index == picker.selected {
                let item_width = display_width(&item);
                let item = format!(
                    "{item}{}",
                    " ".repeat(safe_width.saturating_sub(item_width))
                );
                display_text.push_str(&theme::foreground(
                    "text",
                    &theme::background("selectedBg", &item),
                ));
            } else {
                display_text.push_str(&theme::foreground("muted", &item));
            }
            display_text.push('\n');
        }
    }
    if let Some(picker) = &app.session_picker {
        display_text.push_str(&theme::foreground("accent", "\n── Resume session ──\n"));
        const VISIBLE_PICKER_ITEMS: usize = 10;
        let start = picker
            .selected
            .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
            .min(picker.items.len().saturating_sub(VISIBLE_PICKER_ITEMS));
        for (index, item) in picker
            .items
            .iter()
            .enumerate()
            .skip(start)
            .take(VISIBLE_PICKER_ITEMS)
        {
            let marker = if index == picker.selected { "›" } else { " " };
            let line = format!(
                "{marker} {} · {} entries · {}",
                sanitize_single_line(&item.name),
                item.entries,
                item.id
            );
            if index == picker.selected {
                let padding = safe_width.saturating_sub(display_width(&line));
                let line = format!("{line}{}", " ".repeat(padding));
                display_text.push_str(&theme::foreground(
                    "text",
                    &theme::background("selectedBg", &line),
                ));
            } else {
                display_text.push_str(&theme::foreground("muted", &line));
            }
            display_text.push('\n');
        }
        if picker.items.len() > VISIBLE_PICKER_ITEMS {
            display_text.push_str(&theme::foreground(
                "muted",
                &format!("  ({}/{})", picker.selected + 1, picker.items.len()),
            ));
            display_text.push('\n');
        }
    }
    if let Some(picker) = &app.branch_picker {
        let title = match picker.kind {
            BranchPickerKind::Fork => "Fork session".to_owned(),
            BranchPickerKind::Tree => {
                let suffix = picker.tree.as_ref().map_or(String::new(), |tree| {
                    format!(" · filter: {}", tree.filter.label())
                });
                format!("Session tree{suffix}")
            }
        };
        display_text.push_str(&theme::foreground("accent", &format!("\n── {title} ──\n")));
        if let Some(tree) = &picker.tree
            && !tree.search_query.is_empty()
        {
            display_text.push_str(&theme::foreground(
                "muted",
                &format!(
                    "  search: {}{}\n",
                    sanitize_single_line(&tree.search_query),
                    tree.filter.status_label()
                ),
            ));
        }
        if picker.items.is_empty() {
            display_text.push_str(&theme::foreground("muted", "  No matching entries\n"));
        }
        const VISIBLE_PICKER_ITEMS: usize = 10;
        let start = picker
            .selected
            .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
            .min(picker.items.len().saturating_sub(VISIBLE_PICKER_ITEMS));
        for (index, item) in picker
            .items
            .iter()
            .enumerate()
            .skip(start)
            .take(VISIBLE_PICKER_ITEMS)
        {
            let marker = if index == picker.selected { "›" } else { " " };
            let branch_hint = if item.has_children {
                if item.folded {
                    " · folded"
                } else {
                    " · expanded"
                }
            } else {
                ""
            };
            let line = format!("{marker} {}{branch_hint}", item.label);
            if index == picker.selected {
                let padding = safe_width.saturating_sub(display_width(&line));
                let line = format!("{line}{}", " ".repeat(padding));
                display_text.push_str(&theme::foreground(
                    "text",
                    &theme::background("selectedBg", &line),
                ));
            } else {
                display_text.push_str(&theme::foreground("muted", &line));
            }
            display_text.push('\n');
        }
        if picker.items.len() > VISIBLE_PICKER_ITEMS {
            display_text.push_str(&theme::foreground(
                "muted",
                &format!("  ({}/{})", picker.selected + 1, picker.items.len()),
            ));
            display_text.push('\n');
        }
    }
    if let Some(picker) = &app.settings_picker
        && app.model_picker.is_none()
        && app.theme_picker.is_none()
        && app.thinking_picker.is_none()
    {
        display_text.push_str(&theme::foreground("accent", "\n── Settings ──\n"));
        const VISIBLE_PICKER_ITEMS: usize = 10;
        let start = picker
            .selected
            .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
            .min(picker.items.len().saturating_sub(VISIBLE_PICKER_ITEMS));
        let label_width = picker
            .items
            .iter()
            .map(|row| display_width(row.label()))
            .max()
            .unwrap_or(0)
            .min(24);
        for (index, row) in picker
            .items
            .iter()
            .enumerate()
            .skip(start)
            .take(VISIBLE_PICKER_ITEMS)
        {
            let marker = if index == picker.selected { "›" } else { " " };
            let value = settings_row_value(app, *row);
            let line = format!(
                "{marker} {:<label_width$}  {}",
                row.label(),
                value,
                label_width = label_width
            );
            if index == picker.selected {
                let padding = safe_width.saturating_sub(display_width(&line));
                let line = format!("{line}{}", " ".repeat(padding));
                display_text.push_str(&theme::foreground(
                    "text",
                    &theme::background("selectedBg", &line),
                ));
            } else {
                display_text.push_str(&theme::foreground("muted", &line));
            }
            display_text.push('\n');
        }
        if let Some(row) = picker.items.get(picker.selected) {
            display_text.push_str(&theme::foreground(
                "muted",
                &format!("  {}\n", row.description()),
            ));
        }
        if picker.items.len() > VISIBLE_PICKER_ITEMS {
            display_text.push_str(&theme::foreground(
                "muted",
                &format!("  ({}/{})", picker.selected + 1, picker.items.len()),
            ));
            display_text.push('\n');
        }
    }
    if let Some(picker) = &app.model_picker {
        display_text.push_str(&theme::foreground("accent", "\n── Select model ──\n"));
        display_text.push_str(&theme::foreground(
            "muted",
            &format!("  filter: {}\n", sanitize_single_line(&picker.query)),
        ));
        let filtered = filtered_model_picker_items(&picker.items, &picker.query);
        if filtered.is_empty() {
            display_text.push_str(&theme::foreground("muted", "  No matching models\n"));
        } else {
            const VISIBLE_PICKER_ITEMS: usize = 10;
            let start = picker
                .selected
                .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
                .min(filtered.len().saturating_sub(VISIBLE_PICKER_ITEMS));
            for (index, item) in filtered
                .iter()
                .enumerate()
                .skip(start)
                .take(VISIBLE_PICKER_ITEMS)
            {
                let marker = if index == picker.selected { "›" } else { " " };
                let current = if app.current_model_value.as_deref() == Some(&item.value) {
                    "✓"
                } else {
                    " "
                };
                let description = if item.description.is_empty() {
                    String::new()
                } else {
                    format!("  {}", sanitize_single_line(&item.description))
                };
                let line = format!("{marker}{current} {}{description}", item.value);
                if index == picker.selected {
                    let padding = safe_width.saturating_sub(display_width(&line));
                    let line = format!("{line}{}", " ".repeat(padding));
                    display_text.push_str(&theme::foreground(
                        "text",
                        &theme::background("selectedBg", &line),
                    ));
                } else {
                    display_text.push_str(&theme::foreground("muted", &line));
                }
                display_text.push('\n');
            }
            if filtered.len() > VISIBLE_PICKER_ITEMS {
                display_text.push_str(&theme::foreground(
                    "muted",
                    &format!("  ({}/{})", picker.selected + 1, filtered.len()),
                ));
                display_text.push('\n');
            }
        }
    }
    if let Some(editor) = &app.scoped_models_editor {
        display_text.push_str(&theme::foreground("accent", "\n── Model scope ──\n"));
        display_text.push_str(&theme::foreground(
            "muted",
            "  Session-only until saved · Space/Enter toggle · a all · c clear · s save · Esc close\n",
        ));
        const VISIBLE_MODELS: usize = 10;
        let start = editor
            .selected
            .saturating_sub(VISIBLE_MODELS / 2)
            .min(editor.items.len().saturating_sub(VISIBLE_MODELS));
        for (index, item) in editor
            .items
            .iter()
            .enumerate()
            .skip(start)
            .take(VISIBLE_MODELS)
        {
            let marker = if index == editor.selected { "›" } else { " " };
            let checked = if scoped_selection_is_enabled(editor.enabled_ids.as_deref(), &item.key) {
                "✓"
            } else {
                " "
            };
            let current = if item.current { " · current" } else { "" };
            let name = if item.name.is_empty() || item.name == item.model_id {
                String::new()
            } else {
                format!(" ({})", sanitize_single_line(&item.name))
            };
            let line = format!(
                "{marker}{checked} {}{name} [{}]{current}",
                item.model_id, item.provider
            );
            if index == editor.selected {
                let padding = safe_width.saturating_sub(display_width(&line));
                let line = format!("{line}{}", " ".repeat(padding));
                display_text.push_str(&theme::foreground(
                    "text",
                    &theme::background("selectedBg", &line),
                ));
            } else {
                display_text.push_str(&theme::foreground("muted", &line));
            }
            display_text.push('\n');
        }
        if editor.items.len() > VISIBLE_MODELS {
            display_text.push_str(&theme::foreground(
                "muted",
                &format!("  ({}/{})\n", editor.selected + 1, editor.items.len()),
            ));
        }
        display_text.push_str(&theme::foreground(
            "muted",
            &format!(
                "  {}\n",
                scoped_selection_label(editor.enabled_ids.as_deref(), editor.items.len())
            ),
        ));
    }
    if let Some(panel) = login::render_panel(app) {
        display_text.push_str(&panel);
    }
    if app.show_todos && app.durable_panel.is_none() {
        display_text = render_todos_panel(app);
        focused_detail_offset = None;
        tool_detail_offsets.clear();
    }
    let lines = wrap_text(&display_text, safe_width);
    let scroll_from_bottom = if app.show_todos && app.durable_panel.is_none() {
        app.todos_scroll_from_bottom
            .min(lines.len().saturating_sub(output_rows))
    } else {
        app.scroll_from_bottom
    };
    let mut end = lines.len().saturating_sub(scroll_from_bottom);
    let mut start = end.saturating_sub(output_rows);
    if app.reveal_focused_tool_detail
        && let Some(focused_offset) = focused_detail_offset
    {
        let focused_line = wrap_text(&display_text[..focused_offset], safe_width)
            .len()
            .saturating_sub(1);
        if focused_line < start || focused_line >= end {
            start = focused_line;
            end = (start + output_rows).min(lines.len());
        }
    }
    let mut tool_detail_rows = Vec::new();
    let mut segment_start = 0;
    let mut header_line = 0usize;
    for (detail_id, offset) in tool_detail_offsets {
        if offset < segment_start
            || offset > display_text.len()
            || !display_text.is_char_boundary(offset)
        {
            continue;
        }
        let segment = wrap_text(&display_text[segment_start..offset], safe_width);
        header_line = header_line.saturating_add(segment.len().saturating_sub(1));
        if header_line >= start && header_line < end {
            let row = transcript_start.saturating_add(header_line.saturating_sub(start));
            tool_detail_rows.push((detail_id, row.min(usize::from(u16::MAX)) as u16));
        }
        segment_start = offset;
    }
    for (row, line) in lines[start..end].iter().enumerate() {
        if row >= output_rows {
            break;
        }
        queue!(
            stdout,
            MoveTo(
                0,
                (transcript_start + row).min(usize::from(u16::MAX)) as u16
            ),
            Print(clip_width(line, safe_width))
        )?;
    }
    if chat_bottom_row > transcript_start {
        queue!(
            stdout,
            MoveTo(0, chat_bottom_row.min(usize::from(u16::MAX)) as u16),
            Clear(ClearType::CurrentLine),
            Print(theme::foreground("border", &"─".repeat(safe_width)))
        )?;
    }

    let pending_other_tabs = tabs
        .iter()
        .enumerate()
        .filter(|(index, tab)| *index != active_tab && tab.app.current_interaction().is_some())
        .map(|(_, tab)| {
            let kind = match tab
                .app
                .current_interaction()
                .map(UiInteractionRequest::kind)
            {
                Some(InteractionKind::Question { .. }) => "ask",
                Some(InteractionKind::Permission { .. }) => "permission",
                None => "reply",
            };
            format!("Tab {} ({kind})", tab.id)
        })
        .collect::<Vec<_>>();
    let editor_hint = if app.login.is_some() {
        login::editor_hint(app)
            .unwrap_or(" · Esc cancel")
            .to_owned()
    } else if app.scoped_models_editor.is_some() {
        " · ↑/↓ select · Space/Enter toggle · a all · c clear · s save · Esc close".to_owned()
    } else if app
        .durable_panel
        .as_ref()
        .is_some_and(|panel| panel.detail.is_some())
    {
        " · ↑/↓/PgUp/PgDn scroll · n next page · r reload · Esc back · read-only".to_owned()
    } else if app.durable_panel.is_some() {
        " · ↑/↓ select · Enter details · r refresh · Esc close · read-only".to_owned()
    } else if app.model_picker.is_some() {
        " · type to filter · ↑/↓ select · Enter switch · Esc cancel".to_owned()
    } else if app.theme_picker.is_some() {
        " · ↑/↓ preview · Enter save · Esc cancel".to_owned()
    } else if app.thinking_picker.is_some() {
        " · ↑/↓ select · Enter apply · Esc cancel".to_owned()
    } else if app.settings_picker.is_some() {
        " · ↑/↓ select · Enter/Space change · Esc close".to_owned()
    } else if app.branch_picker.is_some() {
        " · ↑/↓ move · PgUp/PgDn page · Ctrl/Alt+←/→ branch · Enter open · Esc cancel".to_owned()
    } else if app.session_picker.is_some() {
        " · ↑/↓ select · Enter open · Esc cancel".to_owned()
    } else if app.prompt_autocomplete_menu.is_some() {
        " · ↑/↓ select · Tab/Enter complete · Esc dismiss".to_owned()
    } else if app.tool_detail_focus.is_some() {
        " · ↑/↓ or j/k move · Enter show/hide · ←/→ hide/show · PgUp/PgDn scroll · Esc return"
            .to_owned()
    } else if app.manual_compaction_pending {
        " · Esc/Ctrl+C interrupt compaction".to_owned()
    } else if app.state == RunState::Editing {
        format!(
            " · Ctrl+C clear · Ctrl+D exit · {} thinking · {} model · {} back · {} models · {} paste · ↑/↓ history · Alt+←/→ word · Ctrl+W delete word · Ctrl+- undo · Ctrl+Shift+Z redo · Shift+Enter newline",
            keymap.display_keys(keymap::THINKING_CYCLE),
            keymap.display_keys(keymap::MODEL_CYCLE_FORWARD),
            keymap.display_keys(keymap::MODEL_CYCLE_BACKWARD),
            keymap.display_keys(keymap::MODEL_SELECT),
            keymap.display_keys(keymap::CLIPBOARD_PASTE_IMAGE),
        )
    } else if app.state == RunState::Running {
        format!(
            " · Ctrl+C clear · Ctrl+D exit · {} thinking · {} model · {} back · {} models · {} paste · while running: /steer or /follow-up · Esc interrupt",
            keymap.display_keys(keymap::THINKING_CYCLE),
            keymap.display_keys(keymap::MODEL_CYCLE_FORWARD),
            keymap.display_keys(keymap::MODEL_CYCLE_BACKWARD),
            keymap.display_keys(keymap::MODEL_SELECT),
            keymap.display_keys(keymap::CLIPBOARD_PASTE_IMAGE),
        )
    } else {
        String::new()
    };
    let tool_detail_hint = if app.login.is_some()
        || app.model_picker.is_some()
        || app.theme_picker.is_some()
        || app.thinking_picker.is_some()
        || app.settings_picker.is_some()
        || app.session_picker.is_some()
        || app.branch_picker.is_some()
        || app.scoped_models_editor.is_some()
        || app.durable_panel.is_some()
        || app.tool_detail_focus.is_some()
    {
        String::new()
    } else {
        format!(
            " · click tool details · {} latest tool · F4 browse tools",
            keymap.display_keys(keymap::TOOLS_EXPAND)
        )
    };
    let access_key = keymap.display_keys(keymap::ACCESS_TOGGLE);
    let app_status = if let Some(panel) = &app.access_panel {
        panel.status.clone()
    } else if app.is_view_only() {
        format!(
            "{} · view-only · {access_key} access{tool_detail_hint}",
            app.status
        )
    } else if app.provider_label == "Remote server" {
        format!(
            "{}{editor_hint}{tool_detail_hint} · {access_key} access",
            app.status
        )
    } else {
        format!("{}{editor_hint}{tool_detail_hint}", app.status)
    };
    let status = if pending_other_tabs.is_empty() {
        format!(" {}", app_status)
    } else {
        format!(
            " Reply needed: {} · {} to switch · {}",
            pending_other_tabs.join(", "),
            keymap.display_keys(keymap::TAB_NEXT),
            app_status
        )
    };
    let status_lower = app_status.to_ascii_lowercase();
    let status_token = if status_lower.contains("error")
        || status_lower.contains("failed")
        || status_lower.contains("denied")
        || status_lower.contains("unavailable")
        || status_lower.contains("could not")
        || status_lower.contains("cannot")
    {
        "error"
    } else if status_lower.contains("uncertain")
        || status_lower.contains("waiting")
        || status_lower.contains("interrupt")
    {
        "warning"
    } else if status_lower.contains("complete")
        || status_lower.contains("reloaded")
        || status_lower.contains("set to")
        || status_lower.contains("attached")
        || status_lower.contains("cleared")
        || status_lower.contains("saved")
        || status_lower.contains("created")
        || status_lower.contains("revoked")
    {
        "success"
    } else {
        "text"
    };
    let status_padding = safe_width.saturating_sub(display_width(&status));
    let status = format!("{status}{}", " ".repeat(status_padding));
    if status_row > transcript_start {
        queue!(
            stdout,
            MoveTo(0, status_row.min(usize::from(u16::MAX)) as u16),
            Clear(ClearType::CurrentLine),
            Print(clip_width(
                &theme::foreground(status_token, &status),
                safe_width
            ))
        )?;
    }

    let border_token = thinking_theme_token(app.thinking_selection);
    let border = |text: &str| theme::foreground(border_token, text);
    let working_status = match app.state {
        RunState::Running if app.manual_compaction_pending => Some("Compacting context…"),
        RunState::Running => Some("Working…"),
        RunState::Cancelling => Some("Cancelling…"),
        RunState::AwaitingInteraction => Some("Waiting for your reply…"),
        RunState::Connecting => Some("Connecting…"),
        RunState::Uncertain => Some("Turn state uncertain…"),
        _ => None,
    };
    let top_border = if let Some(working_status) = working_status {
        const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let spinner = SPINNER[app.spinner_frame % SPINNER.len()];
        let fill = safe_width.saturating_sub(6 + display_width(working_status));
        format!(
            "{}{}{}{}",
            border("── "),
            border(spinner),
            theme::foreground("muted", &format!(" {working_status} ")),
            border(&"─".repeat(fill))
        )
    } else if hidden_above > 0 {
        border(&scroll_border('↑', hidden_above, safe_width))
    } else {
        border(&"─".repeat(safe_width))
    };
    let bottom_border = if hidden_below > 0 {
        border(&scroll_border('↓', hidden_below, safe_width))
    } else {
        border(&"─".repeat(safe_width))
    };
    queue!(
        stdout,
        MoveTo(0, editor_top_row.min(usize::from(u16::MAX)) as u16),
        Clear(ClearType::CurrentLine),
        Print(clip_width(&top_border, safe_width)),
        MoveTo(0, editor_bottom_row.min(usize::from(u16::MAX)) as u16),
        Clear(ClearType::CurrentLine),
        Print(clip_width(&bottom_border, safe_width))
    )?;

    let input_row = editor_content_start.min(usize::from(u16::MAX)) as u16;
    for row in 0..input_rows {
        queue!(
            stdout,
            MoveTo(
                0,
                editor_content_start
                    .saturating_add(row)
                    .min(usize::from(u16::MAX)) as u16
            ),
            Clear(ClearType::CurrentLine)
        )?;
    }
    if let Some(panel) = &app.access_panel {
        queue!(
            stdout,
            MoveTo(0, input_row),
            Print(access_panel_controls(panel))
        )?;
    } else if let Some(controls) = login::controls(app) {
        queue!(
            stdout,
            MoveTo(0, input_row),
            Print(theme::foreground("muted", controls))
        )?;
    } else if app.scoped_models_editor.is_some() {
        queue!(
            stdout,
            MoveTo(0, input_row),
            Print(theme::foreground(
                "muted",
                " ↑/↓ select · Space/Enter toggle · a all · c clear · s save · Esc close "
            ))
        )?;
    } else if let Some(panel) = &app.durable_panel {
        let hint = if panel.detail.is_some() {
            " ↑/↓/PgUp/PgDn scroll · n next page · r reload · Esc back · read-only · no submit/abort/signal "
        } else {
            " ↑/↓ select · Enter details · r refresh · Esc close · read-only · no submit/abort/signal "
        };
        queue!(
            stdout,
            MoveTo(0, input_row),
            Print(theme::foreground("muted", hint))
        )?;
    } else if app.model_picker.is_some() {
        queue!(
            stdout,
            MoveTo(0, input_row),
            Print(theme::foreground(
                "muted",
                " type to filter · ↑/↓ select · Enter switch · Esc cancel "
            ))
        )?;
    } else if app.theme_picker.is_some() {
        queue!(
            stdout,
            MoveTo(0, input_row),
            Print(theme::foreground(
                "muted",
                " ↑/↓ or j/k preview · Enter save · Esc cancel "
            ))
        )?;
    } else if app.settings_picker.is_some() {
        queue!(
            stdout,
            MoveTo(0, input_row),
            Print(theme::foreground(
                "muted",
                " ↑/↓ select · Enter/Space change · Esc close "
            ))
        )?;
    } else if app.session_picker.is_some() {
        queue!(
            stdout,
            MoveTo(0, input_row),
            Print(theme::foreground(
                "muted",
                " ↑/↓ select · Enter open · Esc cancel "
            ))
        )?;
    } else if app.branch_picker.is_some() {
        let hint = match app.branch_picker.as_ref().map(|picker| picker.kind) {
            Some(BranchPickerKind::Tree) => {
                " ↑/↓ move · PgUp/PgDn page · Ctrl/Alt+←/→ branch · Enter open · Esc cancel "
            }
            _ => " ↑/↓ select · Enter open · Esc cancel ",
        };
        queue!(
            stdout,
            MoveTo(0, input_row),
            Print(theme::foreground("muted", hint))
        )?;
    } else if app.is_view_only() {
        queue!(
            stdout,
            MoveTo(0, input_row),
            Print(&format!(
                " View-only guest · prompts and cancellation disabled · {access_key} access "
            ))
        )?;
    } else {
        match app.state {
            RunState::Editing => {
                if let Some(layout) = &prompt_layout {
                    let scroll = layout
                        .cursor_row
                        .saturating_sub(input_rows.saturating_sub(1));
                    for visible_row in 0..input_rows {
                        let line_index = scroll + visible_row;
                        let Some(line) = layout.lines.get(line_index) else {
                            break;
                        };
                        let label = "";
                        let line = sanitize_single_line(line);
                        let line_width = display_width(&line);
                        let (line, cursor_width) = if line_index == layout.cursor_row {
                            render_prompt_line_with_fake_cursor(&line, layout.cursor_column)
                        } else {
                            (line, 0)
                        };
                        let padding = safe_width
                            .saturating_sub(display_width(label) + line_width + cursor_width);
                        let content = format!("{label}{line}{}", " ".repeat(padding));
                        let content = theme::foreground("text", &content);
                        queue!(
                            stdout,
                            MoveTo(
                                0,
                                editor_content_start
                                    .saturating_add(visible_row)
                                    .min(usize::from(u16::MAX))
                                    as u16
                            ),
                            Print(clip_width(&content, safe_width))
                        )?;
                    }
                    let cursor_row = layout.cursor_row.saturating_sub(scroll);
                    let cursor_label: usize = 0;
                    queue!(
                        stdout,
                        MoveTo(
                            cursor_label
                                .saturating_add(layout.cursor_column)
                                .min(safe_width.saturating_sub(1))
                                as u16,
                            editor_content_start
                                .saturating_add(cursor_row)
                                .min(usize::from(u16::MAX)) as u16
                        )
                    )?;
                }
            }
            RunState::AwaitingInteraction => {
                match app.current_interaction().map(UiInteractionRequest::kind) {
                    Some(InteractionKind::Question { .. }) => {
                        if let Some(layout) = &interaction_layout {
                            let scroll = layout
                                .cursor_row
                                .saturating_sub(input_rows.saturating_sub(1));
                            for visible_row in 0..input_rows {
                                let line_index = scroll + visible_row;
                                let Some(line) = layout.lines.get(line_index) else {
                                    break;
                                };
                                let label = if line_index == 0 {
                                    "? "
                                } else if visible_row == 0 && scroll > 0 {
                                    "↑ "
                                } else {
                                    "  "
                                };
                                let line = sanitize_single_line(line);
                                let line_width = display_width(&line);
                                let (line, cursor_width) = if line_index == layout.cursor_row {
                                    render_prompt_line_with_fake_cursor(&line, layout.cursor_column)
                                } else {
                                    (line, 0)
                                };
                                let padding = safe_width.saturating_sub(
                                    display_width(label) + line_width + cursor_width,
                                );
                                queue!(
                                    stdout,
                                    MoveTo(
                                        0,
                                        editor_content_start
                                            .saturating_add(visible_row)
                                            .min(usize::from(u16::MAX))
                                            as u16
                                    ),
                                    Print(label),
                                    Print(line),
                                    Print(" ".repeat(padding))
                                )?;
                            }
                            let cursor_row = layout.cursor_row.saturating_sub(scroll);
                            queue!(
                                stdout,
                                MoveTo(
                                    display_width("? ")
                                        .saturating_add(layout.cursor_column)
                                        .min(safe_width.saturating_sub(1))
                                        as u16,
                                    editor_content_start
                                        .saturating_add(cursor_row)
                                        .min(usize::from(u16::MAX))
                                        as u16
                                )
                            )?;
                        }
                    }
                    Some(InteractionKind::Permission { .. }) => {
                        queue!(
                            stdout,
                            MoveTo(0, input_row),
                            Print(" a Allow once · s Allow session · d Deny · Esc cancel ")
                        )?;
                    }
                    None => {}
                }
            }
            _ => {
                queue!(
                    stdout,
                    MoveTo(0, input_row),
                    Print(&format!(
                        " {} new · {} switch · {} close · Ctrl+W delete word · Esc/q close ",
                        keymap.display_keys(keymap::TAB_NEW),
                        keymap.display_keys(keymap::TAB_NEXT),
                        keymap.display_keys(keymap::TAB_CLOSE),
                    ))
                )?;
            }
        }
    }
    if autocomplete_rows > 0
        && let Some(menu) = &app.prompt_autocomplete_menu
    {
        let visible_items = autocomplete_rows.min(menu.items.len()).min(5);
        let visible_start = menu
            .selected
            .saturating_sub(visible_items / 2)
            .min(menu.items.len().saturating_sub(visible_items));
        for (row, index) in (visible_start..menu.items.len())
            .take(visible_items)
            .enumerate()
        {
            let item = &menu.items[index];
            let marker = if index == menu.selected { "›" } else { " " };
            let line = format!(
                " {marker} {}  {}",
                sanitize_single_line(&item.label),
                sanitize_single_line(&item.description)
            );
            let padding = safe_width.saturating_sub(display_width(&line));
            let line = format!("{line}{}", " ".repeat(padding));
            let line = if index == menu.selected {
                theme::foreground("text", &theme::background("selectedBg", &line))
            } else {
                theme::foreground("muted", &line)
            };
            queue!(
                stdout,
                MoveTo(
                    0,
                    editor_content_start
                        .saturating_add(input_rows)
                        .saturating_add(row)
                        .min(usize::from(u16::MAX)) as u16
                ),
                Clear(ClearType::CurrentLine),
                Print(clip_width(&line, safe_width))
            )?;
        }
        if autocomplete_rows > visible_items {
            let line = format!("  ({}/{})", menu.selected + 1, menu.items.len());
            queue!(
                stdout,
                MoveTo(
                    0,
                    editor_content_start
                        .saturating_add(input_rows)
                        .saturating_add(visible_items)
                        .min(usize::from(u16::MAX)) as u16
                ),
                Clear(ClearType::CurrentLine),
                Print(clip_width(&theme::foreground("muted", &line), safe_width))
            )?;
        }
    }
    if footer_rows > 0 {
        let mut pwd = tabs[active_tab]
            .autocomplete_root
            .as_deref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "remote session".to_owned());
        if let Some(home) = env::var_os("HOME").map(PathBuf::from)
            && let Some(root) = tabs[active_tab].autocomplete_root.as_deref()
            && let Ok(relative) = root.strip_prefix(&home)
        {
            pwd = if relative.as_os_str().is_empty() {
                "~".to_owned()
            } else {
                format!("~/{}", relative.display())
            };
        }
        if let Some(branch) = &tabs[active_tab].git_branch {
            pwd = format!("{pwd} ({branch})");
        }
        if let Some(name) = &app.session_name {
            pwd = format!("{pwd} • {}", sanitize_single_line(name));
        }
        let usage = app.session_usage.unwrap_or_default();
        let mut stats_parts = Vec::new();
        if usage.input > 0 {
            stats_parts.push(format!("↑{}", format_token_count(usage.input)));
        }
        if usage.output > 0 {
            stats_parts.push(format!("↓{}", format_token_count(usage.output)));
        }
        if usage.cache_read > 0 {
            stats_parts.push(format!("R{}", format_token_count(usage.cache_read)));
        }
        if usage.cache_write > 0 {
            stats_parts.push(format!("W{}", format_token_count(usage.cache_write)));
        }
        if (usage.cache_read > 0 || usage.cache_write > 0)
            && let Some(rate) = app.last_cache_hit_rate
        {
            stats_parts.push(format!("CH{rate:.1}%"));
        }
        if usage.cost > 0.0 {
            stats_parts.push(format!("${:.3}", usage.cost));
        }
        let window = app.context_window.unwrap_or(0);
        let auto = if app.auto_compaction_enabled {
            " (auto)"
        } else {
            ""
        };
        let context_display = match (app.context_percent, window) {
            (Some(percent), window) if window > 0 => {
                format!("{percent:.1}%/{}{auto}", format_token_count(window))
            }
            (None, window) if window > 0 => format!("?/{}{auto}", format_token_count(window)),
            _ => format!("?/?{auto}"),
        };
        let context_color = match app.context_percent {
            Some(percent) if percent > 90.0 => "error",
            Some(percent) if percent > 70.0 => "warning",
            _ => "muted",
        };
        stats_parts.push(theme::foreground(context_color, &context_display));
        let mut stats_left = stats_parts.join(" ");
        let mut stats_left_width = display_width(&stats_left);
        if stats_left_width > safe_width {
            stats_left = truncate_to_width(&stats_left, safe_width, "...", false);
            stats_left_width = display_width(&stats_left);
        }
        let model_right = footer_model_right(app, stats_left_width, safe_width);
        let model_width = display_width(&model_right);
        let min_padding = 2;
        let remainder = if stats_left_width + min_padding + model_width <= safe_width {
            let padding = " ".repeat(safe_width - stats_left_width - model_width);
            format!("{padding}{model_right}")
        } else {
            let available = safe_width.saturating_sub(stats_left_width + min_padding);
            if available > 0 {
                let truncated = truncate_to_width(&model_right, available, "", false);
                let truncated_width = display_width(&truncated);
                let padding =
                    " ".repeat(safe_width.saturating_sub(stats_left_width + truncated_width));
                format!("{padding}{truncated}")
            } else {
                String::new()
            }
        };
        let stats_line = format!(
            "{}{}",
            theme::foreground("dim", &stats_left),
            theme::foreground("dim", &remainder)
        );
        let footer_lines = if footer_rows >= 2 {
            vec![
                theme::foreground("dim", &truncate_to_width(&pwd, safe_width, "...", false)),
                stats_line,
            ]
        } else {
            vec![stats_line]
        };
        for (offset, line) in footer_lines.iter().enumerate() {
            queue!(
                stdout,
                MoveTo(
                    0,
                    footer_start_row
                        .saturating_add(offset)
                        .min(usize::from(u16::MAX)) as u16
                ),
                Clear(ClearType::CurrentLine),
                Print(clip_width(line, safe_width))
            )?;
        }
    }
    stdout.flush().context("draw TUI")?;
    Ok((tool_detail_rows, tab_hits))
}

#[derive(Clone, Copy)]
enum TranscriptMarkerKind {
    Tool,
    MarkdownStart,
    MarkdownEnd,
    ThemeStyle,
    ThinkingStart,
    ThinkingEnd,
}

fn append_transcript_segment(
    output: &mut String,
    text: &str,
    markdown_enabled: bool,
    layout: &mut MarkdownLayout,
    width: usize,
) {
    if markdown_enabled {
        append_markdown_layout(output, text, layout, width);
    } else {
        output.push_str(text);
    }
}

#[derive(Clone)]
struct MarkdownReference {
    destination: String,
}

#[derive(Default)]
struct MarkdownLayout {
    fence: Option<MarkdownFenceLayout>,
    width: usize,
    references: BTreeMap<String, MarkdownReference>,
    lists: Vec<MarkdownListLevel>,
    in_html_comment: bool,
}

struct MarkdownFenceLayout {
    character: char,
    minimum_length: usize,
    language: String,
    in_block_comment: bool,
}

struct MarkdownListLevel {
    indent: usize,
    depth: usize,
    ordered: bool,
    next_number: u64,
    marker_width: usize,
}

struct MarkdownListMarker<'a> {
    indent: usize,
    ordered: bool,
    number: u64,
    task: Option<bool>,
    content: &'a str,
}

struct MarkdownInlineContext<'a> {
    references: &'a BTreeMap<String, MarkdownReference>,
    hyperlinks: bool,
}

fn push_markdown_line(output: &mut String, line: &str, has_newline: bool) {
    output.push_str(line);
    if has_newline {
        output.push('\n');
    }
}

fn push_markdown_lines(output: &mut String, lines: &[String], final_newline: bool) {
    for (index, line) in lines.iter().enumerate() {
        output.push_str(line);
        if index + 1 < lines.len() || final_newline {
            output.push('\n');
        }
    }
}

fn add_markdown_block_spacing(output: &mut String, last_was_paragraph: &mut bool) {
    if *last_was_paragraph && !output.is_empty() && !output.ends_with("\n\n") {
        output.push('\n');
    }
    *last_was_paragraph = false;
}

fn append_markdown_layout(
    output: &mut String,
    text: &str,
    layout: &mut MarkdownLayout,
    width: usize,
) {
    layout.width = width.max(1);
    let normalized = text.replace('\t', "   ");
    let lines = normalized.split('\n').collect::<Vec<_>>();
    let definitions = collect_markdown_references(&lines, layout);
    let mut index = 0;
    let mut last_was_paragraph = false;
    while index < lines.len() {
        let line = lines[index];
        if index + 1 == lines.len() && line.is_empty() && normalized.ends_with('\n') {
            break;
        }
        let has_newline = index + 1 < lines.len();

        if layout.in_html_comment {
            if let Some(end) = line.find("-->") {
                layout.in_html_comment = false;
                let rest = line[end + 3..].trim();
                if !rest.is_empty() {
                    push_markdown_line(
                        output,
                        &render_inline_markdown_with_context(
                            rest,
                            INLINE_TEXT,
                            &layout_context(layout),
                        ),
                        has_newline,
                    );
                }
            }
            index += 1;
            continue;
        }

        if layout.fence.is_some() {
            let (character, minimum_length, language) = {
                let fence = layout.fence.as_ref().expect("fence exists");
                (
                    fence.character,
                    fence.minimum_length,
                    fence.language.clone(),
                )
            };
            if is_closing_fence(line, character, minimum_length) {
                layout.fence = None;
                push_markdown_line(
                    output,
                    &theme::foreground("mdCodeBlockBorder", "```"),
                    has_newline,
                );
                if index + 1 < lines.len() && !lines[index + 1].is_empty() {
                    push_markdown_line(output, "", true);
                }
                index += 1;
                continue;
            }
            if index + 1 == lines.len()
                && !normalized.ends_with('\n')
                && is_partial_closing_fence_prefix(line, character, minimum_length)
            {
                index += 1;
                continue;
            }
            let highlighted = {
                let fence = layout.fence.as_mut().expect("fence exists");
                highlight_code_line(line, &language, &mut fence.in_block_comment)
            };
            push_markdown_line(output, &format!("  {highlighted}"), has_newline);
            index += 1;
            continue;
        }

        if let Some((fence_char, fence_len, language)) = parse_markdown_fence(line) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            let opening = format!("```{language}");
            push_markdown_line(
                output,
                &theme::foreground("mdCodeBlockBorder", &opening),
                has_newline,
            );
            layout.lists.clear();
            layout.fence = Some(MarkdownFenceLayout {
                character: fence_char,
                minimum_length: fence_len,
                language: language
                    .split(|character: char| character.is_whitespace() || character == ',')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
                in_block_comment: false,
            });
            index += 1;
            continue;
        }

        let trimmed_line = line.trim_start();
        let latex_opening = if trimmed_line.starts_with("$$") {
            Some(("$$", "$$"))
        } else if trimmed_line.starts_with("\\[") {
            Some(("\\[", "\\]"))
        } else {
            None
        };
        if let Some((opening, closing)) = latex_opening {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            let opening_offset = line.find(opening).unwrap_or(0) + opening.len();
            let closed_on_line = line[opening_offset..].contains(closing);
            let mut end_index = index;
            if !closed_on_line {
                end_index = index + 1;
                while end_index < lines.len() {
                    if lines[end_index].contains(closing) {
                        break;
                    }
                    end_index += 1;
                }
                end_index = end_index.min(lines.len() - 1);
            }
            layout.lists.clear();
            for line_index in index..=end_index {
                let line_has_newline = line_index + 1 < lines.len();
                push_markdown_line(output, lines[line_index].trim_end(), line_has_newline);
            }
            index = end_index + 1;
            continue;
        }

        if is_markdown_html_block_start(line) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            layout.lists.clear();
            let mut end_index = index;
            while end_index + 1 < lines.len() && !lines[end_index + 1].trim().is_empty() {
                end_index += 1;
            }
            for line_index in index..=end_index {
                let content = strip_inline_html_comments(lines[line_index]);
                if content.trim().is_empty() {
                    continue;
                }
                let line_has_newline = line_index + 1 < lines.len();
                push_markdown_line(output, content.trim_end(), line_has_newline);
            }
            index = end_index + 1;
            continue;
        }

        if definitions[index] {
            if index + 1 < lines.len() && lines[index + 1].is_empty() {
                index += 1;
            }
            index += 1;
            continue;
        }

        if let Some((table, consumed)) = parse_markdown_table(&lines, index) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            layout.lists.clear();
            let context = layout_context(layout);
            let rendered = render_markdown_table(&table, layout.width, &context);
            let last_source_line = index + consumed - 1;
            let last_has_newline = last_source_line + 1 < lines.len();
            let add_blank = lines
                .get(last_source_line + 1)
                .is_some_and(|line| !line.is_empty());
            push_markdown_lines(output, &rendered, last_has_newline);
            if add_blank {
                push_markdown_line(output, "", true);
            }
            index += consumed;
            continue;
        }

        if let Some((level, heading)) = markdown_heading(line) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            layout.lists.clear();
            let mut style = INLINE_HEADING | INLINE_TEXT | INLINE_BOLD;
            if level == 1 {
                style |= INLINE_UNDERLINE;
            }
            let styled_text = if level >= 3 {
                format!("{} {heading}", "#".repeat(level))
            } else {
                heading.to_owned()
            };
            let rendered =
                render_inline_markdown_with_context(&styled_text, style, &layout_context(layout));
            push_markdown_line(output, &rendered, has_newline);
            if index + 1 < lines.len() && !lines[index + 1].is_empty() {
                push_markdown_line(output, "", true);
            }
            index += 1;
            continue;
        }

        if let Some((depth, inner)) = parse_markdown_quote_line(line) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            layout.lists.clear();
            let context = layout_context(layout);
            let content_width = layout.width.saturating_sub(2 * depth).max(1);
            let content_lines = render_quoted_markdown(inner, content_width, &context);
            let prefix = format!("{} ", theme::foreground("mdQuoteBorder", "│")).repeat(depth);
            let rendered = content_lines
                .into_iter()
                .map(|content| format!("{prefix}{content}"))
                .collect::<Vec<_>>();
            push_markdown_lines(output, &rendered, has_newline);
            index += 1;
            continue;
        }

        if let Some(marker) = parse_markdown_list_marker(line) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            let rendered = render_markdown_list_item(marker, layout);
            push_markdown_lines(output, &rendered, has_newline);
            index += 1;
            continue;
        }

        if !layout.lists.is_empty() && !line.trim().is_empty() && line.starts_with(' ') {
            let level = layout.lists.last().expect("list level exists");
            let prefix = format!(
                "{}{}",
                "    ".repeat(level.depth),
                " ".repeat(level.marker_width)
            );
            let content_width = layout.width.saturating_sub(display_width(&prefix)).max(1);
            let rendered = render_inline_markdown_with_context(
                line.trim_start(),
                INLINE_TEXT,
                &layout_context(layout),
            );
            let wrapped = wrap_text(&rendered, content_width);
            let rendered = wrapped
                .into_iter()
                .map(|content| format!("{prefix}{content}"))
                .collect::<Vec<_>>();
            push_markdown_lines(output, &rendered, has_newline);
            index += 1;
            continue;
        }

        layout.lists.clear();

        let trimmed = line.trim_start();
        if let Some(comment_start) = trimmed.find("<!--")
            && trimmed[..comment_start].trim().is_empty()
        {
            if let Some(end) = trimmed[comment_start + 4..].find("-->") {
                let rest = trimmed[comment_start + 4 + end + 3..].trim();
                if rest.is_empty() {
                    if index + 1 < lines.len() && lines[index + 1].is_empty() {
                        index += 1;
                    }
                    index += 1;
                    continue;
                }
            } else {
                layout.in_html_comment = true;
                index += 1;
                continue;
            }
        }

        if is_markdown_rule(line) {
            add_markdown_block_spacing(output, &mut last_was_paragraph);
            push_markdown_line(
                output,
                &theme::foreground("mdHr", &"─".repeat(layout.width.min(80))),
                has_newline,
            );
            if index + 1 < lines.len() && !lines[index + 1].is_empty() {
                push_markdown_line(output, "", true);
            }
            index += 1;
            continue;
        }

        if line.is_empty() {
            last_was_paragraph = false;
            if has_newline {
                output.push('\n');
            }
            index += 1;
            continue;
        }

        let rendered =
            render_inline_markdown_with_context(trimmed, INLINE_TEXT, &layout_context(layout));
        push_markdown_line(output, &rendered, has_newline);
        last_was_paragraph = true;
        index += 1;
    }
}

fn layout_context(layout: &MarkdownLayout) -> MarkdownInlineContext<'_> {
    MarkdownInlineContext {
        references: &layout.references,
        hyperlinks: terminal_supports_hyperlinks(),
    }
}

fn close_markdown_layout(output: &mut String, layout: &MarkdownLayout) {
    if layout.fence.is_some() {
        if !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&theme::foreground("mdCodeBlockBorder", "```"));
    }
}

fn is_markdown_html_block_start(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("<!--")
        || trimmed.starts_with("<!DOCTYPE")
        || trimmed.starts_with("<?")
        || trimmed.starts_with("<![CDATA[")
    {
        return true;
    }
    let Some(rest) = trimmed.strip_prefix('<') else {
        return false;
    };
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let tag = rest
        .chars()
        .take_while(|character| character.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        tag.as_str(),
        "address"
            | "article"
            | "aside"
            | "base"
            | "basefont"
            | "blockquote"
            | "body"
            | "caption"
            | "center"
            | "col"
            | "colgroup"
            | "dd"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "frame"
            | "frameset"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "header"
            | "hr"
            | "html"
            | "iframe"
            | "legend"
            | "li"
            | "link"
            | "main"
            | "menu"
            | "menuitem"
            | "nav"
            | "noframes"
            | "ol"
            | "optgroup"
            | "option"
            | "p"
            | "param"
            | "search"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "title"
            | "tr"
            | "track"
            | "ul"
    )
}

fn strip_inline_html_comments(line: &str) -> String {
    let mut output = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find("<!--") {
        output.push_str(&rest[..start]);
        if let Some(end) = rest[start + 4..].find("-->") {
            rest = &rest[start + 4 + end + 3..];
        } else {
            rest = "";
            break;
        }
    }
    output.push_str(rest);
    output
}

fn parse_reference_definition(line: &str) -> Option<(String, String)> {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return None;
    }
    let rest = line.get(indentation..)?;
    let rest = rest.strip_prefix('[')?;
    let closing = rest.find(']')?;
    let label = &rest[..closing];
    if label.is_empty() {
        return None;
    }
    let after_label = rest[closing + 1..].strip_prefix(':')?;
    let destination = after_label.trim_start();
    if destination.is_empty() {
        return None;
    }
    let destination = if let Some(rest) = destination.strip_prefix('<') {
        let end = rest.find('>')?;
        &rest[..end]
    } else {
        destination
            .split(|character: char| character.is_whitespace())
            .next()
            .unwrap_or_default()
    };
    if destination.is_empty() {
        return None;
    }
    Some((
        normalize_reference_label(label),
        unescape_markdown(destination),
    ))
}

fn normalize_reference_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn collect_markdown_references(lines: &[&str], layout: &mut MarkdownLayout) -> Vec<bool> {
    let mut definitions = vec![false; lines.len()];
    let mut fence: Option<(char, usize)> = None;
    for (index, line) in lines.iter().enumerate() {
        if let Some((character, minimum_length)) = fence {
            if is_closing_fence(line, character, minimum_length) {
                fence = None;
            }
            continue;
        }
        if let Some((character, minimum_length, _)) = parse_markdown_fence(line) {
            fence = Some((character, minimum_length));
            continue;
        }
        if let Some((label, destination)) = parse_reference_definition(line) {
            layout
                .references
                .entry(label)
                .or_insert(MarkdownReference { destination });
            definitions[index] = true;
        }
    }
    definitions
}

fn parse_markdown_quote_line(line: &str) -> Option<(usize, &str)> {
    let mut cursor = 0;
    let mut depth = 0;
    loop {
        let spaces = line[cursor..]
            .bytes()
            .take_while(|byte| *byte == b' ')
            .count()
            .min(3);
        let marker = cursor + spaces;
        if line.as_bytes().get(marker) != Some(&b'>') {
            break;
        }
        depth += 1;
        cursor = marker + 1;
        if line.as_bytes().get(cursor) == Some(&b' ') {
            cursor += 1;
        }
    }
    (depth > 0).then(|| (depth, &line[cursor..]))
}

fn parse_markdown_list_marker(line: &str) -> Option<MarkdownListMarker<'_>> {
    let indent = line.bytes().take_while(|byte| *byte == b' ').count();
    let rest = &line[indent..];
    let bytes = rest.as_bytes();
    let unordered = (bytes.len() >= 2
        && matches!(bytes[0], b'-' | b'+' | b'*')
        && (bytes[1] == b' ' || bytes[1] == b'\t'))
        || (bytes.len() == 1 && matches!(bytes[0], b'-' | b'+' | b'*'));
    let (ordered, number, marker_end) = if unordered {
        (false, 1, 1)
    } else {
        let digits = bytes
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        let delimiter = bytes.get(digits).copied();
        if digits == 0
            || digits > 9
            || !matches!(delimiter, Some(b'.') | Some(b')'))
            || !bytes
                .get(digits + 1)
                .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
        {
            return None;
        }
        let number = rest[..digits].parse::<u64>().ok()?;
        (true, number, digits + 1)
    };
    let mut content = rest[marker_end..].trim_start_matches([' ', '\t']);
    let mut task = None;
    if let Some(rest) = content
        .strip_prefix("[x]")
        .or_else(|| content.strip_prefix("[X]"))
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
    {
        task = Some(true);
        content = rest.trim_start_matches([' ', '\t']);
    } else if let Some(rest) = content.strip_prefix("[ ]")
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
    {
        task = Some(false);
        content = rest.trim_start_matches([' ', '\t']);
    }
    Some(MarkdownListMarker {
        indent,
        ordered,
        number,
        task,
        content,
    })
}

fn update_markdown_list_stack(
    layout: &mut MarkdownLayout,
    indent: usize,
    ordered: bool,
    start_number: u64,
) -> (usize, u64) {
    while layout
        .lists
        .last()
        .is_some_and(|level| indent < level.indent)
    {
        layout.lists.pop();
    }
    let marker_width = if ordered {
        start_number.to_string().len() + 2
    } else {
        2
    };
    match layout.lists.last() {
        None => layout.lists.push(MarkdownListLevel {
            indent,
            depth: 0,
            ordered,
            next_number: start_number,
            marker_width,
        }),
        Some(level) if indent > level.indent => {
            let depth = level.depth + 1;
            layout.lists.push(MarkdownListLevel {
                indent,
                depth,
                ordered,
                next_number: start_number,
                marker_width,
            });
        }
        Some(level) if indent == level.indent && level.ordered != ordered => {
            let depth = level.depth;
            *layout.lists.last_mut().expect("list level exists") = MarkdownListLevel {
                indent,
                depth,
                ordered,
                next_number: start_number,
                marker_width,
            };
        }
        Some(_) => {}
    }
    let level = layout.lists.last_mut().expect("list level exists");
    let number = level.next_number;
    level.next_number = number.saturating_add(1);
    (level.depth, number)
}

fn render_markdown_list_item(
    marker: MarkdownListMarker<'_>,
    layout: &mut MarkdownLayout,
) -> Vec<String> {
    let (depth, number) =
        update_markdown_list_stack(layout, marker.indent, marker.ordered, marker.number);
    let bullet = if marker.ordered {
        format!("{number}. ")
    } else {
        "- ".to_owned()
    };
    let task = marker.task.map(|checked| {
        if checked {
            "[x] ".to_owned()
        } else {
            "[ ] ".to_owned()
        }
    });
    let marker_text = format!("{bullet}{}", task.as_deref().unwrap_or_default());
    let marker_width = display_width(&marker_text);
    if let Some(level) = layout.lists.last_mut() {
        level.marker_width = marker_width;
    }
    let indent = "    ".repeat(depth);
    let first_prefix = format!(
        "{indent}{}",
        theme::foreground("mdListBullet", &marker_text)
    );
    let continuation_prefix = format!("{indent}{}", " ".repeat(marker_width));
    let content_width = layout
        .width
        .saturating_sub(display_width(&first_prefix))
        .max(1);
    let rendered =
        render_inline_markdown_with_context(marker.content, INLINE_TEXT, &layout_context(layout));
    let wrapped = wrap_text(&rendered, content_width);
    let mut lines = Vec::new();
    for (index, content) in wrapped.into_iter().enumerate() {
        if index == 0 {
            lines.push(format!("{first_prefix}{content}"));
        } else {
            lines.push(format!("{continuation_prefix}{content}"));
        }
    }
    if lines.is_empty() {
        lines.push(first_prefix);
    }
    lines
}

fn render_quoted_markdown(
    inner: &str,
    width: usize,
    context: &MarkdownInlineContext<'_>,
) -> Vec<String> {
    if let Some(marker) = parse_markdown_list_marker(inner) {
        let bullet = if marker.ordered {
            format!("{}. ", marker.number)
        } else {
            "- ".to_owned()
        };
        let task = marker.task.map(|checked| {
            if checked {
                "[x] ".to_owned()
            } else {
                "[ ] ".to_owned()
            }
        });
        let marker_text = format!("{bullet}{}", task.as_deref().unwrap_or_default());
        let prefix = theme::foreground("mdListBullet", &marker_text);
        let content_width = width.saturating_sub(display_width(&prefix)).max(1);
        let rendered = render_inline_markdown_with_context(
            marker.content,
            INLINE_QUOTE | INLINE_ITALIC | INLINE_TEXT,
            context,
        );
        return wrap_text(&rendered, content_width)
            .into_iter()
            .enumerate()
            .map(|(index, content)| {
                if index == 0 {
                    format!("{prefix}{content}")
                } else {
                    format!("{}{content}", " ".repeat(display_width(&marker_text)))
                }
            })
            .collect();
    }
    if let Some((level, heading)) = markdown_heading(inner) {
        let mut style = INLINE_HEADING | INLINE_TEXT | INLINE_BOLD;
        if level == 1 {
            style |= INLINE_UNDERLINE;
        }
        let styled_text = if level >= 3 {
            format!("{} {heading}", "#".repeat(level))
        } else {
            heading.to_owned()
        };
        let rendered = render_inline_markdown_with_context(&styled_text, style, context);
        return wrap_text(&rendered, width);
    }
    if inner.is_empty() {
        return vec![String::new()];
    }
    let rendered = render_inline_markdown_with_context(
        inner,
        INLINE_QUOTE | INLINE_ITALIC | INLINE_TEXT,
        context,
    );
    wrap_text(&rendered, width)
}

fn is_table_delimiter(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix('|').unwrap_or(trimmed);
    let cells = trimmed.split('|').collect::<Vec<_>>();
    if cells.is_empty() {
        return false;
    }
    cells.iter().all(|cell| {
        let cell = cell.trim();
        let cell = cell.strip_prefix(':').unwrap_or(cell);
        let cell = cell.strip_suffix(':').unwrap_or(cell);
        !cell.is_empty() && cell.chars().all(|character| character == '-')
    })
}

struct MarkdownTable {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
    raw: Vec<String>,
}

fn split_table_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut in_code = false;
    let mut escaped = false;
    let mut ending_pipe = false;
    for character in trimmed.chars() {
        if escaped {
            if character == '|' {
                current.push('|');
            } else {
                current.push('\\');
                current.push(character);
            }
            escaped = false;
            ending_pipe = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if character == '`' {
            in_code = !in_code;
        }
        if character == '|' && !in_code {
            cells.push(current.trim().to_owned());
            current.clear();
            ending_pipe = true;
        } else {
            current.push(character);
            ending_pipe = false;
        }
    }
    if escaped {
        current.push('\\');
    }
    if !ending_pipe || !current.trim().is_empty() {
        cells.push(current.trim().to_owned());
    }
    cells
}

fn parse_markdown_table(lines: &[&str], start: usize) -> Option<(MarkdownTable, usize)> {
    if start + 1 >= lines.len() || !is_table_delimiter(lines[start + 1]) {
        return None;
    }
    if !lines[start + 1].contains('|') && !lines[start].contains('|') {
        return None;
    }
    let header = split_table_row(lines[start]);
    if header.is_empty() {
        return None;
    }
    let mut rows = Vec::new();
    let mut raw = vec![lines[start].to_owned(), lines[start + 1].to_owned()];
    let mut index = start + 2;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty()
            || parse_markdown_fence(line).is_some()
            || markdown_heading(line).is_some()
            || is_markdown_rule(line)
            || parse_markdown_quote_line(line).is_some()
            || parse_markdown_list_marker(line).is_some()
            || !line.contains('|')
        {
            break;
        }
        let mut row = split_table_row(line);
        row.resize(header.len(), String::new());
        rows.push(row);
        raw.push(line.to_owned());
        index += 1;
    }
    Some((MarkdownTable { header, rows, raw }, index - start))
}

fn longest_word_width(text: &str, maximum: usize) -> usize {
    text.split_whitespace()
        .map(display_width)
        .max()
        .unwrap_or(0)
        .min(maximum)
}

fn render_markdown_table(
    table: &MarkdownTable,
    width: usize,
    context: &MarkdownInlineContext<'_>,
) -> Vec<String> {
    let columns = table.header.len();
    if columns == 0 {
        return Vec::new();
    }
    let border_overhead = 3 * columns + 1;
    let available_for_cells = width.saturating_sub(border_overhead);
    if available_for_cells < columns {
        return table
            .raw
            .iter()
            .flat_map(|line| wrap_text(line, width))
            .collect();
    }
    let rendered_header = table
        .header
        .iter()
        .map(|cell| render_inline_markdown_with_context(cell, INLINE_TEXT, context))
        .collect::<Vec<_>>();
    let rendered_rows = table
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| render_inline_markdown_with_context(cell, INLINE_TEXT, context))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    let mut natural_widths = vec![0usize; columns];
    let mut minimum_word_widths = vec![1usize; columns];
    for (index, cell) in rendered_header.iter().enumerate() {
        natural_widths[index] = display_width(cell);
        minimum_word_widths[index] = longest_word_width(cell, 30).max(1);
    }
    for row in &rendered_rows {
        for (index, cell) in row.iter().enumerate() {
            natural_widths[index] = natural_widths[index].max(display_width(cell));
            minimum_word_widths[index] =
                minimum_word_widths[index].max(longest_word_width(cell, 30).max(1));
        }
    }

    let mut minimum_widths = minimum_word_widths.clone();
    let mut minimum_cells_width = minimum_widths.iter().sum::<usize>();
    if minimum_cells_width > available_for_cells {
        minimum_widths = vec![1usize; columns];
        let remaining = available_for_cells.saturating_sub(columns);
        if remaining > 0 {
            let total_weight = minimum_word_widths
                .iter()
                .map(|width| width.saturating_sub(1))
                .sum::<usize>();
            let growth = minimum_word_widths
                .iter()
                .map(|width| {
                    let weight = width.saturating_sub(1);
                    (weight * remaining).checked_div(total_weight).unwrap_or(0)
                })
                .collect::<Vec<_>>();
            for (index, width) in minimum_widths.iter_mut().enumerate() {
                *width += growth[index];
            }
            let allocated = growth.iter().sum::<usize>();
            let mut leftover = remaining.saturating_sub(allocated);
            for width in &mut minimum_widths {
                if leftover == 0 {
                    break;
                }
                *width += 1;
                leftover -= 1;
            }
        }
        minimum_cells_width = minimum_widths.iter().sum::<usize>();
    }

    let total_natural_width = natural_widths.iter().sum::<usize>() + border_overhead;
    let column_widths = if total_natural_width <= width {
        natural_widths
            .iter()
            .enumerate()
            .map(|(index, width)| (*width).max(minimum_widths[index]))
            .collect::<Vec<_>>()
    } else {
        let total_grow_potential = natural_widths
            .iter()
            .enumerate()
            .map(|(index, width)| width.saturating_sub(minimum_widths[index]))
            .sum::<usize>();
        let extra_width = available_for_cells.saturating_sub(minimum_cells_width);
        let mut widths = minimum_widths
            .iter()
            .enumerate()
            .map(|(index, minimum)| {
                let natural = natural_widths[index];
                let delta = natural.saturating_sub(*minimum);
                let grow = (delta * extra_width)
                    .checked_div(total_grow_potential)
                    .unwrap_or(0);
                minimum + grow
            })
            .collect::<Vec<_>>();
        let allocated = widths.iter().sum::<usize>();
        let mut remaining = available_for_cells.saturating_sub(allocated);
        while remaining > 0 {
            let mut grew = false;
            for (index, width) in widths.iter_mut().enumerate() {
                if remaining == 0 {
                    break;
                }
                if *width < natural_widths[index] {
                    *width += 1;
                    remaining -= 1;
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        widths
    };

    let mut lines = Vec::new();
    let top = column_widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┬─");
    lines.push(theme::foreground(
        "mdCodeBlockBorder",
        &format!("┌─{top}─┐"),
    ));
    let header_cells = rendered_header
        .iter()
        .enumerate()
        .map(|(index, cell)| wrap_text(cell, column_widths[index]))
        .collect::<Vec<_>>();
    let header_lines = header_cells.iter().map(Vec::len).max().unwrap_or(1);
    for line_index in 0..header_lines {
        let parts = header_cells
            .iter()
            .enumerate()
            .map(|(index, cell_lines)| {
                let text = cell_lines.get(line_index).map_or("", String::as_str);
                let padded = format!(
                    "{text}{}",
                    " ".repeat(column_widths[index].saturating_sub(display_width(text)))
                );
                format!("\x1b[1m{padded}\x1b[22m")
            })
            .collect::<Vec<_>>();
        lines.push(format!("│ {} │", parts.join(" │ ")));
    }
    let separator = column_widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┼─");
    lines.push(theme::foreground(
        "mdCodeBlockBorder",
        &format!("├─{separator}─┤"),
    ));
    for (row_index, row) in rendered_rows.iter().enumerate() {
        let cells = row
            .iter()
            .enumerate()
            .map(|(index, cell)| wrap_text(cell, column_widths[index]))
            .collect::<Vec<_>>();
        let row_lines = cells.iter().map(Vec::len).max().unwrap_or(1);
        for line_index in 0..row_lines {
            let parts = cells
                .iter()
                .enumerate()
                .map(|(index, cell_lines)| {
                    let text = cell_lines.get(line_index).map_or("", String::as_str);
                    format!(
                        "{text}{}",
                        " ".repeat(column_widths[index].saturating_sub(display_width(text)))
                    )
                })
                .collect::<Vec<_>>();
            lines.push(format!("│ {} │", parts.join(" │ ")));
        }
        if row_index + 1 < rendered_rows.len() {
            lines.push(theme::foreground(
                "mdCodeBlockBorder",
                &format!("├─{separator}─┤"),
            ));
        }
    }
    let bottom = column_widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┴─");
    lines.push(theme::foreground(
        "mdCodeBlockBorder",
        &format!("└─{bottom}─┘"),
    ));
    lines
}

fn highlight_code_line(line: &str, language: &str, in_block_comment: &mut bool) -> String {
    let supported = matches!(
        language,
        "rust"
            | "rs"
            | "javascript"
            | "js"
            | "jsx"
            | "typescript"
            | "ts"
            | "tsx"
            | "python"
            | "py"
            | "json"
            | "jsonc"
            | "bash"
            | "sh"
            | "shell"
            | "zsh"
            | "go"
            | "toml"
            | "yaml"
            | "yml"
    );
    if !supported {
        return theme::foreground("mdCodeBlock", line);
    }

    let hash_comments = matches!(
        language,
        "python" | "py" | "bash" | "sh" | "shell" | "zsh" | "toml" | "yaml" | "yml"
    );
    let slash_comments = matches!(
        language,
        "rust" | "rs" | "javascript" | "js" | "jsx" | "typescript" | "ts" | "tsx" | "jsonc" | "go"
    );
    let mut output = String::with_capacity(line.len() + 32);
    let mut cursor = 0;

    while cursor < line.len() {
        let rest = &line[cursor..];
        if *in_block_comment {
            if let Some(end) = rest.find("*/") {
                let token_end = cursor + end + 2;
                append_code_color(&mut output, &line[cursor..token_end], "syntaxComment");
                cursor = token_end;
                *in_block_comment = false;
            } else {
                append_code_color(&mut output, rest, "syntaxComment");
                break;
            }
            continue;
        }

        if (slash_comments && rest.starts_with("//")) || (hash_comments && rest.starts_with('#')) {
            append_code_color(&mut output, rest, "syntaxComment");
            break;
        }

        if slash_comments && rest.starts_with("/*") {
            if let Some(end) = rest[2..].find("*/") {
                let token_end = cursor + 2 + end + 2;
                append_code_color(&mut output, &line[cursor..token_end], "syntaxComment");
                cursor = token_end;
            } else {
                append_code_color(&mut output, rest, "syntaxComment");
                *in_block_comment = true;
                break;
            }
            continue;
        }

        let character = rest
            .chars()
            .next()
            .expect("cursor points to a non-empty code suffix");
        if matches!(character, '\'' | '"' | '`') {
            let end = code_string_end(line, cursor, character);
            append_code_color(&mut output, &line[cursor..end], "syntaxString");
            cursor = end;
            continue;
        }
        if character.is_ascii_digit() {
            let end = cursor
                + rest
                    .char_indices()
                    .take_while(|(_, character)| {
                        character.is_ascii_alphanumeric() || matches!(*character, '_' | '.')
                    })
                    .map(|(_, character)| character.len_utf8())
                    .sum::<usize>();
            append_code_color(&mut output, &line[cursor..end], "syntaxNumber");
            cursor = end;
            continue;
        }
        if character == '_' || character.is_alphabetic() {
            let end = cursor
                + rest
                    .char_indices()
                    .take_while(|(_, character)| *character == '_' || character.is_alphanumeric())
                    .map(|(_, character)| character.len_utf8())
                    .sum::<usize>();
            let token = &line[cursor..end];
            let color = if code_literal(language, token) {
                "syntaxNumber"
            } else if code_keyword(language, token) {
                "syntaxKeyword"
            } else if token.chars().next().is_some_and(char::is_uppercase) {
                "syntaxType"
            } else {
                let suffix = rest[end - cursor..].trim_start();
                if suffix.starts_with('(') {
                    "syntaxFunction"
                } else {
                    "syntaxVariable"
                }
            };
            append_code_color(&mut output, token, color);
            cursor = end;
            continue;
        }

        if matches!(
            character,
            '=' | '+' | '-' | '*' | '/' | '%' | '!' | '<' | '>' | '&' | '|' | '^' | '~'
        ) {
            append_code_color(&mut output, &character.to_string(), "syntaxOperator");
        } else if character.is_ascii_punctuation() {
            append_code_color(&mut output, &character.to_string(), "syntaxPunctuation");
        } else {
            append_code_color(&mut output, &character.to_string(), "mdCodeBlock");
        }
        cursor += character.len_utf8();
    }

    output
}

fn code_string_end(line: &str, start: usize, delimiter: char) -> usize {
    let mut escaped = false;
    for (offset, character) in line[start + delimiter.len_utf8()..].char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == delimiter {
            return start + delimiter.len_utf8() + offset + character.len_utf8();
        }
    }
    line.len()
}

fn code_keyword(language: &str, token: &str) -> bool {
    let words: &[&str] = match language {
        "rust" | "rs" => &[
            "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
            "extern", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
            "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait",
            "type", "unsafe", "use", "where", "while",
        ],
        "javascript" | "js" | "jsx" | "typescript" | "ts" | "tsx" => &[
            "async",
            "await",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "default",
            "delete",
            "do",
            "else",
            "export",
            "extends",
            "finally",
            "for",
            "from",
            "function",
            "if",
            "import",
            "in",
            "instanceof",
            "let",
            "new",
            "of",
            "return",
            "super",
            "switch",
            "this",
            "throw",
            "try",
            "typeof",
            "var",
            "void",
            "while",
            "yield",
        ],
        "python" | "py" => &[
            "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
            "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in",
            "is", "lambda", "match", "nonlocal", "not", "or", "pass", "raise", "return", "try",
            "while", "with", "yield",
        ],
        "json" | "jsonc" => &[],
        "bash" | "sh" | "shell" | "zsh" => &[
            "case", "do", "done", "elif", "else", "esac", "fi", "for", "function", "if", "in",
            "select", "then", "until", "while",
        ],
        "go" => &[
            "break",
            "case",
            "chan",
            "const",
            "continue",
            "default",
            "defer",
            "else",
            "fallthrough",
            "for",
            "func",
            "go",
            "goto",
            "if",
            "import",
            "interface",
            "map",
            "package",
            "range",
            "return",
            "select",
            "struct",
            "switch",
            "type",
            "var",
        ],
        "toml" | "yaml" | "yml" => &[],
        _ => &[],
    };
    words.contains(&token)
}

fn code_literal(language: &str, token: &str) -> bool {
    match language {
        "rust" | "rs" => matches!(token, "true" | "false"),
        "go" => matches!(token, "true" | "false" | "nil"),
        "javascript" | "js" | "jsx" | "typescript" | "ts" | "tsx" => {
            matches!(token, "true" | "false" | "null" | "undefined")
        }
        "python" | "py" => matches!(token, "True" | "False" | "None"),
        "json" | "jsonc" => matches!(token, "true" | "false" | "null"),
        "toml" => matches!(token, "true" | "false"),
        "yaml" | "yml" => matches!(
            token,
            "true" | "false" | "True" | "False" | "TRUE" | "FALSE" | "null" | "Null" | "NULL"
        ),
        _ => false,
    }
}

fn append_code_color(output: &mut String, text: &str, token: &str) {
    output.push_str(&theme::foreground(token, text));
}

fn parse_markdown_fence(line: &str) -> Option<(char, usize, &str)> {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return None;
    }
    let marker = line.get(indentation..)?;
    let fence_char = marker.chars().next()?;
    if !matches!(fence_char, '`' | '~') {
        return None;
    }
    let fence_len = marker.chars().take_while(|ch| *ch == fence_char).count();
    (fence_len >= 3).then(|| (fence_char, fence_len, marker[fence_len..].trim()))
}

fn is_closing_fence(line: &str, fence_char: char, minimum_len: usize) -> bool {
    let Some((candidate, length, trailing)) = parse_markdown_fence(line) else {
        return false;
    };
    candidate == fence_char && length >= minimum_len && trailing.is_empty()
}

fn is_partial_closing_fence_prefix(line: &str, fence_char: char, minimum_len: usize) -> bool {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return false;
    }
    let marker = &line[indentation..];
    let marker_len = marker.chars().count();
    marker_len > 0
        && marker_len < minimum_len
        && marker.chars().all(|character| character == fence_char)
}

const INLINE_BOLD: u16 = 1 << 0;
const INLINE_ITALIC: u16 = 1 << 1;
const INLINE_STRIKETHROUGH: u16 = 1 << 2;
const INLINE_CODE: u16 = 1 << 3;
const INLINE_LINK: u16 = 1 << 4;
const INLINE_HEADING: u16 = 1 << 5;
const INLINE_QUOTE: u16 = 1 << 6;
const INLINE_LINK_URL: u16 = 1 << 7;
const INLINE_TEXT: u16 = 1 << 8;
const INLINE_UNDERLINE: u16 = 1 << 9;

fn terminal_supports_hyperlinks() -> bool {
    match env::var("PI_HYPERLINKS").ok().as_deref() {
        Some("1") => return true,
        Some("0") => return false,
        _ => {}
    }
    let term_program = env::var("TERM_PROGRAM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let terminal_emulator = env::var("TERMINAL_EMULATOR")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let term = env::var("TERM").unwrap_or_default().to_ascii_lowercase();
    if env::var_os("TMUX").is_some() || term.starts_with("tmux") || term.starts_with("screen") {
        return false;
    }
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

fn render_inline_markdown_with_context(
    text: &str,
    style: u16,
    context: &MarkdownInlineContext<'_>,
) -> String {
    let mut rendered = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut drop_leading_space = false;

    while cursor < text.len() {
        let rest = &text[cursor..];

        if let Some(after) = rest.strip_prefix("<!--") {
            let end = after
                .find("-->")
                .map_or(text.len(), |end| cursor + 4 + end + 3);
            drop_leading_space = cursor == 0
                || text[..cursor]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            cursor = end;
            continue;
        }

        if rest.starts_with('<')
            && let Some((end, label, href)) = parse_markdown_autolink(text, cursor)
        {
            let rendered_label =
                render_inline_markdown_with_context(label, style | INLINE_LINK, context);
            append_inline_link(&mut rendered, &rendered_label, label, &href, style, context);
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        if rest.starts_with('<')
            && let Some(end) = rest.find('>')
        {
            append_inline_styled_text(&mut rendered, &rest[..=end], style);
            cursor += end + 1;
            drop_leading_space = false;
            continue;
        }

        if (rest.starts_with('$') || rest.starts_with("\\(") || rest.starts_with("\\["))
            && let Some(end) = parse_latex_span(text, cursor)
        {
            append_inline_styled_text(&mut rendered, &text[cursor..end], style);
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        if rest.starts_with('\\')
            && let Some(escaped) = rest[1..].chars().next()
            && is_markdown_escapable(escaped)
        {
            let escaped_text = &rest[1..1 + escaped.len_utf8()];
            append_inline_styled_text(&mut rendered, escaped_text, style);
            cursor += 1 + escaped.len_utf8();
            drop_leading_space = false;
            continue;
        }

        if rest.starts_with('`') {
            let delimiter_len = rest.bytes().take_while(|byte| *byte == b'`').count();
            if let Some((content_start, content_end, end)) =
                find_codespan(text, cursor, delimiter_len)
            {
                let mut content = &text[content_start..content_end];
                if content.starts_with(' ')
                    && content.ends_with(' ')
                    && content.chars().any(|character| character != ' ')
                {
                    content = &content[1..content.len() - 1];
                }
                append_inline_styled_text(&mut rendered, content, style | INLINE_CODE);
                cursor = end;
                drop_leading_space = false;
                continue;
            }
        }

        if rest.starts_with('[')
            && !is_markdown_image_start(text, cursor)
            && let Some((end, label_start, label_end, href)) = parse_markdown_link(text, cursor)
        {
            let label = &text[label_start..label_end];
            let rendered_label =
                render_inline_markdown_with_context(label, style | INLINE_LINK, context);
            append_inline_link(&mut rendered, &rendered_label, label, &href, style, context);
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        if rest.starts_with('[')
            && !is_markdown_image_start(text, cursor)
            && let Some((end, label_start, label_end, reference)) =
                parse_markdown_reference_link(text, cursor)
            && let Some(reference) = context
                .references
                .get(&normalize_reference_label(&reference))
        {
            let label = &text[label_start..label_end];
            let rendered_label =
                render_inline_markdown_with_context(label, style | INLINE_LINK, context);
            append_inline_link(
                &mut rendered,
                &rendered_label,
                label,
                &reference.destination,
                style,
                context,
            );
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        if style & INLINE_LINK == 0
            && let Some((end, label, href)) = parse_markdown_bare_autolink(text, cursor)
        {
            let rendered_label =
                render_inline_markdown_with_context(label, style | INLINE_LINK, context);
            append_inline_link(&mut rendered, &rendered_label, label, &href, style, context);
            cursor = end;
            drop_leading_space = false;
            continue;
        }

        let mut matched = None;
        for (delimiter, added_style) in [
            ("~~", INLINE_STRIKETHROUGH),
            ("**", INLINE_BOLD),
            ("__", INLINE_BOLD),
            ("*", INLINE_ITALIC),
            ("_", INLINE_ITALIC),
        ] {
            if rest.starts_with(delimiter)
                && let Some(end) = find_markdown_closing_delimiter(text, cursor, delimiter)
            {
                let content = &text[cursor + delimiter.len()..end];
                if delimiter == "~~"
                    && (content.is_empty()
                        || content.starts_with(char::is_whitespace)
                        || content.ends_with(char::is_whitespace)
                        || content.ends_with('~'))
                {
                    continue;
                }
                matched = Some((delimiter, added_style, end));
                break;
            }
        }
        if let Some((delimiter, added_style, closing_start)) = matched {
            let content_start = cursor + delimiter.len();
            let content = &text[content_start..closing_start];
            let content =
                render_inline_markdown_with_context(content, style | added_style, context);
            rendered.push_str(&content);
            cursor = closing_start + delimiter.len();
            drop_leading_space = false;
            continue;
        }

        let plain_len = next_inline_special_offset(rest);
        if plain_len > 0 {
            let mut plain = &rest[..plain_len];
            if drop_leading_space && plain.starts_with(char::is_whitespace) {
                plain = plain.trim_start_matches(char::is_whitespace);
            }
            append_inline_styled_text(&mut rendered, plain, style);
            cursor += plain_len;
            drop_leading_space = false;
            continue;
        }

        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("cursor points to a non-empty Markdown suffix");
        append_inline_styled_text(&mut rendered, grapheme, style);
        cursor += grapheme.len();
        drop_leading_space = false;
    }

    if drop_leading_space {
        rendered = trim_line_end_keeping_ansi(&rendered);
    }
    rendered
}

fn next_inline_special_offset(text: &str) -> usize {
    if text.starts_with("http://") || text.starts_with("https://") || text.starts_with("www.") {
        return 0;
    }
    for (index, character) in text.char_indices() {
        if matches!(character, '\\' | '`' | '[' | '*' | '_' | '~' | '<' | '$') {
            return index;
        }
        let tail = &text[index..];
        if tail.starts_with("http://") || tail.starts_with("https://") || tail.starts_with("www.") {
            return index;
        }
    }
    text.len()
}

fn append_inline_link(
    output: &mut String,
    rendered_label: &str,
    label: &str,
    href: &str,
    style: u16,
    context: &MarkdownInlineContext<'_>,
) {
    if context.hyperlinks
        && let Some(target) = terminal_hyperlink_target(href)
    {
        output.push_str("\x1b]8;;");
        output.push_str(target);
        output.push_str("\x1b\\");
        output.push_str(rendered_label);
        output.push_str("\x1b]8;;\x1b\\");
        return;
    }
    output.push_str(rendered_label);
    let comparable_href = href.strip_prefix("mailto:").unwrap_or(href);
    if label != href && label != comparable_href {
        append_inline_styled_text(output, " (", style);
        append_inline_styled_text(output, href, style | INLINE_LINK_URL);
        append_inline_styled_text(output, ")", style);
    }
}

fn parse_latex_span(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start..];
    let (opening, closing) = if rest.starts_with("$$") {
        ("$$", "$$")
    } else if rest.starts_with("\\(") {
        ("\\(", "\\)")
    } else if rest.starts_with("\\[") {
        ("\\[", "\\]")
    } else if rest.starts_with('$')
        && rest
            .chars()
            .nth(1)
            .is_some_and(|character| !character.is_whitespace())
    {
        ("$", "$")
    } else {
        return None;
    };
    let content_start = start + opening.len();
    let closing_offset = text[content_start..].find(closing)?;
    let content = &text[content_start..content_start + closing_offset];
    if content.is_empty() || content.contains('\n') {
        return None;
    }
    Some(content_start + closing_offset + closing.len())
}

fn parse_markdown_autolink(text: &str, start: usize) -> Option<(usize, &str, String)> {
    let rest = &text[start..];
    let rest = rest.strip_prefix('<')?;
    let end = rest.find('>')?;
    let inner = &rest[..end];
    if inner.is_empty() || inner.chars().any(char::is_whitespace) {
        return None;
    }
    if terminal_hyperlink_target(inner).is_some() {
        return Some((start + 1 + end + 1, inner, inner.to_owned()));
    }
    if is_email_address(inner) {
        return Some((start + 1 + end + 1, inner, format!("mailto:{inner}")));
    }
    None
}

fn is_email_address(value: &str) -> bool {
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !local.chars().any(char::is_whitespace)
        && domain.contains('.')
        && domain
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-'))
}

fn parse_markdown_bare_autolink(text: &str, start: usize) -> Option<(usize, &str, String)> {
    if start > 0 {
        let previous = text[..start].chars().next_back()?;
        if !previous.is_whitespace()
            && !matches!(previous, '(' | '[' | '{' | '<' | '"' | '\'' | ',')
        {
            return None;
        }
    }
    let rest = &text[start..];
    let (prefix_len, href_prefix) = if rest.starts_with("https://") {
        (8, "")
    } else if rest.starts_with("http://") {
        (7, "")
    } else if rest.starts_with("www.") {
        (4, "http://")
    } else {
        return None;
    };
    let mut end = prefix_len;
    for (offset, character) in rest[prefix_len..].char_indices() {
        if character.is_whitespace()
            || matches!(character, '<' | '>' | '"' | '`')
            || is_cjk_break_grapheme(&character.to_string())
        {
            break;
        }
        end = prefix_len + offset + character.len_utf8();
    }
    let raw = &rest[..end];
    let trimmed = trim_autolink_suffix(raw);
    if trimmed.len() <= prefix_len {
        return None;
    }
    let end = start + trimmed.len();
    let label = &text[start..end];
    let href = format!("{href_prefix}{label}");
    Some((end, label, href))
}

fn trim_autolink_suffix(raw: &str) -> &str {
    let mut end = raw.len();
    while let Some(character) = raw[..end].chars().next_back() {
        let trim = match character {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' => raw[..end].matches(')').count() > raw[..end].matches('(').count(),
            ']' => raw[..end].matches(']').count() > raw[..end].matches('[').count(),
            '}' => raw[..end].matches('}').count() > raw[..end].matches('{').count(),
            _ => false,
        };
        if !trim {
            break;
        }
        end -= character.len_utf8();
    }
    &raw[..end]
}

fn parse_markdown_reference_link(
    text: &str,
    start: usize,
) -> Option<(usize, usize, usize, String)> {
    let label_start = start + 1;
    let label_end = find_markdown_closing_bracket(text, label_start)?;
    let after = &text[label_end + 1..];
    if after.starts_with('(') {
        return None;
    }
    if after.starts_with('[') {
        let reference_end = find_markdown_closing_bracket(text, label_end + 2)?;
        let reference = &text[label_end + 2..reference_end];
        let reference = if reference.is_empty() {
            text[label_start..label_end].to_owned()
        } else {
            reference.to_owned()
        };
        return Some((reference_end + 1, label_start, label_end, reference));
    }
    Some((
        label_end + 1,
        label_start,
        label_end,
        text[label_start..label_end].to_owned(),
    ))
}

fn find_markdown_closing_bracket(text: &str, start: usize) -> Option<usize> {
    let mut cursor = start;
    let mut depth = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(stripped) = rest.strip_prefix('\\') {
            cursor += 1 + stripped.chars().next().map_or(0, char::len_utf8);
            continue;
        }
        let character = rest
            .chars()
            .next()
            .expect("cursor points to a non-empty Markdown suffix");
        match character {
            '[' => depth += 1,
            ']' => {
                if depth == 0 {
                    return Some(cursor);
                }
                depth -= 1;
            }
            _ => {}
        }
        cursor += character.len_utf8();
    }
    None
}

fn append_inline_styled_text(output: &mut String, text: &str, style: u16) {
    if style == 0 {
        output.push_str(text);
        return;
    }

    let mut parameters = Vec::with_capacity(7);
    let color_token = if style & INLINE_CODE != 0 {
        Some("mdCode")
    } else if style & INLINE_LINK_URL != 0 {
        Some("mdLinkUrl")
    } else if style & INLINE_LINK != 0 {
        Some("mdLink")
    } else if style & INLINE_HEADING != 0 {
        Some("mdHeading")
    } else if style & INLINE_QUOTE != 0 {
        Some("mdQuote")
    } else if style & INLINE_TEXT != 0 {
        Some("text")
    } else {
        None
    };
    if let Some(color_token) = color_token
        && let Some(color) = theme::foreground_parameters(color_token)
    {
        parameters.push(color);
    }
    if style & INLINE_BOLD != 0 {
        parameters.push("1".to_owned());
    }
    if style & INLINE_ITALIC != 0 {
        parameters.push("3".to_owned());
    }
    if style & INLINE_UNDERLINE != 0 {
        parameters.push("4".to_owned());
    }
    if style & INLINE_STRIKETHROUGH != 0 {
        parameters.push("9".to_owned());
    }
    if style & INLINE_LINK != 0 && style & INLINE_UNDERLINE == 0 {
        parameters.push("4".to_owned());
    }
    let start = if parameters.is_empty() {
        String::new()
    } else {
        format!("\x1b[{}m", parameters.join(";"))
    };

    for line in text.split_inclusive('\n') {
        let (line_text, has_newline) = line
            .strip_suffix('\n')
            .map_or((line, false), |line_text| (line_text, true));
        if !line_text.is_empty() {
            if !start.is_empty() {
                output.push_str(&start);
            }
            output.push_str(line_text);
            if !start.is_empty() {
                output.push_str("\x1b[0m");
            }
        }
        if has_newline {
            output.push('\n');
        }
    }
}

fn is_markdown_escapable(character: char) -> bool {
    character.is_ascii_punctuation()
}

fn find_codespan(text: &str, start: usize, delimiter_len: usize) -> Option<(usize, usize, usize)> {
    let content_start = start + delimiter_len;
    let mut cursor = content_start;
    while cursor < text.len() {
        let relative = text[cursor..].find('`')?;
        let candidate = cursor + relative;
        let run_len = text[candidate..]
            .bytes()
            .take_while(|byte| *byte == b'`')
            .count();
        if run_len == delimiter_len {
            return Some((content_start, candidate, candidate + delimiter_len));
        }
        cursor = candidate + run_len;
    }
    None
}

fn find_markdown_closing_delimiter(text: &str, start: usize, delimiter: &str) -> Option<usize> {
    if is_escaped_markdown_position(text, start) {
        return None;
    }
    let delimiter_char = delimiter.chars().next()?;
    let opener_end = start + delimiter.len();
    let opening_next = text[opener_end..].chars().next()?;
    if opening_next.is_whitespace()
        || (delimiter_char == '_'
            && text[..start]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric))
    {
        return None;
    }

    let mut cursor = opener_end;
    while cursor < text.len() {
        let character = text[cursor..].chars().next()?;
        if character == '\\' {
            cursor += character.len_utf8();
            if let Some(escaped) = text[cursor..].chars().next() {
                cursor += escaped.len_utf8();
            }
            continue;
        }

        if character == '`' {
            let code_delimiter_len = text[cursor..]
                .bytes()
                .take_while(|byte| *byte == b'`')
                .count();
            if let Some((_, _, end)) = find_codespan(text, cursor, code_delimiter_len) {
                cursor = end;
            } else {
                cursor += code_delimiter_len;
            }
            continue;
        }

        if character == '['
            && !is_markdown_image_start(text, cursor)
            && let Some((end, _, _, _)) = parse_markdown_link(text, cursor)
        {
            cursor = end;
            continue;
        }

        if character == delimiter_char {
            let run_len = text[cursor..]
                .chars()
                .take_while(|character| *character == delimiter_char)
                .map(char::len_utf8)
                .sum::<usize>();
            if run_len >= delimiter.len() {
                if delimiter.len() == 1 && run_len > 1 {
                    cursor += run_len;
                    continue;
                }
                let close_start = if run_len > delimiter.len() {
                    cursor + run_len - delimiter.len()
                } else {
                    cursor
                };
                let preceding = text[..close_start].chars().next_back();
                let following = text[close_start + delimiter.len()..].chars().next();
                let invalid_underscore_boundary =
                    delimiter_char == '_' && following.is_some_and(char::is_alphanumeric);
                if close_start > opener_end
                    && preceding.is_some_and(|character| !character.is_whitespace())
                    && !invalid_underscore_boundary
                {
                    return Some(close_start);
                }
                cursor += run_len;
                continue;
            }
        }

        cursor += character.len_utf8();
    }
    None
}

fn is_escaped_markdown_position(text: &str, position: usize) -> bool {
    text[..position]
        .chars()
        .rev()
        .take_while(|character| *character == '\\')
        .count()
        % 2
        == 1
}

fn is_markdown_image_start(text: &str, bracket_start: usize) -> bool {
    bracket_start > 0
        && text[..bracket_start].ends_with('!')
        && !is_escaped_markdown_position(text, bracket_start - 1)
}

fn parse_markdown_link(text: &str, start: usize) -> Option<(usize, usize, usize, String)> {
    let mut cursor = start + 1;
    let mut bracket_depth = 1usize;
    let mut label_end = None;
    while cursor < text.len() {
        let character = text[cursor..].chars().next()?;
        if character == '\\' {
            cursor += character.len_utf8();
            if let Some(escaped) = text[cursor..].chars().next() {
                cursor += escaped.len_utf8();
            }
            continue;
        }
        match character {
            '[' => bracket_depth += 1,
            ']' => {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    label_end = Some(cursor);
                    break;
                }
            }
            '\n' => return None,
            _ => {}
        }
        cursor += character.len_utf8();
    }
    let label_end = label_end?;
    if text[label_end..].chars().next()? != ']' || !text[label_end + 1..].starts_with('(') {
        return None;
    }

    let destination_start = label_end + 2;
    cursor = destination_start;
    let mut paren_depth = 1usize;
    let mut destination_end = None;
    while cursor < text.len() {
        let character = text[cursor..].chars().next()?;
        if character == '\\' {
            cursor += character.len_utf8();
            if let Some(escaped) = text[cursor..].chars().next() {
                cursor += escaped.len_utf8();
            }
            continue;
        }
        match character {
            '(' => paren_depth += 1,
            ')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    destination_end = Some(cursor);
                    break;
                }
            }
            '\n' => return None,
            _ => {}
        }
        cursor += character.len_utf8();
    }
    let destination_end = destination_end?;
    let raw_destination = text[destination_start..destination_end].trim();
    let destination = if let Some(angled) = raw_destination.strip_prefix('<') {
        let close = angled.find('>')?;
        &angled[..close]
    } else {
        let mut url_end = raw_destination.len();
        let mut nested_parens = 0usize;
        for (index, character) in raw_destination.char_indices() {
            match character {
                '(' => nested_parens += 1,
                ')' if nested_parens > 0 => nested_parens -= 1,
                character if character.is_whitespace() && nested_parens == 0 => {
                    url_end = index;
                    break;
                }
                _ => {}
            }
        }
        &raw_destination[..url_end]
    };
    let href = unescape_markdown(destination.trim());
    if href.is_empty() {
        return None;
    }

    Some((destination_end + 1, start + 1, label_end, href))
}

fn unescape_markdown(text: &str) -> String {
    let mut unescaped = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let character = text[cursor..]
            .chars()
            .next()
            .expect("cursor points to a non-empty Markdown suffix");
        if character == '\\'
            && let Some(escaped) = text[cursor + 1..].chars().next()
            && is_markdown_escapable(escaped)
        {
            unescaped.push(escaped);
            cursor += 1 + escaped.len_utf8();
        } else {
            unescaped.push(character);
            cursor += character.len_utf8();
        }
    }
    unescaped
}

fn markdown_heading(line: &str) -> Option<(usize, &str)> {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return None;
    }
    let rest = line.get(indentation..)?;
    let level = rest.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let suffix = rest.get(level..)?;
    if suffix
        .chars()
        .next()
        .is_some_and(|character| !character.is_whitespace())
    {
        return None;
    }
    Some((level, suffix.trim()))
}

fn is_markdown_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return false;
    }
    let Some(marker) = trimmed.chars().next() else {
        return false;
    };
    matches!(marker, '-' | '*' | '_') && trimmed.chars().all(|character| character == marker)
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

fn osc8_open(link: &Osc8Link) -> String {
    format!("\x1b]8;{};{}{}", link.params, link.url, link.terminator)
}

fn osc8_close(link: &Osc8Link) -> String {
    format!("\x1b]8;;{}", link.terminator)
}

/// Tracks SGR attributes and OSC 8 hyperlinks so wrapping can close and reopen them across lines.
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

struct WrapToken {
    text: String,
    whitespace: bool,
}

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

fn render_prompt_line_with_fake_cursor(line: &str, cursor_column: usize) -> (String, usize) {
    let mut rendered = String::with_capacity(line.len() + 16);
    let mut column = 0usize;
    let mut cursor_rendered = false;
    for grapheme in line.graphemes(true) {
        if !cursor_rendered && column == cursor_column {
            // Pi renders a reverse-video block cursor so its position remains visible while the
            // terminal hardware cursor stays hidden for the full-screen UI.
            rendered.push_str("\x1b[7m");
            rendered.push_str(grapheme);
            rendered.push_str("\x1b[27m");
            cursor_rendered = true;
        } else {
            rendered.push_str(grapheme);
        }
        column = column.saturating_add(grapheme.width());
    }
    let mut cursor_width = 0;
    if !cursor_rendered && column == cursor_column {
        rendered.push_str("\x1b[7m \x1b[27m");
        cursor_width = 1;
    }
    (rendered, cursor_width)
}

fn display_width(text: &str) -> usize {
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

fn clip_width(text: &str, width: usize) -> String {
    truncate_to_width(text, width, "", false)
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

    #[test]
    fn collapsed_bash_preview_keeps_last_five_logical_lines() {
        let (preview, notice) = collapsed_bash_preview("1\n2\n3\n4\n5\n6\n7", 80, "Ctrl+O");

        assert_eq!(preview, ["3", "4", "5", "6", "7"]);
        assert_eq!(
            notice.as_deref(),
            Some("… 2 earlier lines · Ctrl+O to expand")
        );
    }

    #[test]
    fn collapsed_bash_preview_counts_wrapped_visual_lines() {
        let (preview, notice) = collapsed_bash_preview("abcdefghi\n2\n3\n4\n5\n6", 4, "Ctrl+O");

        assert_eq!(preview, ["2", "3", "4", "5", "6"]);
        assert_eq!(
            notice.as_deref(),
            Some("… 3 earlier lines · Ctrl+O to expand")
        );
    }

    #[test]
    fn collapsed_read_preview_hides_success_output() {
        let (preview, notice) = collapsed_read_preview("line 1\nline 2", false, "Ctrl+O");

        assert!(preview.is_empty());
        assert!(notice.is_none());
    }

    fn init_test_theme() {
        use std::sync::Once;
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            let _ = theme::initialize(Some("dark"));
        });
    }

    fn render_markdown_text(text: &str, width: usize) -> String {
        init_test_theme();
        let mut layout = MarkdownLayout::default();
        let mut output = String::new();
        append_markdown_layout(&mut output, text, &mut layout, width);
        close_markdown_layout(&mut output, &layout);
        output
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

    fn plain_lines(text: &str) -> Vec<String> {
        strip_terminal_sequences(text)
            .lines()
            .map(str::to_owned)
            .collect()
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

    #[test]
    fn markdown_tables_render_pi_boxes_and_wrap_cells() {
        let rendered = render_markdown_text(
            "| Name | Quantity |\n| --- | ---: |\n| apple | 3 |\n| pear | 120 |\n",
            32,
        );
        let lines = plain_lines(&rendered);
        assert!(lines[0].starts_with("┌─"), "{lines:?}");
        assert!(lines[1].starts_with("│ Name"), "{lines:?}");
        assert!(lines.iter().any(|line| line.starts_with("├─")), "{lines:?}");
        assert!(lines.iter().any(|line| line.contains("apple")), "{lines:?}");
        assert!(
            lines.last().is_some_and(|line| line.starts_with("└─")),
            "{lines:?}"
        );
        for line in &lines {
            assert!(
                display_width(line) <= 32,
                "table line {line:?} exceeds width"
            );
        }
    }

    #[test]
    fn markdown_task_lists_render_checkboxes() {
        let rendered = render_markdown_text("- [x] finished\n- [ ] pending\n", 24);
        let lines = plain_lines(&rendered);
        assert_eq!(lines, ["- [x] finished", "- [ ] pending"]);
    }

    #[test]
    fn markdown_nested_lists_and_quotes_use_pi_prefixes() {
        let rendered = render_markdown_text("- parent\n  - child\n", 24);
        let lines = plain_lines(&rendered);
        assert_eq!(lines, ["- parent", "    - child"]);

        let rendered = render_markdown_text("> outer\n> > inner\n", 24);
        let lines = plain_lines(&rendered);
        assert_eq!(lines, ["│ outer", "│ │ inner"]);
    }

    #[test]
    fn markdown_reference_links_resolve_and_definitions_are_hidden() {
        init_test_theme();
        let mut references = BTreeMap::new();
        references.insert(
            "docs".to_owned(),
            MarkdownReference {
                destination: "https://example.com/docs".to_owned(),
            },
        );
        let context = MarkdownInlineContext {
            references: &references,
            hyperlinks: false,
        };
        let rendered =
            render_inline_markdown_with_context("[documentation][docs]", INLINE_TEXT, &context);
        let plain = strip_terminal_sequences(&rendered);
        assert_eq!(plain, "documentation (https://example.com/docs)");

        let rendered = render_markdown_text("See [docs][d].\n\n[d]: https://example.com\n", 80);
        assert!(!rendered.contains("[d]:"));
        assert!(strip_terminal_sequences(&rendered).contains("docs"));
    }

    #[test]
    fn markdown_bare_urls_autolink_and_hide_comments() {
        init_test_theme();
        let empty = BTreeMap::new();
        let context = MarkdownInlineContext {
            references: &empty,
            hyperlinks: false,
        };
        let rendered = render_inline_markdown_with_context(
            "see https://example.com. <!-- hidden -->",
            INLINE_TEXT,
            &context,
        );
        let plain = strip_terminal_sequences(&rendered);
        assert_eq!(plain, "see https://example.com.");
        assert!(!plain.contains("hidden"));

        let hyperlinked = render_inline_markdown_with_context(
            "https://example.com",
            INLINE_TEXT,
            &MarkdownInlineContext {
                references: &empty,
                hyperlinks: true,
            },
        );
        assert!(hyperlinked.contains("\x1b]8;;https://example.com\x1b\\"));
    }

    #[test]
    fn markdown_latex_and_partial_code_fences_are_literal() {
        let rendered = render_markdown_text("$a_b^2$\n", 80);
        assert_eq!(plain_lines(&rendered), ["$a_b^2$"]);

        let rendered = render_markdown_text("```rust\nfn main() {}\n``", 80);
        let lines = plain_lines(&rendered);
        assert_eq!(lines, ["```rust", "  fn main() {}", "```"]);
    }

    #[test]
    fn markdown_block_spacing_and_html_latex_blocks_are_literal() {
        let rendered = render_markdown_text("paragraph\n### Heading\n", 80);
        assert_eq!(plain_lines(&rendered), ["paragraph", "", "### Heading"]);

        let rendered = render_markdown_text("<div>\n*not italic*\n</div>\n", 80);
        assert_eq!(plain_lines(&rendered), ["<div>", "*not italic*", "</div>"]);

        let rendered = render_markdown_text("$$\na_b\n$$\n", 80);
        assert_eq!(plain_lines(&rendered), ["$$", "a_b", "$$"]);
    }

    #[test]
    fn tab_titles_shorten_and_marquee_overflow() {
        let inactive = tab_title_for_width("a very long session title", 8, 0, false);
        assert!(display_width(&inactive) <= 8);
        assert!(strip_terminal_sequences(&inactive).ends_with('…'));

        let first = tab_title_for_width("a very long session title", 8, 0, true);
        let later = tab_title_for_width("a very long session title", 8, 120, true);
        assert!(display_width(&first) <= 8);
        assert!(display_width(&later) <= 8);
        assert_ne!(first, later);
    }

    #[test]
    fn tab_labels_keep_rounded_border_close_and_exact_width() {
        init_test_theme();
        let active = render_tab_label("session title", "·", "muted", true, 14, 0);
        assert_eq!(display_width(&active), 14);
        let plain = strip_terminal_sequences(&active);
        assert!(plain.starts_with('╭'), "{plain:?}");
        assert!(plain.ends_with("×╮"), "{plain:?}");
        assert!(plain.contains('·'));

        let inactive = render_tab_label("session title", "·", "muted", false, 14, 0);
        assert_eq!(display_width(&inactive), 14);
        assert!(strip_terminal_sequences(&inactive).contains('…'));
    }

    #[test]
    fn tab_window_width_counts_overflow_markers() {
        assert_eq!(tab_window_width(&[10, 12, 8], 0, 2), 32);
        assert_eq!(tab_window_width(&[10, 12, 8], 1, 1), 16);
        assert_eq!(tab_window_width(&[10, 12, 8], 2, 2), 10);
    }

    #[test]
    fn collapsed_read_preview_limits_errors_to_ten_lines() {
        let output = (1..=12)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let (preview, notice) = collapsed_read_preview(&output, true, "Ctrl+O");

        assert_eq!(preview, ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"]);
        assert_eq!(notice.as_deref(), Some("… 2 more lines · Ctrl+O to expand"));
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
    fn collapsed_search_preview_respects_pi_line_limits() {
        let output = (1..=25)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let (preview, notice) = collapsed_search_preview(&output, 20, "Ctrl+O");
        assert_eq!(preview.len(), 20);
        assert_eq!(preview[0], "1");
        assert_eq!(preview[19], "20");
        assert_eq!(notice.as_deref(), Some("… 5 more lines · Ctrl+O to expand"));

        let (preview, notice) = collapsed_search_preview(&output, 15, "Ctrl+O");
        assert_eq!(preview.len(), 15);
        assert_eq!(
            notice.as_deref(),
            Some("… 10 more lines · Ctrl+O to expand")
        );
    }

    #[test]
    fn collapsed_write_preview_shows_first_ten_content_lines() {
        let content = (1..=13)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n\n";
        let detail = tool_detail("write", json!({"path": "out.txt", "content": content}));
        let (preview, notice) = collapsed_write_preview(&detail, "Ctrl+O");

        assert_eq!(preview.len(), 10);
        assert_eq!(preview[0], "1");
        assert_eq!(preview[9], "10");
        assert_eq!(
            notice.as_deref(),
            Some("… 3 more lines, 13 total · Ctrl+O to expand")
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
    fn thinking_blocks_can_be_hidden_in_the_rendered_transcript() {
        init_test_theme();
        let mut transcript = Transcript::default();
        transcript.push_str("before\n");
        transcript.begin_theme_style("thinkingText", None);
        transcript.begin_thinking();
        transcript.push_str("[thinking]\nprivate reasoning\n[/thinking]\n");
        transcript.end_thinking();
        transcript.end_theme_style();
        transcript.push_str("after\n");

        let expanded = HashSet::new();
        let (shown, _, _) = transcript.render(&expanded, None, 80, None, false, "Ctrl+O");
        assert!(shown.contains("private reasoning"));
        assert!(shown.contains("before"));
        assert!(shown.contains("after"));

        let (hidden, _, _) = transcript.render(&expanded, None, 80, None, true, "Ctrl+O");
        assert!(!hidden.contains("private reasoning"));
        assert!(!hidden.contains("[thinking]"));
        assert!(hidden.contains("before"));
        assert!(hidden.contains("after"));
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

        let filtered = filtered_model_picker_items(&items, "gpt");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].value, "openai/gpt-5");

        let filtered = filtered_model_picker_items(&items, "gemini");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].value, "google/gemini-pro");

        let filtered = filtered_model_picker_items(&items, "sonnet");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].value, "anthropic/claude-sonnet");

        assert_eq!(filtered_model_picker_items(&items, "").len(), 3);
        assert!(filtered_model_picker_items(&items, "no-such-model").is_empty());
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
        assert!(!apply_clipboard_paste(
            &mut app,
            ClipboardPasteTarget::Prompt,
            ClipboardPayload::Error("clipboard exploded".to_owned())
        ));
        assert!(app.status.contains("clipboard exploded"));
        assert!(app.prompt.is_empty());
    }

    #[test]
    fn status_helpers_follow_keymap_overrides() {
        let path = std::env::temp_dir().join(format!(
            "vanora-tui-status-keymap-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(
            &path,
            r#"{
                "app.tools.expand": "ctrl+n",
                "app.thinking.toggle": "f6",
                "app.thinking.cycle": "f7",
                "vanora.tab.new": "f8",
                "vanora.tab.next": "f9",
                "vanora.tab.close": "f10",
                "vanora.progress.toggle": "f11"
            }"#,
        )
        .unwrap();
        let keymap = keymap::KeymapCell::new(Some(path.clone()));
        let status = default_status_hint(&keymap.current());
        assert!(status.contains("Ctrl+N tool details"), "{status}");
        assert!(status.contains("F6 thinking blocks"), "{status}");
        assert!(status.contains("F7 thinking"), "{status}");
        assert!(status.contains("F8 new"), "{status}");
        assert!(status.contains("F9 switch"), "{status}");
        assert!(status.contains("F10 close"), "{status}");
        assert!(status.contains("F11 goal/TODO"), "{status}");
        let (_, notice) = collapsed_bash_preview("1\n2\n3\n4\n5\n6", 80, "F12");
        assert_eq!(notice.as_deref(), Some("… 1 earlier lines · F12 to expand"));
        let _ = std::fs::remove_file(path);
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
    fn saving_thinking_reports_missing_settings_writer() {
        let mut app = test_app();
        app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
        let status = thinking_save_status(&app);
        assert!(status.contains("Thinking level is high for this session"));
        assert!(status.contains("not supported"));
        assert!(status.contains("no settings-file writer"));
        assert!(status.contains("~/.vanora/settings.json"));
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

    fn tree_node(id: EntryId, parent_id: Option<EntryId>, text: &str) -> SessionTreeNode {
        SessionTreeNode {
            id,
            parent_id,
            children: Vec::new(),
            text: text.to_owned(),
            label: None,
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
                SettingsRow::SteeringMode,
                SettingsRow::FollowUpMode,
            ]
        );
        assert_eq!(settings_row_value(&app, SettingsRow::AutoCompaction), "on");
        app.auto_retry_enabled = false;
        assert_eq!(settings_row_value(&app, SettingsRow::AutoRetry), "off");
        app.steering_mode = QueueMode::All;
        assert_eq!(settings_row_value(&app, SettingsRow::SteeringMode), "all");
        app.follow_up_mode = QueueMode::OneAtATime;
        assert_eq!(
            settings_row_value(&app, SettingsRow::FollowUpMode),
            "one-at-a-time"
        );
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

        let (templates, catalog) = discover_prompt_resources(&workspace, &agent_user_dir);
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
        let (templates, catalog) = discover_prompt_resources(&workspace, &agent_user_dir);
        let items = prompt_resource_autocomplete_items(templates.commands(), catalog.iter());
        assert!(items.iter().any(|item| item.value == "plan"));
        assert!(items.iter().any(|item| item.value == "ship"));
        assert!(items.iter().any(|item| item.value == "skill:review"));
        assert!(items.iter().any(|item| item.value == "skill:ship"));

        std::fs::remove_dir_all(&base).unwrap();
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
    fn footer_qualifies_the_model_only_for_multiple_providers_that_fit() {
        let mut app = test_app();
        app.model_label = "gpt-5".to_owned();
        app.current_model_value = Some("openai/gpt-5".to_owned());
        app.thinking_selection = ThinkingSelection::Off;
        app.model_autocomplete_items = vec![
            prompt_model_autocomplete_item("openai", "gpt-5", Some("GPT-5")),
            prompt_model_autocomplete_item("anthropic", "claude", Some("Claude")),
        ];
        assert_eq!(
            footer_model_right(&app, 10, 80),
            "(openai) gpt-5 • thinking off"
        );
        assert_eq!(
            footer_model_right(&app, 75, 80),
            "gpt-5 • thinking off",
            "the qualifier must drop before truncating the model"
        );

        app.model_autocomplete_items.truncate(1);
        assert_eq!(footer_model_right(&app, 10, 80), "gpt-5 • thinking off");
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
}
