//! Typed JSONL protocol for Vanora's headless runtime.
//!
//! Each command, response, interaction, or runtime event is a JSON object on
//! its own line. Readers split records on LF only and may strip a CR directly
//! before LF. Runtime events remain [`serde_json::Value`] here so this crate
//! does not depend on `vanora-core`.
//!
//! The command and response shapes follow Pi's headless RPC protocol while
//! keeping the interaction channel independent of Pi's extension UI system.
//! A successful `prompt` response reports acceptance (`started`, `queued`, or
//! `handled`); it does not report completion. Agent events continue as separate
//! JSONL records. On runtimes that expose a settled event, clients should wait
//! for it rather than treating a low-level `agent_end` as final when retry or
//! queued work may continue.
//!
//! This surface intentionally omits Pi RPC features tied to its extension and
//! interactive terminal systems, including extension UI request records,
//! extension errors, custom widgets/status, and TUI-only actions. It also omits
//! Pi commands outside the core headless operations represented here.
//!
//! In server mode, runtime events carry the initiating RPC `promptId` and a
//! server-generated `runId`. `session_settled` carries both IDs when the
//! current run ends. Its `outcome` is a [`SessionRunOutcome`]. RPC IDs correlate
//! requests and responses on a connection. The `runId` identifies a shared
//! execution across peers. The `agent_end` event ends one agent pass. A
//! retry or queued work may start another pass. Use `session_settled` to detect
//! when the run is over.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io;

pub mod ask;
pub mod browser_use;
pub mod commands;
pub mod computer_use;
pub mod connection;
pub mod durable;
pub mod host_capacity;
pub mod host_task;
pub mod lan;
pub mod participants;

pub use ask::{AskAnswer, AskOption, AskQuestion};
/// Managed-browser request types under their historical module name.
pub use browser_use as browser;
pub use participants::{
    ANY_PARTICIPANT_ID, InteractionTarget, MAX_PARTICIPANT_NAME_CHARS, MessageAuthor,
    MessageIntent, ParticipantRole, RoomMessageClass, SessionParticipant,
    validate_participant_name,
};
pub use subagent_catalog::{ResolvedSubagentModelInfo, SubagentRoleInfo, SubagentsCatalog};
pub mod projects;
pub mod provider_auth;
pub mod remote;
pub mod session_search;
pub mod subagent_catalog;
pub mod workspace;

/// Current Vanora server protocol version. The WebSocket subprotocol and HTTP
/// `protocolVersion` reject peers that do not understand session event
/// envelopes and reconnect cursors. Pi-compatible JSONL records stay unversioned.
pub const PROTOCOL_VERSION: u32 = 4;

/// Nesting budget inside the `get_tree` array. Serde JSON accepts at most
/// 127 nested containers and the RPC response and its `data` use two of them.
pub const MAX_RPC_TREE_JSON_DEPTH: usize = 125;

/// Maximum encoded Vanora JSON record accepted in one WebSocket message.
/// Keep the server and TUI message and frame limits aligned.
pub const MAX_WEBSOCKET_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum JSONL upload accepted by the HTTP session import route.
pub const MAX_SESSION_IMPORT_BYTES: usize = 32 * 1024 * 1024;

/// Maximum UTF-8 size of a published single-page HTML preview.
pub const MAX_HTML_PREVIEW_BYTES: usize = 128 * 1024;
/// Maximum UTF-8 length accepted for a server-side RPC idempotency key.
pub const MAX_RPC_REQUEST_ID_BYTES: usize = 256;
/// Maximum WebSocket write buffer, allowing one maximum-size message plus a
/// 256 KiB margin above Tungstenite's default 128 KiB write target.
pub const MAX_WEBSOCKET_WRITE_BUFFER_BYTES: usize = MAX_WEBSOCKET_MESSAGE_BYTES + 256 * 1024;

/// Prompt a session, optionally specifying how to queue it during streaming.
pub const COMMAND_PROMPT: &str = "prompt";
/// Queue an instruction for delivery before the next model call.
pub const COMMAND_STEER: &str = "steer";
/// Queue a prompt for after the current run completes.
pub const COMMAND_FOLLOW_UP: &str = "follow_up";
/// Abort the current operation and wait for the session to become idle.
pub const COMMAND_ABORT: &str = "abort";
/// Clear pending steering and follow-up messages.
pub const COMMAND_CLEAR_QUEUE: &str = "clear_queue";
/// Set the number of steering inputs consumed at each turn boundary.
pub const COMMAND_SET_STEERING_MODE: &str = "set_steering_mode";
/// Set the number of queued follow-ups consumed after each completed run.
pub const COMMAND_SET_FOLLOW_UP_MODE: &str = "set_follow_up_mode";
/// Set the reasoning effort for subsequent model requests.
pub const COMMAND_SET_THINKING_LEVEL: &str = "set_thinking_level";
/// Select the provider model for subsequent requests.
pub const COMMAND_SET_MODEL: &str = "set_model";
/// Cycle to the next authenticated chat model.
pub const COMMAND_CYCLE_MODEL: &str = "cycle_model";
/// Read the authenticated chat models available to the session.
pub const COMMAND_GET_AVAILABLE_MODELS: &str = "get_available_models";
/// Read the session model scope and its authenticated catalog.
pub const COMMAND_GET_SCOPED_MODELS: &str = "get_scoped_models";
/// Replace the session model scope.
pub const COMMAND_SET_SCOPED_MODELS: &str = "set_scoped_models";
/// The session's ordered model scope changed.
pub const EVENT_SCOPED_MODELS_CHANGED: &str = "scoped_models_changed";
/// Cycle to the next reasoning level supported by the selected model.
pub const COMMAND_CYCLE_THINKING_LEVEL: &str = "cycle_thinking_level";
/// Read the reasoning levels supported by the selected model.
pub const COMMAND_GET_AVAILABLE_THINKING_LEVELS: &str = "get_available_thinking_levels";
/// Enable or disable automatic context compaction.
pub const COMMAND_SET_AUTO_COMPACTION: &str = "set_auto_compaction";
/// Enable or disable automatic retries after transient provider failures.
pub const COMMAND_SET_AUTO_RETRY: &str = "set_auto_retry";
/// Enable or disable Ultracode multi-agent orchestration mode.
pub const COMMAND_SET_ULTRACODE: &str = "set_ultracode";
/// Set model request image resizing for the active Core session.
pub const COMMAND_SET_IMAGE_AUTO_RESIZE: &str = "set_image_auto_resize";
/// Apply a saved subagent role model to the active Core session.
pub const COMMAND_SET_SUBAGENT_ROLE_MODEL: &str = "set_subagent_role_model";
/// Select the provider transport for the active Core session.
pub const COMMAND_SET_TRANSPORT: &str = "set_transport";
/// Enable or disable install-telemetry attribution for the active Core session.
pub const COMMAND_SET_INSTALL_TELEMETRY: &str = "set_install_telemetry";
/// Set the automatic compaction threshold for the active Core session.
pub const COMMAND_SET_COMPACTION_TRIGGER: &str = "set_compaction_trigger";
/// Read the subscription quota of the account the session's provider uses.
pub const COMMAND_GET_PLAN_QUOTA: &str = "get_plan_quota";
/// Ask the Core to title an unnamed session from its first message.
pub const COMMAND_ENABLE_AUTOMATIC_TITLE: &str = "enable_automatic_title";
pub const COMMAND_ENABLE_TERMINAL_TOOLS: &str = "enable_terminal_tools";
/// The session's model request image resizing changed.
pub const EVENT_IMAGE_AUTO_RESIZE_CHANGED: &str = "image_auto_resize_changed";
/// Cancel a pending automatic retry without aborting the current prompt.
pub const COMMAND_ABORT_RETRY: &str = "abort_retry";
/// Answer a pending question or tool permission request and confirm delivery.
pub const COMMAND_REPLY_INTERACTION: &str = "reply_interaction";
/// Execute a user-requested shell command and stream its output.
pub const COMMAND_BASH: &str = "bash";
/// Abort a running direct bash command.
pub const COMMAND_ABORT_BASH: &str = "abort_bash";
/// Export the current persisted session as a standalone HTML file.
pub const COMMAND_EXPORT_HTML: &str = "export_html";
/// Set the current session's display name.
pub const COMMAND_SET_SESSION_NAME: &str = "set_session_name";
/// Set or clear the label on a session entry.
pub const COMMAND_SET_ENTRY_LABEL: &str = "set_entry_label";
/// Move the active session to another entry without creating a new session.
pub const COMMAND_NAVIGATE_TREE: &str = "navigate_tree";
/// List the session's checkpoints, or restore one after a confirmation.
pub const COMMAND_CHECKPOINT: &str = "checkpoint";
/// Read the team the session joined: its other members and its shared tasks.
pub const COMMAND_GET_TEAM: &str = "get_team";
/// Join a team: the workspace's, or one named across workspaces.
pub const COMMAND_JOIN_TEAM: &str = "join_team";
/// Leave the team the session joined.
pub const COMMAND_LEAVE_TEAM: &str = "leave_team";
/// Read workflow runs owned by the active session.
pub const COMMAND_GET_WORKFLOWS: &str = "get_workflows";
/// Stop an active workflow run owned by the active session.
pub const COMMAND_STOP_WORKFLOW: &str = "stop_workflow";
/// Read background shell processes owned by the active session.
pub const COMMAND_GET_PROCESSES: &str = "get_processes";
/// Stop a running background shell process owned by the active session.
pub const COMMAND_STOP_PROCESS: &str = "stop_process";
/// Queue a message for another team session on the same host.
pub const COMMAND_SEND_TEAM_MESSAGE: &str = "send_team_message";
/// Send steering or follow-up input to a running subagent run.
pub const COMMAND_SEND_SUBAGENT_MESSAGE: &str = "send_subagent_message";
/// Stop a running subagent run and every agent in it.
pub const COMMAND_STOP_SUBAGENT: &str = "stop_subagent";
/// Read what one agent of a subagent run did: its messages, reasoning, tool
/// calls and turns, all of them or only those changed after a revision.
pub const COMMAND_GET_SUBAGENT_HISTORY: &str = "get_subagent_history";
/// Read the authoritative subagent role catalog for the attached session.
pub const COMMAND_GET_SUBAGENTS: &str = "get_subagents";
/// Read what a registered team session did, from the conversation it saved.
pub const COMMAND_GET_TEAM_SESSION: &str = "get_team_session";
/// A current snapshot of the attached session's background subagent runs.
pub const EVENT_SUBAGENT_RUNS: &str = "subagent_runs";
/// The active branch changed and subscribers need a fresh history snapshot.
pub const EVENT_SESSION_HISTORY_CHANGED: &str = "session_history_changed";

