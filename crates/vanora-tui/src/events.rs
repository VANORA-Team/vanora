//! Messages between the event loop, the tab workers and the key dispatcher: worker
//! events, interaction requests, session-setting requests and dispatch actions.

use super::*;

pub(crate) type ModelCatalogRefreshResult =
    std::result::Result<Vec<PromptAutocompleteItem>, String>;

/// A stored session loaded off the event loop, or why it could not be. Boxed in [`UiEvent`] because
/// the session and its transcript are far larger than the other payloads.
pub(crate) type ResumedSessionResult = std::result::Result<LoadedLocalSession, String>;
pub(crate) type BranchedSessionResult =
    std::result::Result<(LoadedLocalSession, BranchPrefill), String>;

pub(crate) enum SavedSessionMutation {
    Rename(String),
    Delete,
}

pub(crate) enum UiEvent {
    HistorySearchReady,
    TuiPluginResult(Box<tui_plugins::ClientResult>),
    PluginPanelLoaded(
        u64,
        std::result::Result<crate::plugin_panel::Snapshot, String>,
    ),
    HostTask(Box<host_tasks::Event>),
    PromptAutocompleteResults {
        request_id: u64,
        key: PromptAutocompleteKey,
        items: Vec<PromptAutocompleteItem>,
        explicit_tab: bool,
    },
    PromptCommandsLoaded(Vec<PromptAutocompleteItem>),
    LocalWorkspaceTrustRequired {
        workspace: PathBuf,
        answer: tokio::sync::oneshot::Sender<bool>,
    },
    /// A stored session loaded off the event loop, ready to become a tab.
    TabResumed {
        result: Box<ResumedSessionResult>,
        _reservation: Arc<SessionResumeTarget>,
    },
    /// A server-backed session connected off the event loop, ready to become a tab.
    RemoteTabReady {
        result: Box<std::result::Result<ConnectedRemoteTab, String>>,
    },
    RemoteTabWorkspaceReview(Box<crate::session::PendingRemoteTab>),
    HostTabOpened {
        name: Arc<str>,
        path: Arc<str>,
        result: Box<std::result::Result<ConnectedRemoteTab, String>>,
    },
    HostWorkspaceBrowsed {
        name: Arc<str>,
        path: Option<String>,
        result: std::result::Result<vanora_core::protocol::workspace::HostWorkspace, String>,
    },
    HostWorkspaceTrustReview {
        host: Option<Arc<str>>,
        path: String,
        result: std::result::Result<vanora_core::protocol::workspace::WorkspaceTrustStatus, String>,
    },
    HostWorkspaceTrustChanged {
        decision: Option<bool>,
        result: std::result::Result<vanora_core::protocol::workspace::WorkspaceTrustStatus, String>,
    },
    HostDirectory(Box<hosts::directory::Update>),
    ConfirmCoreRestart {
        active_tasks: Option<usize>,
        answer: tokio::sync::oneshot::Sender<bool>,
    },
    RemoteSwitchesChanged(std::result::Result<(), String>),
    PairedDevices(uuid::Uuid, Box<hosts::devices::DeviceUpdate>),
    HostInvitationCreated(
        hosts::HostTransport,
        std::result::Result<hosts::PairingInvite, String>,
        Option<tokio::sync::watch::Sender<()>>,
    ),
    HostInvitationEnded {
        code: String,
        result: std::result::Result<(), String>,
    },
    RelayPairingPending {
        invitation_id: String,
        device: Option<vanora_core::remote::relay::RelayPendingDevice>,
    },
    RelayPairingDecided {
        invitation_id: String,
        result: std::result::Result<bool, String>,
    },
    /// A branch created and loaded off the event loop, ready to become a tab.
    BranchedTabReady {
        result: Box<BranchedSessionResult>,
        _reservations: [Arc<SessionResumeTarget>; 2],
    },
    /// The `/resume` picker rows listed off the event loop.
    SessionsLoaded {
        request_id: u64,
        current_dir: Option<PathBuf>,
        current_session: Option<SessionId>,
        result: std::result::Result<Vec<SessionPickerItem>, String>,
    },
    SavedSessionMutationFinished {
        session_id: SessionId,
        mutation: SavedSessionMutation,
        result: std::result::Result<(), String>,
    },
    QueueModesInfo {
        steering: Option<QueueMode>,
        follow_up: Option<QueueMode>,
        error: Option<String>,
        announce: bool,
    },
    CommandRefreshFailed(String),
    ModelCatalogWarning(String),
    ModelSpeedsRefreshed {
        provider: String,
        items: Vec<PromptAutocompleteItem>,
    },
    ModelCatalogRefreshed {
        request_id: u64,
        provider: String,
        result: ModelCatalogRefreshResult,
    },
    Agent(AgentEvent),
    ParticipantsChanged(Vec<vanora_core::protocol::SessionParticipant>),
    WorkflowRuns(Vec<WorkflowRunSnapshot>),
    BackgroundProcesses(Vec<BackgroundProcessSnapshot>),
    SessionMessageResult(String),
    SessionRuntimeError(String),
    SubagentRuns(Vec<BackgroundSubagentSnapshot>),
    /// The local session's handle on its subagent runs, which the tab keeps to steer and stop
    /// them at once, even while the session runs a turn.
    SubagentControl(vanora_core::runtime::SubagentControl),
    /// A page of one agent's history, or why it could not be read.
    SubagentHistory {
        task_id: String,
        step: usize,
        result: Result<vanora_core::runtime::SubagentHistoryPage, String>,
    },
    /// What a team session did, or why it could not be read.
    TeamHistory {
        session: String,
        result: Result<vanora_core::runtime::TeamSessionHistory, String>,
    },
    /// The team the session joined, its other members and its board.
    TeamSnapshot(vanora_core::runtime::TeamSnapshot),
    AgentState {
        goal_and_todos: Option<(GoalState, TodoState)>,
        plan_active: bool,
        permission_preset: Option<PermissionPreset>,
        /// The independent axes reported alongside the preset label.
        permission: Option<RpcPermissionSettings>,
    },
    /// A `/goal` mutation applied by the session worker.
    GoalChanged {
        message: String,
    },
    /// A `/goal` mutation the session worker rejected.
    GoalChangeFailed {
        message: String,
    },
    GoalObjectiveLoaded {
        goal_id: u64,
        result: std::result::Result<String, String>,
    },
    GoalEditFinished {
        goal_id: u64,
        result: std::result::Result<String, String>,
    },
    GoalCreationFinished {
        result: std::result::Result<String, String>,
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
    /// A `/sandbox` subcommand finished: Markdown for the transcript, if
    /// any, and a status line.
    SandboxCommandFinished {
        markdown: Option<String>,
        status: String,
    },
    SessionInfoFinished {
        session_name: Option<String>,
        session_file: Option<PathBuf>,
        stats: Option<vanora_core::runtime::SessionStatsSnapshot>,
        error: Option<String>,
        uncertain: bool,
    },
    /// The `/export` writer finished off the event loop.
    ExportFinished {
        format: vanora_core::runtime::SessionExportFormat,
        result: std::result::Result<PathBuf, String>,
    },
    SessionShareFinished {
        result: std::result::Result<String, String>,
    },
    BugReportFinished {
        result: std::result::Result<String, String>,
    },
    /// What `/btw` asks with, refreshed by the session worker whenever the session's model,
    /// prompt or tools may have changed, so a side question can be asked while a turn runs.
    SideQuestionSource(Arc<vanora_core::runtime::SideQuestionSource>),
    /// The automatic title request completed for this local session.
    SessionTitled(Arc<vanora_core::runtime::PendingSessionTitleUsage>),
    /// The side questions session `session` kept, for `/btw`'s history.
    SideQuestionHistory {
        session: Option<String>,
        records: Vec<vanora_core::runtime::SideQuestionRecord>,
    },
    /// More of the answer to side question `id`.
    SideQuestionText {
        id: u64,
        text: String,
    },
    /// Side question `id` was answered (`Ok(Some)`), stopped (`Ok(None)`) or failed.
    SideQuestionFinished {
        id: u64,
        result: std::result::Result<Option<vanora_core::runtime::SideAnswer>, String>,
    },
    HtmlPreviewOpened(std::result::Result<(), String>),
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
    EntryLabelObserved(vanora_core::protocol::EntryLabelResult),
    /// A `/checkpoint` list, preview, or restore came back.
    CheckpointFinished {
        request: CheckpointRequest,
        result: std::result::Result<vanora_core::protocol::CheckpointReply, String>,
    },
    TreeNavigationFinished {
        editor_text: Option<String>,
        error: Option<String>,
    },
    /// The stored session the `/tree` reader loaded off the event loop.
    LocalTreeLoaded {
        session_id: SessionId,
        snapshot: std::result::Result<vanora_core::runtime::SessionReadSnapshot, String>,
    },
    /// The active branch's fork choices, loaded off the event loop.
    ForkTargetsLoaded {
        session_id: SessionId,
        messages: std::result::Result<Vec<vanora_core::protocol::ForkMessage>, String>,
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
    RemoteWorkspaceReloadFinished(
        std::result::Result<vanora_core::protocol::ReloadWorkspaceResourcesResult, String>,
    ),
    RemoteProjectPluginTrustLoaded(
        std::result::Result<vanora_core::protocol::ProjectPluginTrust, String>,
    ),
    RemoteProjectPluginTrustSaved {
        trusted: bool,
        result: std::result::Result<usize, String>,
    },
    ModelInfo(serde_json::Value),
    PlanQuotaFetchStarted(u64),
    PlanQuotaFetched {
        token: u64,
        quota: vanora_core::runtime::PlanQuota,
    },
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
    RemoteScopedModelsLoaded {
        result: Result<(Vec<ScopedModel>, RemoteModelCatalog), String>,
        open_editor: bool,
    },
    ScopedModelsObserved(Vec<ScopedModel>),
    ScopedModelsFinished {
        result: Result<(), String>,
        saved: Option<Vec<ScopedModel>>,
    },
    RemoteImageAutoResizeInfo(Option<bool>),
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
    SessionStats(Option<vanora_core::runtime::SessionStatsSnapshot>),
    Interaction(UiInteractionRequest),
    InteractionWithdrawn(u64),
    Interrupted,
    PromptFinished {
        error: Option<String>,
    },
    RemoteInteractionResolved(u64),
    RemoteHistoryLoaded {
        history: Transcript,
        anchor_at: Option<usize>,
    },
    ClipboardPasteFinished {
        target: ClipboardPasteTarget,
        focus_version: u64,
        payload: ClipboardPayload,
    },
    ClipboardCopyFinished {
        text: String,
        truncated: bool,
        attempt: ClipboardCopyAttempt,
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
        automatic: bool,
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
        history_changed: bool,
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

pub(crate) enum UiInteractionRequest {
    Local(InteractionRequest),
    Remote {
        id: u64,
        kind: InteractionKind,
        deferred: bool,
    },
    RemoteHost {
        id: u64,
        kind: InteractionKind,
        deferred: bool,
        scope: uuid::Uuid,
    },
}

pub(crate) struct RemoteInteractionReply {
    pub(crate) id: u64,
    pub(crate) response: RpcInteractionResponse,
    pub(crate) host_scope: Option<uuid::Uuid>,
    pub(crate) ack: Option<tokio::sync::oneshot::Sender<std::result::Result<(), String>>>,
}

#[derive(Default)]
pub(crate) struct ActiveRemotePrompt {
    pub(crate) id: Option<String>,
    pub(crate) run_id: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) acknowledged: bool,
    pub(crate) cancelled: bool,
    pub(crate) agent_started: bool,
    pub(crate) failure_reported: bool,
}

impl ActiveRemotePrompt {
    pub(crate) fn begin(&mut self, id: String) {
        self.id = Some(id);
        self.run_id = None;
        self.error = None;
        self.acknowledged = false;
        self.cancelled = false;
        self.agent_started = false;
        self.failure_reported = false;
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

pub(crate) struct PendingRemoteSettlement {
    pub(crate) success: bool,
    pub(crate) error: Option<String>,
}

impl UiInteractionRequest {
    pub(crate) fn kind(&self) -> &InteractionKind {
        match self {
            Self::Local(request) => request.kind(),
            Self::Remote { kind, .. } | Self::RemoteHost { kind, .. } => kind,
        }
    }

    pub(crate) fn is_deferred(&self) -> bool {
        match self {
            Self::Local(request) => request.is_deferred(),
            Self::Remote { deferred, .. } | Self::RemoteHost { deferred, .. } => *deferred,
        }
    }

    pub(crate) fn is_pending(&self) -> bool {
        match self {
            Self::Local(request) => request.is_pending(),
            // The Core withdraws remote requests with RemoteInteractionResolved.
            Self::Remote { .. } | Self::RemoteHost { .. } => true,
        }
    }

    pub(crate) fn is_background(&self) -> bool {
        match self {
            Self::Local(request) => request.is_background(),
            Self::Remote { .. } | Self::RemoteHost { .. } => false,
        }
    }

    pub(crate) fn remote_id(&self) -> Option<u64> {
        match self {
            Self::Local(_) => None,
            Self::Remote { id, .. } | Self::RemoteHost { id, .. } => Some(*id),
        }
    }

    pub(crate) fn local_id(&self) -> Option<u64> {
        match self {
            Self::Local(request) => Some(request.id()),
            Self::Remote { .. } | Self::RemoteHost { .. } => None,
        }
    }

    pub(crate) fn host_scope(&self) -> Option<uuid::Uuid> {
        match self {
            Self::RemoteHost { scope, .. } => Some(*scope),
            _ => None,
        }
    }

    pub(crate) fn respond(
        self,
        response: InteractionResponse,
    ) -> Result<Option<RemoteInteractionReply>> {
        let host_scope = self.host_scope();
        match self {
            Self::Local(request) => {
                request.respond(response)?;
                Ok(None)
            }
            // A Core that predates forms reads only a typed answer.
            Self::Remote { id, kind, .. } | Self::RemoteHost { id, kind, .. } => {
                Ok(Some(RemoteInteractionReply {
                    id,
                    response: response.for_request(&kind),
                    host_scope,
                    ack: None,
                }))
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelCommand {
    Idle,
    User,
    Shutdown,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum QueueInputMode {
    Steer,
    FollowUp,
}

impl QueueInputMode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Steer => "Steering",
            Self::FollowUp => "Follow-up",
        }
    }

    pub(crate) fn command(self) -> &'static str {
        match self {
            Self::Steer => "/steer",
            Self::FollowUp => "/follow-up",
        }
    }
}

pub(crate) fn queue_mode_label(mode: QueueMode) -> &'static str {
    match mode {
        QueueMode::All => "all",
        QueueMode::OneAtATime => "one-at-a-time",
    }
}

pub(crate) fn next_queue_mode(mode: QueueMode) -> QueueMode {
    match mode {
        QueueMode::All => QueueMode::OneAtATime,
        QueueMode::OneAtATime => QueueMode::All,
    }
}

pub(crate) fn rpc_queue_mode(mode: QueueMode) -> RpcQueueMode {
    match mode {
        QueueMode::All => RpcQueueMode::All,
        QueueMode::OneAtATime => RpcQueueMode::OneAtATime,
    }
}

pub(crate) fn queue_mode_from_rpc(mode: RpcQueueMode) -> QueueMode {
    match mode {
        RpcQueueMode::All => QueueMode::All,
        RpcQueueMode::OneAtATime => QueueMode::OneAtATime,
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct QueuedInputRequest {
    pub(crate) mode: QueueInputMode,
    pub(crate) command: String,
    pub(crate) message: String,
    pub(crate) images: Vec<RawImageContent>,
    pub(crate) image_source_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueueRestoreReason {
    Interrupted,
    Dequeue,
}

pub(crate) struct QueueDraftRestore {
    pub(crate) messages: Vec<String>,
    pub(crate) matched_requests: Vec<QueuedInputRequest>,
    pub(crate) images: Vec<RawImageContent>,
    pub(crate) image_source_bytes: usize,
    pub(crate) unmatched_messages: usize,
    pub(crate) reason: QueueRestoreReason,
}

#[derive(Clone)]
pub(crate) struct ModelSwitchRequest {
    pub(crate) command: String,
    pub(crate) provider: String,
    pub(crate) model_id: String,
    pub(crate) speed: ModelSpeed,
}

#[derive(Clone)]
pub(crate) struct ThinkingLevelRequest {
    pub(crate) command: String,
    pub(crate) selection: ThinkingSelection,
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(crate) enum AutoAgentSetting {
    Compaction,
    Retry,
}

impl AutoAgentSetting {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Compaction => "automatic compaction",
            Self::Retry => "automatic retry",
        }
    }
}

pub(crate) struct AgentSettingCompletion {
    pub(crate) sync_id: u64,
    pub(crate) setting: AutoAgentSetting,
    pub(crate) enabled: Option<bool>,
    pub(crate) error: Option<String>,
    pub(crate) uncertain: bool,
}

#[derive(Clone)]
pub(crate) struct AgentSettingRequest {
    pub(crate) command: String,
    pub(crate) sync_id: u64,
    pub(crate) setting: AutoAgentSetting,
    pub(crate) enabled: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct SharedAgentSettingPending {
    pub(crate) sync_id: u64,
    pub(crate) setting: AutoAgentSetting,
    pub(crate) owner_tab_id: usize,
    pub(crate) uncertain: bool,
}

#[derive(Clone)]
pub(crate) struct ManualCompactionRequest {
    pub(crate) custom_instructions: Option<String>,
}

#[derive(Clone)]
pub(crate) struct SessionNameRequest {
    pub(crate) command: String,
    pub(crate) name: Option<String>,
    pub(crate) normalized: bool,
}

#[derive(Clone)]
pub(crate) struct SessionInfoRequest {
    pub(crate) session_name: Option<String>,
}

pub(crate) use vanora_core::protocol::CheckpointOptions as CheckpointRequest;

#[derive(Clone)]
pub(crate) enum SessionSettingRequest {
    /// A prompt the user submitted. Prompts share this channel with the settings so the
    /// worker applies every submission in the order it was sent; the TUI never has to
    /// wait for one submission before accepting the next.
    Prompt(TuiPrompt),
    /// Record what a `/btw` answer cost. It waits behind a running turn like any setting; the
    /// answer itself never joins the conversation.
    RecordSideQuestion(vanora_core::runtime::SideAnswer),
    Model(ModelSwitchRequest),
    CycleModel(ModelCycleDirection),
    Bash {
        command: String,
        exclude_from_context: bool,
    },
    AbortBash,
    Name(SessionNameRequest),
    EntryLabel {
        target: EntryId,
        label: Option<String>,
    },
    NavigateTree {
        target: EntryId,
        summarize: bool,
        custom_instructions: Option<String>,
        interrupt_running: bool,
    },
    LoadTree,
    Checkpoint(CheckpointRequest),
    CopyLastAssistant,
    LoadForkTargets(SessionId),
    ReloadWorkspaceResources,
    SessionInfo(SessionInfoRequest),
    Thinking(ThinkingLevelRequest),
    CycleThinkingLevel,
    Agent(AgentSettingRequest),
    RefreshAgentSettings {
        sync_id: u64,
    },
    CompactionTriggerPercent(Option<u8>),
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
    LoadScopedModels,
    SubagentRoleModel {
        role: String,
        model: Option<String>,
    },
    ScopedModels {
        models: Vec<ScopedModel>,
        save_default: bool,
    },
    /// Toggle model-specific image resizing in the owning session.
    ImageAutoResize {
        enabled: bool,
        save_default: bool,
    },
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
    /// Return the current workflow runs to the requesting tab.
    Workflows,
    /// Stop a running background workflow run.
    StopWorkflow {
        run_id: String,
    },
    /// Return the current background shell processes to the requesting tab.
    Processes,
    /// Steer a running subagent run, or queue a follow-up for it.
    SubagentMessage {
        task_id: String,
        message: String,
        follow_up: bool,
    },
    /// Stop a running subagent run and every agent in it.
    StopSubagent {
        task_id: String,
    },
    /// Read one agent's history from after a revision, or all of it.
    SubagentHistory {
        task_id: String,
        step: usize,
        after: Option<u64>,
    },
    /// Read what a team session did, unless its conversation is still at `known`.
    TeamHistory {
        session: String,
        known: Option<u64>,
    },
    /// Return team sessions and shared tasks to the requesting tab.
    Team,
    /// Record the tokens an automatic title took, once the session is idle.
    RecordSessionTitle(Arc<vanora_core::runtime::PendingSessionTitleUsage>),
    /// Join a team, the workspace's without a name, and return it as [`Self::Team`] does.
    TeamJoin {
        team: Option<String>,
    },
    /// Leave the team, and return it as [`Self::Team`] does.
    TeamLeave,
    /// Send a message to an independent team session.
    TeamMessage {
        session: String,
        message: String,
        mode: String,
    },
}

pub(crate) struct PendingRemotePrompt {
    pub(crate) text: String,
    pub(crate) image_count: usize,
}

pub(crate) enum PromptOutcome {
    Finished(Result<()>),
    Interrupted,
}

pub(crate) enum Action {
    None,
    Submit(crate::slash_commands::PromptSubmission),
    SubmitBash {
        command: String,
        exclude_from_context: bool,
    },
    Cancel,
    Respond(InteractionResponse),
    NewTab,
    OpenHost(String),
    HostTask(host_tasks::TaskAction),
    HostWorkspace(crate::hosts::HostWorkspaceAction),
    OpenRemote,
    SetRemoteSwitches(vanora_core::remote::devices::RemoteSwitches),
    OpenPairedDevices,
    RevokePairedDevice,
    ManageHost,
    PairHost(String),
    StartHost(hosts::HostTransport),
    CopyPairingInvitation(hosts::HostTransport, String),
    DecideRelayPairing(bool),
    ResumeTab(SessionId),
    OpenTree,
    OpenFork,
    OpenResume,
    RenameSession {
        session_id: SessionId,
        name: String,
    },
    DeleteSession(SessionId),
    SaveRemoteProjectPluginTrust(vanora_core::protocol::ProjectPluginTrustUpdate),
    CopyLastMessage,
    CopyTranscriptSelection,
    /// Copies the text selected inside a card's viewport.
    CopyCardSelection,
    CopyPromptSelection,
    /// Copies the working directory selected on the status band.
    CopyPathSelection,
    /// Runs a slash command the way a submitted one runs, without adding it to the prompt
    /// history: a control that stands for a command (the band's compaction icon) answers the way
    /// the command does.
    RunCommand(&'static str),
    ConfirmGoal,
    SaveGoalEdit,
    SetTreeLabel {
        target: EntryId,
        label: Option<String>,
    },
    NavigateTree {
        target: EntryId,
        summarize: bool,
        custom_instructions: Option<String>,
    },
    /// A `/checkpoint` list or restore the session worker runs.
    Checkpoint(CheckpointRequest),
    Suspend,
    CloseTab,
    /// Close a tab the history search opened and go back to the search's tab.
    ReturnToSearch,
    /// Steer, follow up or stop a subagent run, or refresh the workflow cells the sidebar lists.
    Subagent(SessionSettingRequest),
    NextTab,
    PreviousTab,
    CycleModel(ModelCycleDirection),
    CycleThinkingLevel,
    OpenModelPicker,
    Settings(SettingsRow),
    SaveFrameMargins(preferences::FrameMargins),
    SaveCompactionThreshold(Option<u8>),
    SelectModel {
        value: String,
        speed: ModelSpeed,
    },
    SaveRoleModel(Option<String>),
    PasteClipboard,
    ToggleProgressDetails,
    ToggleToolDetails,
    ToggleThinkingBlocks,
    SetThinking(ThinkingSelection),
    SaveThinkingLevel(ThinkingSelection),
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

pub(crate) enum DurableAction {
    Refresh,
    OpenDetail(i64),
    LoadNextPage {
        task_id: i64,
        conversation_id: i64,
        after: i64,
    },
}

pub(crate) enum AccessAction {
    Close,
    Refresh,
    Create(RemoteGrantPermission),
    BeginNamedCreate(RemoteGrantPermission),
    NameChar(char),
    NameBackspace,
    SubmitName,
    CancelName,
    MoveUp,
    MoveDown,
    BeginRevoke,
    Confirm,
    CancelConfirmation,
    AcknowledgeToken,
}