/// A label on a session entry changed.
pub const EVENT_SESSION_ENTRY_LABEL_CHANGED: &str = "session_entry_label_changed";
/// Apply a user-requested goal mutation (set, pause, resume, clear).
pub const COMMAND_SET_GOAL: &str = "set_goal";
/// Apply a user-requested plan-mode mutation (on, off, set, status).
pub const COMMAND_SET_PLAN: &str = "set_plan";
/// Apply a user-requested permission preset.
pub const COMMAND_SET_PERMISSION_PRESET: &str = "set_permission_preset";
/// Whether automatic review handles calls that leave the session's
/// confinement.
pub const COMMAND_SET_PERMISSIONS: &str = "set_permissions";
/// Manually compact the current session context.
pub const COMMAND_COMPACT: &str = "compact";
/// Replace the current session with a fresh one. WebSocket peers stay
/// connected and are rebound to the new session when the command succeeds.
pub const COMMAND_NEW_SESSION: &str = "new_session";
/// Start a new session before a selected user message.
pub const COMMAND_FORK: &str = "fork";
/// Clone the current active branch into a new session.
pub const COMMAND_CLONE: &str = "clone";
/// Switch the live session to another persisted Vanora session file.
pub const COMMAND_SWITCH_SESSION: &str = "switch_session";
/// Read current session state.
pub const COMMAND_GET_STATE: &str = "get_state";
/// Read conversation messages.
pub const COMMAND_GET_MESSAGES: &str = "get_messages";
/// Read user-message entries that can be selected as session fork points.
pub const COMMAND_GET_FORK_MESSAGES: &str = "get_fork_messages";
/// Read persisted session entries.
pub const COMMAND_GET_ENTRIES: &str = "get_entries";
/// Read the session's branch tree.
pub const COMMAND_GET_TREE: &str = "get_tree";
/// Read a published HTML preview on the active branch.
pub const COMMAND_GET_HTML_PREVIEW: &str = "get_html_preview";
/// Read the most recent assistant text.
pub const COMMAND_GET_LAST_ASSISTANT_TEXT: &str = "get_last_assistant_text";
/// Read aggregate session message, token, and cost statistics.
pub const COMMAND_GET_SESSION_STATS: &str = "get_session_stats";
/// List commands available for invocation via prompts.
pub const COMMAND_GET_COMMANDS: &str = "get_commands";
/// Reload a session's workspace catalogs and context instructions.
pub const COMMAND_RELOAD_WORKSPACE_RESOURCES: &str = "reload_workspace_resources";
/// Register an owner-supplied local plugin directory with one live session.
pub const COMMAND_REGISTER_LOCAL_PLUGIN: &str = "register_local_plugin";
/// Revoke an owner-supplied local plugin directory from one live session.
pub const COMMAND_UNREGISTER_LOCAL_PLUGIN: &str = "unregister_local_plugin";
/// Session workspace resources have been refreshed.
pub const EVENT_WORKSPACE_RESOURCES_RELOADED: &str = "workspace_resources_reloaded";
/// Connected session participants changed.
pub const EVENT_SESSION_PARTICIPANTS_CHANGED: &str = "session_participants_changed";

/// Permission bundles a peer may apply to a session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionPreset {
    AskForApproval,
    ApproveForMe,
    ApproveForMeWithNetwork,
    FullAccess,
    ReadOnly,
    /// Axes chosen individually; not a bundle the pickers offer.
    Custom,
}

/// How much confinement the session's sandbox provides.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

/// When a call that cannot run inside the session's confinement may ask for
/// approval.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalPolicy {
    OnRequest,
    #[serde(rename = "untrusted")]
    UnlessTrusted,
    Granular(GranularApprovalPolicy),
    Never,
}

/// Which approval requests a granular policy may offer to the user.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct GranularApprovalPolicy {
    pub sandbox_approval: bool,
    pub rules: bool,
    pub project_mcp: bool,
    pub project_agents: bool,
}

/// The independent permission axes a session runs with.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionSettings {
    pub sandbox_mode: SandboxMode,
    pub approval_policy: ApprovalPolicy,
    #[serde(default)]
    pub auto_review: bool,
    /// Whether the session requests direct network access through its sandbox.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub network_access: bool,
}

/// Commands accepted by the headless runtime.
///
/// IDs are optional strings, matching Pi's client correlation behavior. The
/// runtime may handle commands concurrently, so clients should correlate by
/// ID rather than relying on response order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RpcCommand {
    Prompt {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        message: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Value>,
        #[serde(
            default,
            rename = "streamingBehavior",
            skip_serializing_if = "Option::is_none"
        )]
        streaming_behavior: Option<StreamingBehavior>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<MessageIntent>,
    },
    Steer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        message: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Value>,
    },
    FollowUp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        message: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<MessageIntent>,
    },
    Abort {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    ClearQueue {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    SetSteeringMode {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        mode: RpcQueueMode,
    },
    SetFollowUpMode {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        mode: RpcQueueMode,
    },
    SetThinkingLevel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        level: RpcThinkingChoice,
    },
    SetModel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        provider: String,
        #[serde(rename = "modelId")]
        model_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fast: Option<bool>,
    },
    CycleModel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Direction defaults to forward for peers that predate reverse cycling.
        #[serde(default, skip_serializing_if = "is_forward_cycle_direction")]
        direction: RpcCycleDirection,
    },
    GetAvailableModels {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    GetScopedModels {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    SetScopedModels {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        models: Vec<RpcScopedModel>,
        #[serde(default, rename = "saveDefault", skip_serializing_if = "is_false")]
        save_default: bool,
    },
    CycleThinkingLevel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    GetAvailableThinkingLevels {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    SetAutoCompaction {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        enabled: bool,
    },
    SetAutoRetry {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        enabled: bool,
    },
    SetUltracode {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        enabled: bool,
    },
    SetImageAutoResize {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        enabled: bool,
        #[serde(default, rename = "saveDefault", skip_serializing_if = "is_false")]
        save_default: bool,
    },
    /// Use a role model the user saved for later subagents of this session.
    /// `model` clears the role's saved model when absent. Like the other
    /// preference commands below, it waits for an active turn to end.
    SetSubagentRoleModel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        role: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// Select the transport for the session's subsequent provider requests.
    SetTransport {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        transport: RpcTransport,
    },
    /// Enable or disable Vanora's install-telemetry attribution for the
    /// session's subsequent provider requests.
    SetInstallTelemetry {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        enabled: bool,
    },
    /// Set the context percentage that triggers automatic compaction, or
    /// clear it to use the default.
    SetCompactionTrigger {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        percent: Option<u8>,
    },
    /// Read the subscription quota of the account the session's provider
    /// uses. The reply's `quota` is null when the provider reports none.
    GetPlanQuota {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Title the session from its first user message, if it has none by
    /// then. A Core titles only sessions a client asked it to, so frontends
    /// that never titled their conversations keep them unnamed.
    EnableAutomaticTitle {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Give the session the tools a terminal running it on the Core's machine
    /// gave it: `session_search` over the saved sessions, and this machine's
    /// own desktop as a computer-use target. A terminal on that machine sends
    /// it with the owner's credentials; a Core offers neither to other
    /// clients' sessions.
    EnableTerminalTools {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    AbortRetry {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    ReplyInteraction {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "interactionId")]
        interaction_id: u64,
        response: InteractionResponse,
    },
    Bash {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        command: String,
        #[serde(
            default,
            rename = "excludeFromContext",
            skip_serializing_if = "is_false"
        )]
        exclude_from_context: bool,
    },
    AbortBash {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    ExportHtml {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(
            default,
            rename = "outputPath",
            skip_serializing_if = "Option::is_none"
        )]
        output_path: Option<String>,
    },
    SetSessionName {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        name: String,
    },
    SetEntryLabel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "entryId")]
        entry_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    NavigateTree {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "entryId")]
        entry_id: String,
        #[serde(default)]
        options: NavigateTreeOptions,
    },
    /// List the session's checkpoints, or restore one: its conversation, its
    /// files, or both.
    Checkpoint {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        options: CheckpointOptions,
    },
    GetTeam {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    JoinTeam {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// The team to join; the workspace's when left out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        team: Option<String>,
    },
    LeaveTeam {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    GetWorkflows {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    StopWorkflow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "runId")]
        run_id: String,
    },
    GetProcesses {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    StopProcess {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "sessionId")]
        session_id: String,
    },
    SendTeamMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        session: String,
        message: String,
        mode: String,
    },
    SendSubagentMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "taskId")]
        task_id: String,
        message: String,
        /// When the run's agents read the message; steering when left out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<SubagentMessageMode>,
    },
    StopSubagent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "taskId")]
        task_id: String,
    },
    GetSubagentHistory {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "taskId")]
        task_id: String,
        /// The agent's index in the run; the first agent when left out.
        #[serde(default)]
        step: usize,
        /// The revision of the last page read: only entries changed after it
        /// are returned. Every entry when left out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<u64>,
    },
    GetSubagents {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    GetTeamSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// The registered team session's ID.
        session: String,
        /// The revision of the last read: an unchanged conversation is
        /// answered without its entries.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        known: Option<u64>,
    },
    SetGoal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Goal tool input, for example `{"action":"set","objective":"…"}`.
        input: Value,
    },
    SetPlan {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Plan action input, for example `{"action":"on"}`.
        input: Value,
    },
    SetPermissionPreset {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        preset: PermissionPreset,
    },
    /// Apply a preset and/or explicit permission axes. A preset expands first
    /// and explicit fields override it.
    SetPermissions {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preset: Option<PermissionPreset>,
        #[serde(
            default,
            rename = "sandboxMode",
            skip_serializing_if = "Option::is_none"
        )]
        sandbox_mode: Option<SandboxMode>,
        #[serde(
            default,
            rename = "approvalPolicy",
            skip_serializing_if = "Option::is_none"
        )]
        approval_policy: Option<ApprovalPolicy>,
        #[serde(
            default,
            rename = "autoReview",
            skip_serializing_if = "Option::is_none"
        )]
        auto_review: Option<bool>,
        #[serde(
            default,
            rename = "networkAccess",
            skip_serializing_if = "Option::is_none"
        )]
        network_access: Option<bool>,
    },
    Compact {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(
            default,
            rename = "customInstructions",
            skip_serializing_if = "Option::is_none"
        )]
        custom_instructions: Option<String>,
    },
    NewSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(
            default,
            rename = "parentSession",
            skip_serializing_if = "Option::is_none"
        )]
        parent_session: Option<String>,
    },
    /// Create a new session ending immediately before a selected user entry.
    Fork {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "entryId")]
        entry_id: String,
    },
    /// Clone the current active branch into a new session.
    Clone {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Replace the live session with the session stored at `sessionPath`.
    SwitchSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "sessionPath")]
        session_path: String,
    },
    GetState {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Read messages on the selected session branch. Without `limit` the
    /// full branch is returned; `limit` requests one recent history page.
    GetMessages {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Maximum entries in the returned recent page. Omitted for the full
        /// branch so older peers keep their existing behavior.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    /// Read user messages from persisted entries for branch selection.
    GetForkMessages {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, rename = "activeBranchOnly", skip_serializing_if = "is_false")]
        active_branch_only: bool,
        #[serde(
            default,
            rename = "includeImages",
            skip_serializing_if = "Option::is_none"
        )]
        include_images: Option<bool>,
    },
    /// Read persisted entries in append order. `since` is an entry ID whose
    /// record is excluded from the returned suffix.
    GetEntries {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<String>,
    },
    /// Read the complete parent-linked session tree.
    GetTree {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Read a published interactive HTML preview on the active branch by ID.
    GetHtmlPreview {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "previewId")]
        preview_id: String,
    },
    /// Read the latest assistant text on the selected session branch.
    GetLastAssistantText {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    GetSessionStats {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    GetCommands {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    ReloadWorkspaceResources {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    RegisterLocalPlugin {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "pluginPath")]
        plugin_path: String,
    },
    UnregisterLocalPlugin {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(rename = "pluginPath")]
        plugin_path: String,
    },
}

/// Updated command metadata and context status after a workspace resource reload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReloadWorkspaceResourcesResult {
    pub context_changed: bool,
    pub command_catalog: Value,
}

impl RpcCommand {
    /// Return the optional client-supplied correlation ID.
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Prompt { id, .. }
            | Self::Steer { id, .. }
            | Self::FollowUp { id, .. }
            | Self::Abort { id }
            | Self::ClearQueue { id }
            | Self::SetSteeringMode { id, .. }
            | Self::SetFollowUpMode { id, .. }
            | Self::SetThinkingLevel { id, .. }
            | Self::SetModel { id, .. }
            | Self::CycleModel { id, .. }
            | Self::GetAvailableModels { id }
            | Self::GetScopedModels { id }
            | Self::SetScopedModels { id, .. }
            | Self::CycleThinkingLevel { id }
            | Self::GetAvailableThinkingLevels { id }
            | Self::SetAutoCompaction { id, .. }
            | Self::SetAutoRetry { id, .. }
            | Self::SetUltracode { id, .. }
            | Self::SetImageAutoResize { id, .. }
            | Self::SetSubagentRoleModel { id, .. }
            | Self::SetTransport { id, .. }
            | Self::SetInstallTelemetry { id, .. }
            | Self::SetCompactionTrigger { id, .. }
            | Self::GetPlanQuota { id }
            | Self::EnableAutomaticTitle { id }
            | Self::EnableTerminalTools { id }
            | Self::AbortRetry { id }
            | Self::ReplyInteraction { id, .. }
            | Self::Bash { id, .. }
            | Self::AbortBash { id }
            | Self::ExportHtml { id, .. }
            | Self::SetSessionName { id, .. }
            | Self::SetEntryLabel { id, .. }
            | Self::NavigateTree { id, .. }
            | Self::Checkpoint { id, .. }
            | Self::GetTeam { id }
            | Self::JoinTeam { id, .. }
            | Self::LeaveTeam { id }
            | Self::GetWorkflows { id }
            | Self::StopWorkflow { id, .. }
            | Self::GetProcesses { id }
            | Self::StopProcess { id, .. }
            | Self::SendTeamMessage { id, .. }
            | Self::SendSubagentMessage { id, .. }
            | Self::StopSubagent { id, .. }
            | Self::GetSubagentHistory { id, .. }
            | Self::GetTeamSession { id, .. }
            | Self::GetSubagents { id }
            | Self::SetGoal { id, .. }
            | Self::SetPlan { id, .. }
            | Self::SetPermissionPreset { id, .. }
            | Self::SetPermissions { id, .. }
            | Self::Compact { id, .. }
            | Self::NewSession { id, .. }
            | Self::Fork { id, .. }
            | Self::Clone { id }
            | Self::SwitchSession { id, .. }
            | Self::GetState { id }
            | Self::GetMessages { id, .. }
            | Self::GetForkMessages { id, .. }
            | Self::GetEntries { id, .. }
            | Self::GetTree { id }
            | Self::GetHtmlPreview { id, .. }
            | Self::GetLastAssistantText { id }
            | Self::GetSessionStats { id }
            | Self::GetCommands { id }
            | Self::ReloadWorkspaceResources { id }
            | Self::RegisterLocalPlugin { id, .. }
            | Self::UnregisterLocalPlugin { id, .. } => id.as_deref(),
        }
    }
}

/// Number of queued inputs consumed at each queue boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RpcQueueMode {
    All,
    OneAtATime,
}

/// Provider transports a session can prefer, spelled like the `transport`
/// setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RpcTransport {
    Sse,
    Websocket,
    WebsocketCached,
    Auto,
}

/// Thinking level accepted by `set_thinking_level` and returned by `get_state`.
///
/// `persistent` is available on models that advertise it (such as `gpt-6.3-astra`
/// or models with a `thinkingLevelMap.persistent` entry) and otherwise clamps to
/// the highest supported level.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RpcThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Persistent,
}

/// The thinking level `set_thinking_level` selects: a level, or `"default"`
/// for the model's own, which follows the model when it changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcThinkingChoice {
    Level(RpcThinkingLevel),
    ModelDefault(ModelDefaultThinking),
}

/// The `"default"` thinking level of [`RpcThinkingChoice`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelDefaultThinking {
    Default,
}

impl From<RpcThinkingLevel> for RpcThinkingChoice {
    fn from(level: RpcThinkingLevel) -> Self {
        Self::Level(level)
    }
}

/// Direction used by `cycle_model` to walk the ordered model list.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RpcCycleDirection {
    #[default]
    Forward,
    Backward,
}

fn is_forward_cycle_direction(direction: &RpcCycleDirection) -> bool {
    *direction == RpcCycleDirection::Forward
}

/// How to handle a prompt received while the agent is streaming.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum StreamingBehavior {
    #[serde(rename = "steer")]
    Steer,
    #[serde(rename = "followUp")]
    FollowUp,
}

/// Prompt preflight disposition returned before any long-running work settles.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptDisposition {
    /// The prompt started a run immediately.
    Started,
    /// The prompt was accepted into a steering/follow-up queue.
    Queued,
    /// An input handler consumed the prompt without starting a regular run.
    Handled,
}

/// Disposition returned by `steer` and `follow_up` commands.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedInputDisposition {
    Queued,
    Handled,
}

/// Result data for an accepted `prompt` command. Acceptance is separate from
/// completion, which is reported through subsequent event records.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PromptResult {
    pub disposition: PromptDisposition,
}

/// Result data returned by `steer` or `follow_up`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QueuedInputResult {
    pub disposition: QueuedInputDisposition,
}

/// Result data returned by `clear_queue`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClearQueueResult {
    #[serde(default)]
    pub steering: Vec<String>,
    #[serde(default, rename = "followUp")]
    pub follow_up: Vec<String>,
}

/// Result data returned by a successful manual `compact` command.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactResult {
    /// Local summaries are returned verbatim; opaque provider checkpoints do
    /// not have a textual summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub tokens_before: u64,
    pub estimated_tokens_after: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_kept_entry_id: Option<String>,
    pub retained_messages: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
}

/// Result data returned by `new_session`; a lifecycle hook may veto the switch.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSessionResult {
    #[serde(default)]
    pub cancelled: bool,
    /// The persisted ID of the newly active session, when the frontend owns
    /// persistent sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Result data returned by `switch_session`. A cancelled switch leaves the
/// previous session active.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchSessionResult {
    #[serde(default)]
    pub cancelled: bool,
}

/// A model in the session's cycling order, with an optional pinned reasoning level.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcScopedModel {
    pub provider: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<RpcThinkingLevel>,
}

/// Model scope and the redacted, authenticated model catalog for the same session.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcModelScope {
    pub models: Vec<RpcScopedModel>,
    pub available: Vec<Value>,
}

/// The current headless session state exposed by Vanora's Rust runtime.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcSessionState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional display name stored in session metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    /// The configured model selected on the active branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Value>,
    #[serde(default)]
    pub message_count: usize,
    /// Whether this live session has an active run or queued work. Snapshot-only
    /// readers may omit the field when the runtime is not attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_busy: Option<bool>,
    /// Whether a direct RPC Bash command is running in the session worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_bash_running: Option<bool>,
    /// Whether manual or automatic context compaction is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_compacting: Option<bool>,
    /// Number of queued steering and follow-up messages. Snapshot-only readers
    /// may omit the field when the runtime queue is not attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_message_count: Option<usize>,
    /// Number of steering messages awaiting delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_steering_count: Option<usize>,
    /// Number of follow-up messages awaiting delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_follow_up_count: Option<usize>,
    /// Texts of the steering messages awaiting delivery, in delivery order.
    /// Snapshot-only readers may omit the field when the runtime queue is not
    /// attached; a missing field means the texts are unknown, not that the
    /// queue is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_steering: Option<Vec<String>>,
    /// Texts of the follow-up messages awaiting delivery, in delivery order.
    /// Omitted and interpreted like [`Self::pending_steering`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_follow_up: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_mode: Option<RpcQueueMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_up_mode: Option<RpcQueueMode>,
    /// Explicit active-branch thinking level. Omitted when the provider/model
    /// default remains in effect and no explicit branch setting was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<RpcThinkingLevel>,
    /// Whether automatic context compaction is enabled for this session.
    #[serde(default = "default_true")]
    pub auto_compaction_enabled: bool,
    /// Whether automatic transient-error retries are enabled for this session.
    #[serde(default = "default_true")]
    pub auto_retry_enabled: bool,
    /// Whether Ultracode multi-agent orchestration mode is enabled for this session.
    #[serde(default)]
    pub ultracode_enabled: bool,
    /// Whether model request images are resized. Absent on older Cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_resize_images: Option<bool>,
    #[serde(default)]
    pub goal: Value,
    #[serde(default)]
    pub todos: Value,
    #[serde(default)]
    pub plan: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_preset: Option<PermissionPreset>,
    /// The axes in force; present when the runtime reports them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<PermissionSettings>,
    /// Effective session capabilities reported by the command execution host.
    /// Missing on older servers and when no live report is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_capabilities: Option<Value>,
    /// Currently connected participants in a shared server session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub participants: Option<Vec<SessionParticipant>>,
}

/// A path relative to the active session's workspace, with no file contents.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacePathCompletion {
    pub path: String,
    pub is_directory: bool,
}

/// The attached workspace's reviewable plugin hashes and matching saved trust.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPluginTrust {
    pub workspace: String,
    pub plugins: Vec<(String, String)>,
    pub trusted: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub signatures: std::collections::BTreeMap<String, PluginSignatureStatus>,
}

/// Result of authenticating a package against the user's configured publishers.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PluginSignatureStatus {
    Unsigned,
    Verified { signer: String },
    UnknownSigner { signer: String },
    Invalid,
}

/// An explicit decision about the exact package hashes displayed to the user.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectPluginTrustUpdate {
    pub workspace: String,
    pub reviewed: Vec<(String, String)>,
    pub trusted: bool,
}

/// WebSocket subprotocol of `GET /v2/sessions/events`.
pub const SESSION_LIST_SUBPROTOCOL: &str = "vanora.sessions.v1";

/// A frame of `GET /v2/sessions/events`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionListEvent {
    /// Sent when the socket opens and after a session is created, imported,
    /// renamed, archived, restored or deleted. A device lists its sessions
    /// again over HTTP when the revision differs from the `listRevision` its
    /// last listing reported. The revision is opaque: compare it for equality
    /// only.
    SessionsChanged { revision: String },
    /// Every session that is not idle. Sent when the socket opens and after
    /// each change, and replaces what the frame before said.
    SessionsActive { sessions: Vec<SessionActivity> },
}

/// What an open session is doing, for a list of sessions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionActivity {
    pub session_id: String,
    pub running: bool,
    /// Messages that wait until the agent takes them in.
    pub pending_message_count: usize,
}

/// Persisted session metadata for a server's session-list response.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionListItem {
    pub session_id: String,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    /// Timestamp of the newest user or assistant message on the selected branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_at_ms: Option<u64>,
    /// Short preview used to name untitled sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_message_preview: Option<String>,
    /// Session this one branched from, when visible to the authenticated principal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    pub entry_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_leaf: Option<String>,
    /// Time this session was archived, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at_ms: Option<u64>,
    /// The session's working directory on the Core's host, which a client on
    /// that host uses to scope its session picker to the current folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The team an open session is in. Such a session is listed even before
    /// its first message, when nothing of it is saved yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
}

/// The host-rendered sandbox report for an attached workspace.
#[derive(Debug, Deserialize, Serialize)]
pub struct SandboxHostStatus {
    pub markdown: String,
    pub headline: String,
    /// The host's configured sandbox, independent of a session's approvals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Value>,
}

/// Result of archiving or restoring a server-owned session.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionArchiveResponse {
    pub protocol_version: u32,
    pub session_id: String,
    /// Present while the session is archived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at_ms: Option<u64>,
}

fn default_true() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !value
}

/// Result data for `get_messages`. Message values remain opaque to avoid
/// coupling the protocol crate to internal model representations.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GetMessagesResult {
    #[serde(default)]
    pub messages: Vec<Value>,
    /// Set when older messages remain on the active branch. The value is an
    /// entry ID to pass as the exclusive `before` anchor to the session
    /// history endpoint.
    #[serde(
        rename = "olderBefore",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub older_before: Option<String>,
}

/// One user message that can be selected as a fork point.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkMessage {
    pub entry_id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Value>,
}

/// Options for navigating within a session tree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NavigateTreeOptions {
    /// Summarize the abandoned path before switching leaves.
    #[serde(default)]
    pub summarize: bool,
    /// Additional focus, or a replacement prompt when `replace_instructions`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    /// Replace the built-in summary instructions instead of appending to them.
    #[serde(default)]
    pub replace_instructions: bool,
    /// Label applied to the summary entry, or to the target without a summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// The label stored for a particular session entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryLabelResult {
    pub entry_id: String,
    pub label: Option<String>,
    pub label_timestamp: Option<String>,
}

/// Which part of a checkpoint a restore applies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckpointScope {
    /// Restore the tracked files only, leaving the conversation where it is.
    Files,
    /// Move the conversation back to the checkpoint without touching files.
    Conversation,
    /// Restore the conversation and the tracked files together.
    #[default]
    Both,
}

/// A request to list the session's checkpoints or restore one of them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum CheckpointOptions {
    /// List the checkpoints a restore can target, newest first.
    List,
    /// Restore the checkpoint recorded for `target_id`.
    Restore {
        target_id: String,
        #[serde(default)]
        scope: CheckpointScope,
        /// Echo of the confirmation token from the preview, when a restore
        /// needs one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirmation: Option<String>,
    },
}

/// One checkpoint a session can restore.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointPoint {
    /// The entry ID a restore targets.
    pub id: String,
    pub label: String,
    /// Whether the checkpoint recorded files; `false` is conversation only.
    pub files: bool,
}

/// One file a restore would change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointFilePreview {
    pub path: String,
    /// The operation the restore performs, for example `restore` or `delete`.
    pub action: String,
    /// The change the restore applies to the file.
    pub patch: String,
}

/// The prompt restored into the editor alongside a checkpoint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointPrompt {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Value>,
}

/// Result of a `checkpoint` command, tagged by the state it reports.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum CheckpointReply {
    /// The checkpoints a restore can target.
    List {
        #[serde(default)]
        points: Vec<CheckpointPoint>,
    },
    /// The restore needs the confirmation token echoed back before it runs.
    Confirm {
        confirmation: String,
        message: String,
        #[serde(default)]
        files: Vec<CheckpointFilePreview>,
    },
    /// The restore finished. Only the files shown by the restore plan were affected.
    Applied {
        files: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<CheckpointPrompt>,
    },
    /// The restore could not run because the files changed since the
    /// checkpoint was recorded.
    Conflict {
        message: String,
        #[serde(default)]
        paths: Vec<String>,
    },
    /// Nothing in this session can be restored.
    Unavailable { message: String },
}

/// Receipt for dispatching a team or subagent message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMessageReply {
    pub message: String,
}

/// When a subagent run's agents read a message sent to it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentMessageMode {
    /// At the agents' next turn boundary, changing what they do next.
    #[default]
    Steer,
    /// When the agents would otherwise stop, as more work.
    FollowUp,
}

/// Lifecycle state of a background shell session owned by the active conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundProcessStatus {
    Running,
    Exited,
}

/// Read-only snapshot of a background shell session started by `bash`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundProcessSnapshot {
    pub session_id: String,
    pub command: String,
    pub working_directory: String,
    pub status: BackgroundProcessStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub timed_out: bool,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_preview: String,
}

impl BackgroundProcessSnapshot {
    pub fn is_running(&self) -> bool {
        self.status == BackgroundProcessStatus::Running
    }

    pub fn is_failed(&self) -> bool {
        self.status == BackgroundProcessStatus::Exited
            && (self.timed_out || self.exit_code != Some(0))
    }

    pub fn elapsed_ms(&self, now_ms: u64) -> u64 {
        self.ended_at_ms
            .unwrap_or(now_ms)
            .saturating_sub(self.started_at_ms)
    }
}

/// The result of moving within a session tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NavigateTreeReply {
    pub changed: bool,
    pub editor_text: Option<String>,
}

/// Result data for `get_fork_messages`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetForkMessagesResult {
    #[serde(default)]
    pub messages: Vec<ForkMessage>,
}

/// Result data for `get_entries`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetEntriesResult {
    #[serde(default)]
    pub entries: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf_id: Option<String>,
}

/// Default number of entries requested in a session history page.
pub const DEFAULT_SESSION_HISTORY_PAGE_ENTRIES: usize = 50;
/// Maximum number of entries accepted in a session history page request.
pub const MAX_SESSION_HISTORY_PAGE_ENTRIES: usize = 200;
/// Soft byte target for one history page. A single larger entry is still returned
/// intact so the history cursor can move past it.
pub const TARGET_SESSION_HISTORY_PAGE_BYTES: usize = 1024 * 1024;

/// Marks a snapshot with only the recent entries on its active branch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecentHistory {
    /// Fetch older ancestors strictly before this entry. Its absence means
    /// the recent entries already reach the root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_before: Option<String>,
}

/// A page of ancestors preceding an entry on a saved session branch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHistoryPageResponse {
    pub protocol_version: u32,
    pub session_id: String,
    /// The requested anchor, excluded from this page.
    pub before: String,
    /// A contiguous window in ancestor-to-descendant order.
    pub entries: Vec<Value>,
    /// The first returned entry when older ancestors remain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_before: Option<String>,
}

/// Transient activity of a prompt run captured at the session snapshot cursor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionActiveRun {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_id: Option<String>,
    /// Opaque submission reference used to attribute a separate run on resync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<usize>,
    /// Runtime event payloads in emission order for rebuilding active output.
    #[serde(default)]
    pub events: Vec<RpcEvent>,
    /// Whether the server omitted transient activity to bound the snapshot.
    #[serde(default)]
    pub truncated: bool,
}

/// Terminal state of a server-managed prompt run.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRunOutcome {
    /// The run finished normally.
    Completed,
    /// The run settled after cancellation.
    Aborted,
    /// The run ended with an error.
    Failed,
    /// The server recovered an unfinished run without a recorded outcome.
    Interrupted,
}

/// The most recent terminal prompt run recorded for a session.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRunSummary {
    pub run_id: String,
    pub outcome: SessionRunOutcome,
    /// True when the multi-user router classified the message as human chitchat
    /// and settled without generating an assistant turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub silent: bool,
}

/// Live activity of a direct RPC Bash command at the session snapshot cursor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionActiveBash {
    /// Server-issued identifier shared by the command's activity events.
    pub execution_id: String,
    /// Original RPC command ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub command: String,
    #[serde(default)]
    pub command_truncated: bool,
    #[serde(default)]
    pub exclude_from_context: bool,
    /// Bounded output tail captured through the snapshot cursor.
    #[serde(default)]
    pub output: String,
    /// Whether the server omitted earlier output.
    #[serde(default)]
    pub truncated: bool,
}

/// The most recent settled direct RPC Bash command in a session worker.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionBashSummary {
    pub execution_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Whether the RPC Bash operation produced a command result.
    pub success: bool,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What started a context compaction attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionCompactionReason {
    Manual,
    Threshold,
    Overflow,
}

/// How one context compaction attempt settled.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionCompactionOutcome {
    Completed,
    Skipped,
    Aborted,
    Failed,
}

/// Live context compaction activity at the session snapshot cursor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionActiveCompaction {
    /// Server-issued identifier shared by the attempt's activity events.
    pub compaction_id: String,
    pub reason: SessionCompactionReason,
    /// Prompt run that initiated automatic compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Original RPC correlation ID for manual compaction, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_id: Option<String>,
}

/// The most recent settled compaction attempt in a session worker.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCompactionSummary {
    #[serde(flatten)]
    pub activity: SessionActiveCompaction,
    pub outcome: SessionCompactionOutcome,
    /// Whether the agent will retry the interrupted model request.
    #[serde(default)]
    pub will_retry: bool,
    /// Bounded diagnostic for a failed attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Session state, history, and live activity captured at one event cursor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshotResponse {
    pub protocol_version: u32,
    /// Pass this cursor as `after` when opening the session's event stream.
    pub cursor: u64,
    pub state: RpcSessionState,
    /// The latest live estimate, or the session statistics estimate between runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<Value>,
    /// Prompt run activity to display alongside the persisted entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_run: Option<SessionActiveRun>,
    /// Most recent terminal prompt run available at this cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<SessionRunSummary>,
    /// Direct RPC Bash activity to display alongside the persisted entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_bash: Option<SessionActiveBash>,
    /// Most recent direct RPC Bash result available at this cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_bash: Option<SessionBashSummary>,
    /// Manual or automatic compaction running at this cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_compaction: Option<SessionActiveCompaction>,
    /// Most recent settled compaction attempt available at this cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_compaction: Option<SessionCompactionSummary>,
    /// Present when `entries` contains only a recent active-branch window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_history: Option<SessionRecentHistory>,
    /// Entries in append order and the ID of the active leaf. In a recent
    /// snapshot the entries instead follow the active branch through its leaf.
    #[serde(flatten)]
    pub entries: GetEntriesResult,
}

/// Result data for `get_tree`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetTreeResult {
    #[serde(default)]
    pub tree: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf_id: Option<String>,
}

/// Result data for `get_html_preview`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetHtmlPreviewResult {
    pub preview_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
}

/// Result data for `get_last_assistant_text`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GetLastAssistantTextResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Aggregate counts and usage from all message entries in the session tree.
/// Reported local-summary or Codex server-compaction usage is counted from the
/// persisted checkpoint. `sessionFile` and `contextUsage` are returned as
/// `null` because the store has no Pi-compatible file path or active-context
/// estimate.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetSessionStatsResult {
    pub session_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub user_messages: usize,
    pub assistant_messages: usize,
    pub tool_calls: usize,
    pub tool_results: usize,
    pub total_messages: usize,
    pub tokens: SessionStatsTokens,
    pub cost: f64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cost_by_model: BTreeMap<String, f64>,
    /// Cache counters and reporting coverage for models with prompt usage.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cache_by_model: BTreeMap<String, SessionCacheUsage>,
    /// Usage attributed to each kind of model request in the session.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cache_by_source: BTreeMap<String, SessionCacheUsage>,
    pub context_usage: Option<Value>,
}

/// Prompt cache usage grouped by model or request purpose.
/// `knownRead` and `knownWrite` say whether the counted usage reported the cache at all, so a
/// label whose provider never counts cached prompt tokens reads as unknown, not as a measured
/// zero.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCacheUsage {
    /// All input tokens, including cache reads and writes.
    #[serde(default)]
    pub prompt: u64,
    /// Input tokens in requests whose provider reported a cache read count.
    #[serde(default)]
    pub reported_prompt: u64,
    pub read: u64,
    pub write: u64,
    #[serde(default)]
    pub known_read: bool,
    #[serde(default)]
    pub known_write: bool,
}

/// Token buckets reported by `get_session_stats`.
///
/// `cacheRead` and `cacheWrite` keep their count type and stay zero when nothing was counted.
/// `cacheReadKnown` and `cacheWriteKnown` then say whether those zeros were counted or merely
/// unreported, respectively.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatsTokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    #[serde(default)]
    pub cache_read_known: bool,
    #[serde(default)]
    pub cache_write_known: bool,
    pub total: u64,
}

/// Standard success or failure response emitted for a command.
///
/// On success, `data` is omitted when the command has no result. On failure,
/// `error` contains the command error. Parse errors use `command: "parse"` and
/// omit `id` because no valid command ID was available.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcResponse {
    #[serde(rename = "type")]
    pub response_type: ResponseType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub command: String,
    pub success: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Reference shared with session subscribers without exposing the submitter's
/// private idempotency key. To use it for origin matching, the submitting
/// frontend must generate an unpredictable key and persist it before sending.
pub(crate) fn request_submission_ref(request_id: &str) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    let mut reference = String::with_capacity(64);
    for byte in Sha256::digest(request_id.as_bytes()) {
        write!(reference, "{byte:02x}").expect("format into a string");
    }
    reference
}

/// Optional WebSocket envelope for a stable, retry-safe RPC request.
///
/// `requestId` is distinct from the command's optional `id`: it identifies an
/// operation across reconnects, while `id` correlates one response on one
/// connection. The server retains the request outcome in memory and persists
/// request claims for stored sessions.
///
/// An isolated prompt also carries `id` at the outer level so an older peer
/// can correlate its unknown-record rejection without executing the prompt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcRequestEnvelope {
    #[serde(rename = "type")]
    pub request_type: RpcRequestType,
    /// The command's response correlation ID, derived by
    /// [`RpcRequestEnvelope::isolated_prompt`] so an older peer can correlate
    /// its unknown-type rejection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub request_id: String,
    pub command: RpcCommand,
}

impl RpcRequestEnvelope {
    /// Construct a retry-safe WebSocket request envelope.
    pub fn new(request_id: impl Into<String>, command: RpcCommand) -> Self {
        Self {
            request_type: RpcRequestType::Request,
            id: None,
            request_id: request_id.into(),
            command,
        }
    }

    /// Construct an isolated-prompt envelope for one IM chat run.
    ///
    /// The server answers through the enclosed command's own correlation ID
    /// like any other prompt. The outer `id` is derived from `command.id`
    /// solely so a peer without isolated-prompt support, which rejects the
    /// unknown outer type, produces a correlated failure that clears the
    /// sender's outstanding request.
    pub(crate) fn isolated_prompt(request_id: impl Into<String>, command: RpcCommand) -> Self {
        Self {
            request_type: RpcRequestType::IsolatedPrompt,
            id: command.id().map(str::to_owned),
            request_id: request_id.into(),
            command,
        }
    }
}

/// Discriminator for an idempotent WebSocket RPC request envelope.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RpcRequestType {
    #[serde(rename = "rpc_request")]
    Request,
    /// A prompt that gets its own run with the same session history. It never
    /// joins another run's steering or follow-up queue.
    #[serde(rename = "rpc_isolated_prompt")]
    IsolatedPrompt,
}

/// Marker serialized as the literal JSON string `"response"`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum ResponseType {
    #[default]
    #[serde(rename = "response")]
    Response,
}

impl RpcResponse {
    /// Construct a successful response. `data: None` omits the data property.
    pub fn success(id: Option<String>, command: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            response_type: ResponseType::Response,
            id,
            command: command.into(),
            success: true,
            data,
            error: None,
        }
    }

    /// Construct a failed response for one command.
    pub fn failure(
        id: Option<String>,
        command: impl Into<String>,
        error: impl Into<String>,
    ) -> Self {
        Self {
            response_type: ResponseType::Response,
            id,
            command: command.into(),
            success: false,
            data: None,
            error: Some(error.into()),
        }
    }

    /// Return the delivery outcome for a `reply_interaction` command.
    pub fn interaction_reply(
        id: Option<String>,
        interaction_id: u64,
        status: InteractionReplyStatus,
    ) -> Self {
        let mut response = match status {
            InteractionReplyStatus::Accepted => Self::success(id, COMMAND_REPLY_INTERACTION, None),
            InteractionReplyStatus::NotPending => Self::failure(
                id,
                COMMAND_REPLY_INTERACTION,
                format!("interaction {interaction_id} is no longer pending"),
            ),
            InteractionReplyStatus::WrongKind => Self::failure(
                id,
                COMMAND_REPLY_INTERACTION,
                format!("interaction {interaction_id} received a response of the wrong kind"),
            ),
        };
        response.data = Some(serde_json::json!(ReplyInteractionResult {
            interaction_id,
            status
        }));
        response
    }
}

/// A parsed input record. Interaction responses are independent of the
/// extension UI system and resolve Vanora core `ask`/permission requests.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcInputRecord {
    Command(RpcCommand),
    InteractionResponse(InteractionResponseMessage),
}

/// An input record for a local stdio RPC process.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum RpcStdioInput {
    Record(RpcInputRecord),
    Browser(BrowserControlRequest),
    SideQuestion(SideQuestionControlRequest),
}

/// A WebSocket input record, including the optional retry-safe envelope.
/// Pi-compatible raw records remain accepted and unwrapped.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum RpcWebSocketInput {
    Request(RpcRequestEnvelope),
    Record(RpcInputRecord),
    /// A side question, answered only to the connection that asks.
    SideQuestion(SideQuestionControlRequest),
}

pub const COMMAND_BROWSER_START: &str = "browser_start";
pub const COMMAND_BROWSER_STATUS: &str = "browser_status";
pub const COMMAND_BROWSER_STOP: &str = "browser_stop";

/// Managed browser lifecycle commands for a local stdio RPC client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum BrowserControlRequest {
    #[serde(rename = "browser_start")]
    Start {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine: Option<browser::Engine>,
        #[serde(default)]
        headless: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        browser_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        driver_path: Option<String>,
    },
    #[serde(rename = "browser_status")]
    Status {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    #[serde(rename = "browser_stop")]
    Stop {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
}

impl BrowserControlRequest {
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Start { id, .. } | Self::Status { id } | Self::Stop { id } => id.as_deref(),
        }
    }

    pub fn command_name(&self) -> &'static str {
        match self {
            Self::Start { .. } => COMMAND_BROWSER_START,
            Self::Status { .. } => COMMAND_BROWSER_STATUS,
            Self::Stop { .. } => COMMAND_BROWSER_STOP,
        }
    }
}

pub const COMMAND_ASK_SIDE_QUESTION: &str = "ask_side_question";
pub const COMMAND_CANCEL_SIDE_QUESTION: &str = "cancel_side_question";
pub const COMMAND_GET_SIDE_QUESTIONS: &str = "get_side_questions";
pub const EVENT_SIDE_QUESTION_START: &str = "side_question_start";
pub const EVENT_SIDE_QUESTION_DELTA: &str = "side_question_delta";
pub const EVENT_SIDE_QUESTION_END: &str = "side_question_end";

/// Side-question (`/btw`) commands for a local stdio RPC client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum SideQuestionControlRequest {
    #[serde(rename = "ask_side_question")]
    Ask {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        question: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question_id: Option<String>,
    },
    #[serde(rename = "cancel_side_question")]
    Cancel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question_id: Option<String>,
    },
    #[serde(rename = "get_side_questions")]
    GetHistory {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
}

impl SideQuestionControlRequest {
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Ask { id, .. } | Self::Cancel { id, .. } | Self::GetHistory { id } => {
                id.as_deref()
            }
        }
    }

    pub fn command_name(&self) -> &'static str {
        match self {
            Self::Ask { .. } => COMMAND_ASK_SIDE_QUESTION,
            Self::Cancel { .. } => COMMAND_CANCEL_SIDE_QUESTION,
            Self::GetHistory { .. } => COMMAND_GET_SIDE_QUESTIONS,
        }
    }
}

/// A message from the frontend resolving a pending core interaction.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InteractionResponseMessage {
    #[serde(rename = "type")]
    pub message_type: InteractionResponseType,
    pub id: u64,
    pub response: InteractionResponse,
}

/// A pending core interaction emitted as its own JSONL record.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct InteractionRequestMessage {
    #[serde(rename = "type")]
    pub message_type: InteractionRequestType,
    pub id: u64,
    pub kind: InteractionKind,
    /// The turn may finish before the answer is delivered.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deferred: bool,
    /// Opaque reference to the idempotent submission that started the run,
    /// when available. This is not the prompt's client-chosen correlation ID.
    #[serde(
        rename = "submissionRef",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub submission_ref: Option<String>,
    /// The provider tool call that asked, when one did, so a client can show
    /// the request with that call.
    #[serde(
        rename = "toolCallId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub tool_call_id: Option<String>,
}

impl serde::Serialize for InteractionRequestMessage {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let allowed = self.kind.allowed_decisions();
        let mut state = serializer.serialize_struct(
            "InteractionRequestMessage",
            if allowed.is_some() { 7 } else { 6 },
        )?;
        state.serialize_field("type", &self.message_type)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("kind", &self.kind)?;
        if self.deferred {
            state.serialize_field("deferred", &self.deferred)?;
        }
        if let Some(submission_ref) = &self.submission_ref {
            state.serialize_field("submissionRef", submission_ref)?;
        }
        if let Some(tool_call_id) = &self.tool_call_id {
            state.serialize_field("toolCallId", tool_call_id)?;
        }
        if let Some(allowed) = &allowed {
            state.serialize_field("allowedDecisions", allowed)?;
        }
        state.end()
    }
}

/// Notification that an interaction request has been answered or closed.
/// The notification contains no answer payload and can safely be broadcast to
/// every authorized subscriber of the session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InteractionResolvedMessage {
    #[serde(rename = "type")]
    pub message_type: InteractionResolvedType,
    pub id: u64,
}

/// Discriminator for a resolved or closed interaction notification.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum InteractionResolvedType {
    #[serde(rename = "interaction_resolved")]
    Resolved,
}

/// Request discriminator for a core interaction notification.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum InteractionRequestType {
    #[serde(rename = "interaction_request")]
    Request,
}

/// Response discriminator for a core interaction reply.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum InteractionResponseType {
    #[serde(rename = "interaction_response")]
    Response,
}

/// Interaction kinds supported by the current Vanora runtime.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionKind {
    /// Questions an `ask` call puts to the user. `questions` holds the whole
    /// form; `question` and `choices` repeat the first question's text and
    /// option labels for peers written before forms existed, and are all a
    /// request from such a peer carries. Read the form with
    /// [`InteractionKind::questions`].
    Question {
        question: String,
        #[serde(default)]
        choices: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        questions: Vec<AskQuestion>,
        /// Intended recipient in a multi-user session. Absent means any
        /// authorized participant (single-user behavior).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<InteractionTarget>,
    },
    Permission {
        tool_name: String,
        #[serde(default)]
        input: Value,
        /// Why the Core requires approval for this call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// A command prefix that a user may explicitly remember for this session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix_rule: Option<Vec<String>>,
        /// Participant whose turn triggered this permission check, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_by: Option<MessageAuthor>,
        /// When true, only the host owner may approve or deny this request.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        owner_only: bool,
        /// A standing ask rule requires a fresh decision for every invocation.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        once_only: bool,
    },
    PlanApproval {
        plan: String,
    },
    HostCoordination {
        request: host_task::HostCoordinationRequest,
    },
}

/// Response forms supported by the current Vanora interaction channel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum InteractionResponse {
    /// A typed reply to a question, read the way a line prompt reads it.
    Answer(String),
    /// One answer per question of a form, in order. An empty list dismisses
    /// the form, which fails a call that waits for it.
    Answers(Vec<AskAnswer>),
    Permission(PermissionDecision),
    Plan(PlanDecision),
    HostCoordination(host_task::HostCoordinationResponse),
}

impl InteractionKind {
    /// A form of `ask` questions, with the first question repeated in the
    /// fields older peers read.
    pub fn ask(questions: Vec<AskQuestion>) -> Self {
        Self::ask_targeted(questions, None)
    }

    /// A form of `ask` questions optionally targeted at one session participant.
    pub fn ask_targeted(questions: Vec<AskQuestion>, target: Option<InteractionTarget>) -> Self {
        let (question, choices) = questions
            .first()
            .map(|first| (first.question.clone(), first.labels()))
            .unwrap_or_default();
        Self::Question {
            question,
            choices,
            questions,
            target,
        }
    }

    /// Intended recipient for a targeted `Question`, when specified.
    pub fn target(&self) -> Option<&InteractionTarget> {
        match self {
            Self::Question { target, .. } => target.as_ref(),
            _ => None,
        }
    }

    /// Whether this interaction is strictly restricted to the host owner.
    pub fn is_owner_only(&self) -> bool {
        match self {
            Self::Permission { owner_only, .. } => {
                *owner_only || self.is_scoped_permission() || self.is_resource_request()
            }
            Self::HostCoordination { .. } => true,
            _ => false,
        }
    }

    /// A command that stays sandboxed and requests resources for this call alone.
    pub fn is_scoped_permission(&self) -> bool {
        matches!(self, Self::Permission { tool_name, input, .. }
            if tool_name == "bash" && input["sandboxPermissions"] == "with_additional_permissions")
    }

    /// The owner is reviewing a resource independently of a command.
    pub fn is_resource_request(&self) -> bool {
        matches!(self, Self::Permission { tool_name, .. } if tool_name == "request_permissions")
    }

    /// Decisions accepted for this interaction by Core's reply validator.
    /// `None` means the response is free-form or carries a question/answer form.
    pub fn allowed_decisions(&self) -> Option<Vec<String>> {
        match self {
            Self::Permission { prefix_rule, .. } => {
                let mut decisions = vec!["deny".to_owned()];
                if self.is_scoped_permission() {
                    decisions.push("allow_scoped_once".to_owned());
                } else if self.is_resource_request() {
                    decisions.push("allow_turn".to_owned());
                    decisions.push("allow_resources_session".to_owned());
                } else {
                    decisions.push("allow_once".to_owned());
                }
                if self.allows_session() {
                    decisions.push("allow_session".to_owned());
                    if prefix_rule.is_some() {
                        decisions.push("allow_prefix".to_owned());
                    }
                }
                Some(decisions)
            }
            Self::PlanApproval { .. } => Some(
                ["execute", "keep_planning", "deny"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            ),
            Self::Question { .. } | Self::HostCoordination { .. } => None,
        }
    }

    /// Whether this interaction accepts an ordinary session approval.
    pub fn allows_session(&self) -> bool {
        matches!(
            self,
            Self::Permission {
                once_only: false,
                ..
            }
        ) && !self.is_scoped_permission()
            && !self.is_resource_request()
    }

    /// Whether this is a question from a sender that predates forms, which
    /// reads only a typed [`InteractionResponse::Answer`].
    pub fn is_legacy_question(&self) -> bool {
        matches!(self, Self::Question { questions, .. } if questions.is_empty())
    }

    /// The questions a question request asks: its form, or the single
    /// question an older sender put in `question` and `choices`.
    pub fn questions(&self) -> Option<std::borrow::Cow<'_, [AskQuestion]>> {
        match self {
            Self::Question { questions, .. } if !questions.is_empty() => {
                Some(std::borrow::Cow::Borrowed(questions))
            }
            Self::Question {
                question, choices, ..
            } => Some(std::borrow::Cow::Owned(vec![AskQuestion::with_choices(
                question.clone(),
                choices,
            )])),
            Self::Permission { .. } | Self::PlanApproval { .. } | Self::HostCoordination { .. } => {
                None
            }
        }
    }
}

impl InteractionResponse {
    /// This reply in the form the sender of `kind` reads: a sender that
    /// predates forms gets its single answer as text.
    pub fn for_request(self, kind: &InteractionKind) -> Self {
        match self {
            Self::Answers(answers) if kind.is_legacy_question() => Self::Answer(
                answers
                    .first()
                    .map(AskAnswer::legacy_text)
                    .unwrap_or_default(),
            ),
            response => response,
        }
    }

    /// The answers this reply gives to `questions`, checked against them. A
    /// typed [`InteractionResponse::Answer`] is read like a line prompt reply.
    pub fn answers_to(&self, questions: &[AskQuestion]) -> Result<Vec<AskAnswer>, String> {
        match self {
            Self::Answers(answers) => {
                ask::validate_answers(questions, answers)?;
                Ok(answers.clone())
            }
            Self::Answer(text) => ask::parse_text_reply(questions, text),
            Self::Permission(_) | Self::Plan(_) | Self::HostCoordination(_) => {
                Err("a question needs answers, not a decision".to_owned())
            }
        }
    }
}

/// Result data for `reply_interaction`, including rejected replies.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyInteractionResult {
    pub interaction_id: u64,
    pub status: InteractionReplyStatus,
}

/// Delivery outcome reported to the peer that submitted the reply.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionReplyStatus {
    /// The reply reached the waiting tool or the session's input queue.
    Accepted,
    /// The interaction is unknown, already answered, or closed.
    NotPending,
    /// The reply type differs from the request type. The request remains pending.
    WrongKind,
}

/// Outcome of a tool permission interaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    AllowOnce,
    /// The client presented the complete sandbox resource request. An older
    /// client's ordinary approval cannot stand in for this decision.
    AllowScopedOnce,
    /// Grant the presented resource through the current user turn.
    AllowTurn,
    /// Grant the presented resource until the session or its policy changes.
    AllowResourcesSession,
    AllowSession,
    AllowPrefix,
    Deny,
}

/// Outcome of a plan approval interaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanDecision {
    Execute,
    KeepPlanning,
    Deny,
}

/// Any runtime event serialized directly as a JSONL record.
///
/// The concrete event schema remains owned by `vanora-core`; this type lets a
/// client decode and preserve events without introducing a dependency cycle.
pub type RpcEvent = Value;

/// A server WebSocket wrapper for one replayable, session-local runtime event.
///
/// The cursor is monotonically increasing within `session_id`; it is not
/// shared between sessions or persisted across server restarts. JSONL and
/// stdio events remain unwrapped.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEventEnvelope {
    #[serde(rename = "type")]
    pub event_type: SessionEventType,
    pub session_id: String,
    pub cursor: u64,
    /// Whether this event came from the bounded reconnect journal.
    #[serde(default, skip_serializing_if = "is_false")]
    pub replayed: bool,
    pub event: RpcEvent,
}

impl SessionEventEnvelope {
    /// Decode the shared settings or queue state carried by this event.
    /// Other event types return `None`.
    pub fn state_change(&self) -> serde_json::Result<Option<SessionStateChange>> {
        match self.event.get("type").and_then(Value::as_str) {
            Some(
                "session_settings_changed"
                | "session_queue_changed"
                | EVENT_IMAGE_AUTO_RESIZE_CHANGED,
            ) => SessionStateChange::deserialize(&self.event).map(Some),
            _ => Ok(None),
        }
    }
}

/// A setting accepted by the server worker for the shared session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "setting", content = "value", rename_all = "camelCase")]
pub enum SessionSettingChange {
    SteeringMode(RpcQueueMode),
    FollowUpMode(RpcQueueMode),
    AutoCompactionEnabled(bool),
    AutoRetryEnabled(bool),
    UltracodeEnabled(bool),
}

/// A replayable change to shared session settings or queued work.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum SessionStateChange {
    #[serde(rename = "session_settings_changed")]
    Settings {
        #[serde(flatten)]
        change: SessionSettingChange,
    },
    #[serde(rename = "image_auto_resize_changed")]
    ImageAutoResize { enabled: bool },
    #[serde(rename = "session_queue_changed")]
    Queue {
        steering_count: usize,
        follow_up_count: usize,
        is_busy: bool,
    },
}

impl SessionStateChange {
    /// Apply this change to the session state in event cursor order.
    pub fn apply_to(&self, state: &mut RpcSessionState) {
        match *self {
            Self::Settings { change } => match change {
                SessionSettingChange::SteeringMode(mode) => state.steering_mode = Some(mode),
                SessionSettingChange::FollowUpMode(mode) => state.follow_up_mode = Some(mode),
                SessionSettingChange::AutoCompactionEnabled(enabled) => {
                    state.auto_compaction_enabled = enabled;
                }
                SessionSettingChange::AutoRetryEnabled(enabled) => {
                    state.auto_retry_enabled = enabled;
                }
                SessionSettingChange::UltracodeEnabled(enabled) => {
                    state.ultracode_enabled = enabled;
                }
            },
            Self::ImageAutoResize { enabled } => {
                state.auto_resize_images = Some(enabled);
            }
            Self::Queue {
                steering_count,
                follow_up_count,
                is_busy,
            } => {
                state.pending_steering_count = Some(steering_count);
                state.pending_follow_up_count = Some(follow_up_count);
                state.pending_message_count = Some(steering_count.saturating_add(follow_up_count));
                state.is_busy = Some(is_busy);
            }
        }
    }
}

/// Discriminator for replayable server WebSocket event envelopes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SessionEventType {
    #[serde(rename = "session_event")]
    Event,
}

/// Output records written by a headless process. Agent events are emitted in
/// occurrence order; clients should begin reading before submitting prompts
/// and continue reading through the runtime's completion marker.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcOutputRecord {
    Response(RpcResponse),
    InteractionRequest(InteractionRequestMessage),
    InteractionResolved(InteractionResolvedMessage),
    SessionEvent(SessionEventEnvelope),
    Event(RpcEvent),
}

/// Serialize one JSONL record, appending exactly one LF byte.
pub fn serialize_jsonl_record<T: Serialize>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    Ok(line)
}

struct JsonSizeCounter(usize);

impl io::Write for JsonSizeCounter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buffer.len());
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Measure the compact JSON encoding without allocating a serialized copy.
pub fn serialized_json_size<T: Serialize>(value: &T) -> Result<usize, serde_json::Error> {
    let mut counter = JsonSizeCounter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

/// Parse one JSONL input record. Accepts a line with LF, CRLF, or no trailing
/// line ending; framing outside that single record remains the caller's job.
/// Callers must bound record size before accumulating or passing the line here.
pub fn parse_input_record(line: &[u8]) -> Result<RpcInputRecord, serde_json::Error> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    serde_json::from_slice(line)
}

/// Parse a bounded JSONL record for a local stdio RPC process.
pub fn parse_stdio_input(line: &[u8]) -> Result<RpcStdioInput, serde_json::Error> {
    serde_json::from_slice(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn interaction_request_submission_ref_is_optional_camel_case() {
        // Requests recorded before prompt attribution existed must still parse.
        let legacy = json!({
            "type": "interaction_request",
            "id": 7,
            "kind": {"type": "plan_approval", "plan": "1. Ship it"},
            "deferred": false,
        });
        let request: InteractionRequestMessage = serde_json::from_value(legacy).unwrap();
        assert_eq!(request.submission_ref, None);
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({
                "type": "interaction_request",
                "id": 7,
                "kind": {"type": "plan_approval", "plan": "1. Ship it"},
                "allowedDecisions": ["execute", "keep_planning", "deny"],
            }),
            "an unattributed request keeps the pre-field encoding"
        );

        let attributed = InteractionRequestMessage {
            tool_call_id: None,
            submission_ref: Some("submission-1".to_owned()),
            ..request
        };
        let value = serde_json::to_value(&attributed).unwrap();
        assert_eq!(value["submissionRef"], "submission-1");
        assert!(value.get("submission_ref").is_none());
        assert_eq!(
            serde_json::from_value::<InteractionRequestMessage>(value).unwrap(),
            attributed
        );

        // Decoding keeps the optional field independent of the deferred
        // flag's skip-when-false shorthand.
        let deferred: InteractionRequestMessage = serde_json::from_value(json!({
            "type": "interaction_request",
            "id": 8,
            "kind": {"type": "plan_approval", "plan": "later"},
            "deferred": true,
            "submissionRef": "submission-2",
        }))
        .unwrap();
        assert!(deferred.deferred);
        assert_eq!(deferred.submission_ref.as_deref(), Some("submission-2"));
    }

    #[test]
    fn desktop_takeover_is_not_a_session_rpc_command() {
        let input = br#"{"type":"computer_use_pause","id":"request-1"}"#;
        assert!(parse_stdio_input(input).is_err());
        assert!(serde_json::from_slice::<RpcWebSocketInput>(input).is_err());
        assert!(!commands::is_known_stdio_record_type("computer_use_pause"));
        assert!(!commands::is_known_websocket_record_type(
            "computer_use_pause"
        ));
        assert!(
            parse_stdio_input(br#"{"type":"rpc_request","id":"s","command":{"type":"get_state"}}"#)
                .is_err()
        );
    }

    fn session_event(event: Value) -> SessionEventEnvelope {
        SessionEventEnvelope {
            event_type: SessionEventType::Event,
            session_id: "shared-session".to_owned(),
            cursor: 42,
            replayed: true,
            event,
        }
    }

    #[test]
    fn shared_setting_changes_round_trip_and_apply_including_false() {
        let mut state = RpcSessionState {
            auto_compaction_enabled: true,
            auto_retry_enabled: true,
            pending_message_count: Some(7),
            ..RpcSessionState::default()
        };
        for (change, setting, value) in [
            (
                SessionSettingChange::SteeringMode(RpcQueueMode::All),
                "steeringMode",
                json!("all"),
            ),
            (
                SessionSettingChange::FollowUpMode(RpcQueueMode::OneAtATime),
                "followUpMode",
                json!("one-at-a-time"),
            ),
            (
                SessionSettingChange::AutoCompactionEnabled(false),
                "autoCompactionEnabled",
                json!(false),
            ),
            (
                SessionSettingChange::AutoRetryEnabled(false),
                "autoRetryEnabled",
                json!(false),
            ),
            (
                SessionSettingChange::UltracodeEnabled(true),
                "ultracodeEnabled",
                json!(true),
            ),
        ] {
            let change = SessionStateChange::Settings { change };
            let wire = json!({
                "type": "session_settings_changed",
                "setting": setting,
                "value": value,
            });
            assert_eq!(serde_json::to_value(change).unwrap(), wire);
            let decoded = session_event(wire).state_change().unwrap().unwrap();
            assert_eq!(decoded, change);
            decoded.apply_to(&mut state);
        }
        assert_eq!(state.steering_mode, Some(RpcQueueMode::All));
        assert_eq!(state.follow_up_mode, Some(RpcQueueMode::OneAtATime));
        assert!(!state.auto_compaction_enabled);
        assert!(!state.auto_retry_enabled);
        assert!(state.ultracode_enabled);
        assert_eq!(state.pending_message_count, Some(7));
    }

    #[test]
    fn shared_queue_changes_round_trip_and_apply_pending_counts() {
        let mut state = RpcSessionState {
            steering_mode: Some(RpcQueueMode::All),
            ..RpcSessionState::default()
        };
        for (steering_count, follow_up_count, is_busy) in [(3, 2, true), (0, 0, false)] {
            let change = SessionStateChange::Queue {
                steering_count,
                follow_up_count,
                is_busy,
            };
            let wire = json!({
                "type": "session_queue_changed",
                "steeringCount": steering_count,
                "followUpCount": follow_up_count,
                "isBusy": is_busy,
            });
            assert_eq!(serde_json::to_value(change).unwrap(), wire);
            let decoded = session_event(wire).state_change().unwrap().unwrap();
            assert_eq!(decoded, change);
            decoded.apply_to(&mut state);
            assert_eq!(state.pending_steering_count, Some(steering_count));
            assert_eq!(state.pending_follow_up_count, Some(follow_up_count));
            assert_eq!(
                state.pending_message_count,
                Some(steering_count + follow_up_count)
            );
            assert_eq!(state.is_busy, Some(is_busy));
        }
        assert_eq!(state.steering_mode, Some(RpcQueueMode::All));
    }

    #[test]
    fn session_state_change_ignores_unrelated_events_and_reports_malformed_changes() {
        assert_eq!(
            session_event(json!({ "type": "text_delta", "delta": "hello" }))
                .state_change()
                .unwrap(),
            None
        );
        assert!(
            session_event(json!({ "type": "session_settings_changed", "value": false }))
                .state_change()
                .is_err()
        );
    }

    #[test]
    fn browser_side_question_and_html_preview_commands_parse_cleanly() {
        let preview = parse_stdio_input(
            br#"{"type":"get_html_preview","id":"p1","previewId":"settings-layout"}"#,
        )
        .unwrap();
        assert_eq!(
            preview,
            RpcStdioInput::Record(RpcInputRecord::Command(RpcCommand::GetHtmlPreview {
                id: Some("p1".to_owned()),
                preview_id: "settings-layout".to_owned(),
            }))
        );

        let bstart = parse_stdio_input(
            br#"{"type":"browser_start","id":"b1","engine":"firefox","headless":true,"browserPath":"/usr/bin/firefox"}"#,
        )
        .unwrap();
        assert_eq!(
            bstart,
            RpcStdioInput::Browser(BrowserControlRequest::Start {
                id: Some("b1".to_owned()),
                engine: Some(browser::Engine::Firefox),
                headless: true,
                browser_path: Some("/usr/bin/firefox".to_owned()),
                driver_path: None,
            })
        );

        let ask = parse_stdio_input(
            br#"{"type":"ask_side_question","id":"sq1","question":"what file?","questionId":"q-42"}"#,
        )
        .unwrap();
        assert_eq!(
            ask,
            RpcStdioInput::SideQuestion(SideQuestionControlRequest::Ask {
                id: Some("sq1".to_owned()),
                question: "what file?".to_owned(),
                question_id: Some("q-42".to_owned()),
            })
        );

        assert!(commands::is_known_stdio_record_type("browser_start"));
        assert!(commands::is_known_stdio_record_type("ask_side_question"));
        assert!(!commands::is_known_websocket_record_type("browser_start"));
        assert!(commands::is_known_websocket_record_type(
            "ask_side_question"
        ));
        assert!(commands::is_known_websocket_record_type("get_html_preview"));
    }
    #[test]
    fn interaction_requests_advertise_valid_permission_decisions() {
        let scoped = InteractionKind::Permission {
            tool_name: "bash".to_owned(),
            input: json!({"command":"cargo test","sandboxPermissions":"with_additional_permissions"}),
            reason: None,
            prefix_rule: None,
            requested_by: None,
            owner_only: false,
            once_only: false,
        };
        assert_eq!(
            scoped.allowed_decisions().unwrap(),
            vec!["deny", "allow_scoped_once"]
        );
        let resource = InteractionKind::Permission {
            tool_name: "request_permissions".to_owned(),
            input: json!({"resources":["network"]}),
            reason: None,
            prefix_rule: None,
            requested_by: None,
            owner_only: false,
            once_only: true,
        };
        assert_eq!(
            resource.allowed_decisions().unwrap(),
            vec!["deny", "allow_turn", "allow_resources_session"]
        );
        let ordinary = InteractionKind::Permission {
            tool_name: "bash".to_owned(),
            input: json!({"command":"ls"}),
            reason: None,
            prefix_rule: Some(vec!["ls".to_owned()]),
            requested_by: None,
            owner_only: false,
            once_only: false,
        };
        assert_eq!(
            ordinary.allowed_decisions().unwrap(),
            vec!["deny", "allow_once", "allow_session", "allow_prefix"]
        );
        let message = InteractionRequestMessage {
            message_type: InteractionRequestType::Request,
            id: 7,
            kind: scoped,
            deferred: false,
            submission_ref: None,
            tool_call_id: None,
        };
        let value = serde_json::to_value(message).unwrap();
        assert_eq!(
            value["allowedDecisions"],
            json!(["deny", "allow_scoped_once"])
        );
    }
}
