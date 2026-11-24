//! Pi-style stdio JSONL frontend for the shared Vanora session runtime.

use std::{
    collections::{HashMap, hash_map::Entry},
    io::{self, BufRead, Write},
    num::NonZeroUsize,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::json;
use tokio::sync::mpsc;
use vanora_core::{
    AgentEvent, AgentQueueHandle, AgentSession, BashControlHandle, BashExecutionResult,
    CancellationToken, InteractionEvent, InteractionIdAllocator,
    InteractionKind as CoreInteractionKind, InteractionReceiver, InteractionRequest,
    InteractionResponse as CoreInteractionResponse, ManualCompactionResult, ModelCycleDirection,
    PromptBehavior, PromptTemplates, QueueMode, RawImageContent, RetryControlHandle,
    RpcBashExecutionHandle, RunConfig, SessionForkPosition, SessionId, SessionNameHandle,
    SessionReadHandle, SessionReadSnapshot, SessionStore, SessionTreeOrder, SkillCatalog,
    TaskCompletionNotificationMode, ThinkingLevel, ThinkingSelection, parse_image_contents,
};
use vanora_protocol::commands::{is_known_input_record_type, unknown_record_correlation};
use vanora_protocol::{
    CompactResult, ForkMessage, GetForkMessagesResult, GetLastAssistantTextResult,
    GetMessagesResult, GetSessionStatsResult, InteractionKind, InteractionReplyStatus,
    InteractionRequestMessage, InteractionRequestType, InteractionResolvedMessage,
    InteractionResolvedType, InteractionResponse, MAX_RPC_TREE_JSON_DEPTH,
    MAX_SESSION_HISTORY_PAGE_ENTRIES, PermissionPreset as RpcPermissionPreset, PermissionSettings,
    RpcCommand, RpcCycleDirection, RpcInputRecord, RpcOutputRecord, RpcQueueMode, RpcResponse,
    RpcThinkingLevel, SessionStatsTokens, StreamingBehavior, SwitchSessionResult,
    TARGET_SESSION_HISTORY_PAGE_BYTES, parse_input_record, serialize_jsonl_record,
};

use crate::TaskNotificationTracker;
use crate::json_events::{PiJsonEventMapper, pi_usage};

// A 16 MiB source-image budget can expand to about 21.34 MiB of base64; leave
// the remaining space for JSON fields and line framing.
const MAX_RPC_RECORD_BYTES: usize = 24 * 1024 * 1024;

type Output = Arc<Mutex<io::Stdout>>;
type PendingInteractions = Arc<Mutex<PendingInteractionState>>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonlRpcSessionState {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<serde_json::Value>,
    thinking_level: RpcThinkingLevel,
    is_streaming: bool,
    is_compacting: bool,
    steering_mode: RpcQueueMode,
    follow_up_mode: RpcQueueMode,
    /// Vanora's in-memory session has no persistent identifier; represent that
    /// honestly while retaining Pi's required field in the JSONL response.
    session_id: Option<String>,
    /// Absolute JSONL path for a persistent session; omitted for in-memory ones.
    #[serde(skip_serializing_if = "Option::is_none")]
    session_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_name: Option<String>,
    auto_compaction_enabled: bool,
    message_count: usize,
    pending_message_count: usize,
    // Vanora-specific state extensions retained for existing clients.
    is_busy: bool,
    auto_retry_enabled: bool,
    goal: serde_json::Value,
    todos: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    permission_preset: Option<RpcPermissionPreset>,
    #[serde(skip_serializing_if = "Option::is_none")]
    permission: Option<PermissionSettings>,
}

#[derive(Default)]
struct PendingInteractionState {
    closed: bool,
    requests: HashMap<u64, InteractionRequest>,
}

enum InputRecord {
    Record(RpcInputRecord),
    /// A syntactically valid command object whose `type` is not supported.
    UnknownCommand {
        id: Option<String>,
        command: String,
    },
    BashFinished {
        id: Option<String>,
        result: std::result::Result<BashExecutionResult, String>,
    },
    ParseError(String),
    ReadError(String),
    Eof,
}

enum LimitedLine {
    Eof,
    Complete,
    TooLarge,
}

struct PendingNewSession {
    id: Option<String>,
    parent_session: Option<String>,
}

/// Runtime inputs needed to rebuild an [`AgentSession`] from a session file.
#[derive(Clone)]
pub(crate) struct SessionSwitchContext {
    pub config: RunConfig,
    pub prompt_templates: Arc<PromptTemplates>,
    pub skill_catalog: Arc<SkillCatalog>,
    pub task_completion_notification_mode: TaskCompletionNotificationMode,
}

struct SwitchTarget {
    store: SessionStore,
    id: SessionId,
}

struct PendingSwitchSession {
    id: Option<String>,
    target: SwitchTarget,
}

struct PendingManualCompaction {
    id: Option<String>,
    custom_instructions: Option<String>,
}

fn reserve_pending_new_session(
    pending: &mut Option<PendingNewSession>,
    id: Option<String>,
    parent_session: Option<String>,
) -> std::result::Result<(), ()> {
    if pending.is_some() {
        return Err(());
    }
    *pending = Some(PendingNewSession { id, parent_session });
    Ok(())
}

#[derive(Default)]
struct RpcModelSnapshot {
    active_model: Mutex<Option<serde_json::Value>>,
    models: Option<std::result::Result<Vec<serde_json::Value>, String>>,
    thinking_levels: Option<std::result::Result<Vec<String>, String>>,
}

impl RpcModelSnapshot {
    async fn refresh(&mut self, agent: &AgentSession) {
        self.models = Some(
            agent
                .available_models()
                .await
                .map_err(|error| format!("{error:#}")),
        );
        self.refresh_active(agent);
    }

    fn refresh_active(&mut self, agent: &AgentSession) {
        self.remember_model(agent.model_info().ok());
        self.thinking_levels = Some(
            agent
                .available_thinking_levels()
                .map_err(|error| format!("{error:#}")),
        );
    }

    fn remember_model(&self, model: Option<serde_json::Value>) {
        *lock(&self.active_model) = model;
    }

    fn active_model(&self) -> Option<serde_json::Value> {
        lock(&self.active_model).clone()
    }
}

#[derive(Clone)]
struct QueueUpdateEmitter {
    queue: AgentQueueHandle,
    last_contents: Arc<Mutex<(Vec<String>, Vec<String>)>>,
}

impl QueueUpdateEmitter {
    fn new(queue: AgentQueueHandle) -> Self {
        let snapshot = queue.snapshot();
        Self {
            queue,
            last_contents: Arc::new(Mutex::new((snapshot.steering, snapshot.follow_up))),
        }
    }

    fn emit_if_changed(&self, output: &Output, force: bool) -> Result<()> {
        let snapshot = self.queue.snapshot();
        let event = {
            let mut last_contents = lock(&self.last_contents);
            if !force
                && last_contents.0 == snapshot.steering
                && last_contents.1 == snapshot.follow_up
            {
                None
            } else {
                *last_contents = (snapshot.steering.clone(), snapshot.follow_up.clone());
                Some(json!({
                    "type": "queue_update",
                    "steering": snapshot.steering,
                    "followUp": snapshot.follow_up,
                }))
            }
        };
        if let Some(event) = event {
            write_record(output, &RpcOutputRecord::Event(event))?;
        }
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_record<T: Serialize>(output: &Output, record: &T) -> Result<()> {
    let line = serialize_jsonl_record(record).context("serialize JSONL output record")?;
    let mut stdout = lock(output);
    stdout
        .write_all(&line)
        .context("write JSONL output record")?;
    stdout.flush().context("flush JSONL output record")?;
    Ok(())
}

fn write_response(output: &Output, response: RpcResponse) -> Result<()> {
    write_record(output, &RpcOutputRecord::Response(response))
}

fn model_read_response(command: &RpcCommand, snapshot: &RpcModelSnapshot) -> Option<RpcResponse> {
    match command {
        RpcCommand::GetAvailableModels { id } => Some(match snapshot.models.as_ref() {
            Some(Ok(models)) => RpcResponse::success(
                id.clone(),
                "get_available_models",
                Some(json!({ "models": models })),
            ),
            Some(Err(error)) => {
                RpcResponse::failure(id.clone(), "get_available_models", error.clone())
            }
            None => RpcResponse::failure(
                id.clone(),
                "get_available_models",
                "model availability has not been initialized",
            ),
        }),
        RpcCommand::GetAvailableThinkingLevels { id } => {
            Some(match snapshot.thinking_levels.as_ref() {
                Some(Ok(levels)) => RpcResponse::success(
                    id.clone(),
                    "get_available_thinking_levels",
                    Some(json!({ "levels": levels })),
                ),
                Some(Err(error)) => {
                    RpcResponse::failure(id.clone(), "get_available_thinking_levels", error.clone())
                }
                None => RpcResponse::failure(
                    id.clone(),
                    "get_available_thinking_levels",
                    "thinking levels have not been initialized",
                ),
            })
        }
        _ => None,
    }
}

fn write_failure(
    output: &Output,
    id: Option<String>,
    command: impl Into<String>,
    error: impl Into<String>,
) -> Result<()> {
    write_response(output, RpcResponse::failure(id, command, error))
}

fn resolve_switch_target(session_path: &str) -> Result<SwitchTarget> {
    if session_path.trim().is_empty() {
        anyhow::bail!("sessionPath cannot be empty");
    }
    let requested = Path::new(session_path);
    let path = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        std::env::current_dir()
            .context("resolve sessionPath relative to the working directory")?
            .join(requested)
    };
    if !path.is_file() {
        anyhow::bail!("session file not found: {}", path.display());
    }
    let snapshot = SessionStore::load_path(&path)
        .with_context(|| format!("load Vanora session file {}", path.display()))?;
    let expected_name = format!("{}.jsonl", snapshot.id);
    if path.file_name().and_then(std::ffi::OsStr::to_str) != Some(expected_name.as_str()) {
        anyhow::bail!(
            "session file {} must be named {expected_name}",
            path.display()
        );
    }
    let sessions_dir = path
        .parent()
        .context("session file path has no parent directory")?;
    Ok(SwitchTarget {
        store: SessionStore::from_sessions_dir(sessions_dir),
        id: snapshot.id,
    })
}

async fn prepare_switched_agent(
    context: &SessionSwitchContext,
    target: &SwitchTarget,
) -> Result<AgentSession> {
    let snapshot = target
        .store
        .load(target.id)
        .with_context(|| format!("load Vanora session {}", target.id))?;
    let config = vanora_core::restore_session_run_config(&context.config, &snapshot).await?;
    let mut agent = AgentSession::resume(config, target.store.clone(), target.id)?;
    agent.set_prompt_templates(Arc::clone(&context.prompt_templates));
    agent.set_skill_catalog(Arc::clone(&context.skill_catalog));
    Ok(agent)
}

async fn settle_outgoing_session(agent: &AgentSession) {
    let queue = agent.queue_handle();
    queue.abort();
    queue.clear_queue();
    queue.wait_for_idle().await;
    let bash_control = agent.bash_control_handle();
    bash_control.abort_bash();
    bash_control.wait_for_idle().await;
}

fn effective_thinking_level(agent: &AgentSession) -> RpcThinkingLevel {
    rpc_effective_thinking_level(agent.thinking_selection(), agent.model_info().ok().as_ref())
}

async fn complete_switch_session(
    agent: &mut AgentSession,
    context: &SessionSwitchContext,
    output: &Output,
    id: Option<String>,
    target: &SwitchTarget,
    cancelled: bool,
) -> Result<bool> {
    let new_agent = match prepare_switched_agent(context, target).await {
        Ok(agent) => agent,
        Err(error) => {
            write_failure(output, id, "switch_session", format!("{error:#}"))?;
            return Ok(false);
        }
    };
    let previous_thinking = effective_thinking_level(agent);
    settle_outgoing_session(agent).await;
    *agent = new_agent;
    write_session_info_changed(output, agent.session_name())?;
    let thinking_level = effective_thinking_level(agent);
    if previous_thinking != thinking_level {
        write_record(
            output,
            &RpcOutputRecord::Event(thinking_level_changed_event(thinking_level)),
        )?;
    }
    QueueUpdateEmitter::new(agent.queue_handle()).emit_if_changed(output, true)?;
    write_response(
        output,
        RpcResponse::success(
            id,
            "switch_session",
            Some(serde_json::to_value(SwitchSessionResult { cancelled })?),
        ),
    )?;
    Ok(true)
}

async fn respond_switch_session(
    agent: &mut AgentSession,
    context: &SessionSwitchContext,
    output: &Output,
    id: Option<String>,
    session_path: &str,
) -> Result<bool> {
    let target = match resolve_switch_target(session_path) {
        Ok(target) => target,
        Err(error) => {
            write_failure(output, id, "switch_session", format!("{error:#}"))?;
            return Ok(false);
        }
    };
    complete_switch_session(agent, context, output, id, &target, false).await
}

fn write_export_html_response(
    output: &Output,
    id: Option<String>,
    output_path: Option<&str>,
    reader: Option<&SessionReadHandle>,
) -> Result<()> {
    let Some(reader) = reader else {
        return write_failure(
            output,
            id,
            "export_html",
            "cannot export an in-memory session to HTML",
        );
    };
    match reader.export_html(output_path) {
        Ok(path) => write_response(
            output,
            RpcResponse::success(
                id,
                "export_html",
                Some(json!({ "path": path.to_string_lossy().into_owned() })),
            ),
        ),
        Err(error) => write_failure(output, id, "export_html", format!("{error:#}")),
    }
}

fn spawn_input_reader(sender: mpsc::UnboundedSender<InputRecord>) {
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        let mut line = Vec::new();
        loop {
            match read_limited_line(&mut input, &mut line) {
                Ok(LimitedLine::Eof) => {
                    let _ = sender.send(InputRecord::Eof);
                    return;
                }
                Ok(LimitedLine::TooLarge) => {
                    let error =
                        format!("JSONL record exceeds the {MAX_RPC_RECORD_BYTES}-byte limit");
                    if sender.send(InputRecord::ParseError(error)).is_err() {
                        return;
                    }
                }
                Ok(LimitedLine::Complete) => match parse_input_record(&line) {
                    Ok(record) => {
                        if sender.send(InputRecord::Record(record)).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        if let Some((id, command)) = unknown_command_record(&line) {
                            if sender
                                .send(InputRecord::UnknownCommand { id, command })
                                .is_err()
                            {
                                return;
                            }
                            continue;
                        }
                        if sender
                            .send(InputRecord::ParseError(error.to_string()))
                            .is_err()
                        {
                            return;
                        }
                    }
                },
                Err(error) => {
                    let _ = sender.send(InputRecord::ReadError(error.to_string()));
                    return;
                }
            }
        }
    });
}

/// Recover the correlation ID and command name from an unknown command object.
/// This lets every well-formed request receive a correlated failure response;
/// a known command that fails to decode keeps the generic parse error.
fn unknown_command_record(line: &[u8]) -> Option<(Option<String>, String)> {
    let value: serde_json::Value = serde_json::from_slice(line).ok()?;
    unknown_record_correlation(&value, is_known_input_record_type)
}

fn read_limited_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<LimitedLine> {
    line.clear();
    let mut too_large = false;
    loop {
        let (bytes_to_consume, has_newline) = {
            let available = input.fill_buf()?;
            if available.is_empty() {
                return Ok(if too_large {
                    LimitedLine::TooLarge
                } else if line.is_empty() {
                    LimitedLine::Eof
                } else {
                    LimitedLine::Complete
                });
            }

            let newline = available.iter().position(|byte| *byte == b'\n');
            let bytes_to_consume = newline.map_or(available.len(), |index| index + 1);
            if !too_large {
                let remaining = MAX_RPC_RECORD_BYTES.saturating_sub(line.len());
                if bytes_to_consume <= remaining {
                    line.extend_from_slice(&available[..bytes_to_consume]);
                } else {
                    too_large = true;
                    line.clear();
                }
            }
            (bytes_to_consume, newline.is_some())
        };

        input.consume(bytes_to_consume);
        if has_newline {
            return Ok(if too_large {
                LimitedLine::TooLarge
            } else {
                LimitedLine::Complete
            });
        }
    }
}

fn to_protocol_interaction(kind: &CoreInteractionKind) -> InteractionKind {
    match kind {
        CoreInteractionKind::Question { question, choices } => InteractionKind::Question {
            question: question.clone(),
            choices: choices.clone(),
        },
        CoreInteractionKind::Permission { tool_name, input } => InteractionKind::Permission {
            tool_name: tool_name.clone(),
            input: input.clone(),
        },
        CoreInteractionKind::PlanApproval { plan } => {
            InteractionKind::PlanApproval { plan: plan.clone() }
        }
    }
}

fn spawn_interaction_writer(
    mut receiver: InteractionReceiver,
    output: Output,
    pending: PendingInteractions,
) {
    tokio::spawn(async move {
        while let Some(event) = receiver.recv().await {
            match event {
                InteractionEvent::Request(request) => {
                    let id = request.id();
                    let kind = to_protocol_interaction(request.kind());
                    let mut state = lock(&pending);
                    if state.closed {
                        continue;
                    }
                    state.requests.insert(id, request);
                    let record = RpcOutputRecord::InteractionRequest(InteractionRequestMessage {
                        message_type: InteractionRequestType::Request,
                        id,
                        kind,
                    });
                    if let Err(error) = write_record(&output, &record) {
                        state.requests.remove(&id);
                        eprintln!("vanora: could not write RPC interaction: {error:#}");
                        return;
                    }
                }
                InteractionEvent::Withdrawn(id) => {
                    let mut state = lock(&pending);
                    if state.requests.remove(&id).is_none() {
                        continue;
                    }
                    let record = RpcOutputRecord::InteractionResolved(InteractionResolvedMessage {
                        message_type: InteractionResolvedType::Resolved,
                        id,
                    });
                    if let Err(error) = write_record(&output, &record) {
                        eprintln!("vanora: could not write RPC interaction withdrawal: {error:#}");
                        return;
                    }
                }
            }
        }
    });
}

fn handle_interaction_response(
    interaction_id: u64,
    response: InteractionResponse,
    pending: &PendingInteractions,
    output: &Output,
) -> Result<InteractionReplyStatus> {
    let response = match response {
        InteractionResponse::Answer(answer) => CoreInteractionResponse::Answer(answer),
        InteractionResponse::Permission(decision) => {
            CoreInteractionResponse::Permission(match decision {
                vanora_protocol::PermissionDecision::AllowOnce => {
                    vanora_core::PermissionDecision::AllowOnce
                }
                vanora_protocol::PermissionDecision::AllowSession => {
                    vanora_core::PermissionDecision::AllowSession
                }
                vanora_protocol::PermissionDecision::Deny => vanora_core::PermissionDecision::Deny,
            })
        }
        InteractionResponse::Plan(decision) => CoreInteractionResponse::Plan(match decision {
            vanora_protocol::PlanDecision::Execute => vanora_core::PlanDecision::Execute,
            vanora_protocol::PlanDecision::KeepPlanning => vanora_core::PlanDecision::KeepPlanning,
            vanora_protocol::PlanDecision::Deny => vanora_core::PlanDecision::Deny,
        }),
    };
    let request = {
        let mut state = lock(pending);
        let Entry::Occupied(entry) = state.requests.entry(interaction_id) else {
            return Ok(InteractionReplyStatus::NotPending);
        };
        if let Err(error) = entry.get().validate_response(&response) {
            eprintln!("vanora: could not deliver RPC interaction response: {error:#}");
            return Ok(InteractionReplyStatus::WrongKind);
        }
        entry.remove()
    };

    let status = match request.respond(response) {
        Ok(()) => InteractionReplyStatus::Accepted,
        Err(error) => {
            eprintln!("vanora: could not deliver RPC interaction response: {error:#}");
            InteractionReplyStatus::NotPending
        }
    };
    write_record(
        output,
        &RpcOutputRecord::InteractionResolved(InteractionResolvedMessage {
            message_type: InteractionResolvedType::Resolved,
            id: interaction_id,
        }),
    )?;
    Ok(status)
}

fn close_pending_interactions(pending: &PendingInteractions, output: &Output) -> Result<()> {
    let ids = {
        let mut state = lock(pending);
        state.closed = true;
        let ids = state.requests.keys().copied().collect::<Vec<_>>();
        state.requests.clear();
        ids
    };

    for id in ids {
        write_record(
            output,
            &RpcOutputRecord::InteractionResolved(InteractionResolvedMessage {
                message_type: InteractionResolvedType::Resolved,
                id,
            }),
        )?;
    }
    Ok(())
}

fn core_queue_mode(mode: RpcQueueMode) -> QueueMode {
    match mode {
        RpcQueueMode::All => QueueMode::All,
        RpcQueueMode::OneAtATime => QueueMode::OneAtATime,
    }
}

fn rpc_queue_mode(mode: QueueMode) -> RpcQueueMode {
    match mode {
        QueueMode::All => RpcQueueMode::All,
        QueueMode::OneAtATime => RpcQueueMode::OneAtATime,
    }
}

fn core_cycle_direction(direction: RpcCycleDirection) -> ModelCycleDirection {
    match direction {
        RpcCycleDirection::Forward => ModelCycleDirection::Forward,
        RpcCycleDirection::Backward => ModelCycleDirection::Backward,
    }
}

fn core_permission_preset(
    preset: vanora_protocol::PermissionPreset,
) -> vanora_core::permissions::PermissionPreset {
    match preset {
        vanora_protocol::PermissionPreset::AskForApproval => {
            vanora_core::permissions::PermissionPreset::AskForApproval
        }
        vanora_protocol::PermissionPreset::ApproveForMe => {
            vanora_core::permissions::PermissionPreset::ApproveForMe
        }
        vanora_protocol::PermissionPreset::FullAccess => {
            vanora_core::permissions::PermissionPreset::FullAccess
        }
        vanora_protocol::PermissionPreset::ReadOnly => {
            vanora_core::permissions::PermissionPreset::ReadOnly
        }
        vanora_protocol::PermissionPreset::Custom => {
            vanora_core::permissions::PermissionPreset::Custom
        }
    }
}

/// The core preset a `set_permission_preset` command may apply.
///
/// The `custom` label carries no bundle of its own, so applying it would
/// silently overwrite the caller's axes with defaults; a client that wants
/// individual axes must send `set_permissions` instead.
fn permission_preset_from_command(
    preset: vanora_protocol::PermissionPreset,
) -> Result<vanora_core::permissions::PermissionPreset> {
    if preset == vanora_protocol::PermissionPreset::Custom {
        bail!(
            "set_permission_preset cannot apply \"custom\" because it carries no permission bundle; send set_permissions with explicit axes instead"
        );
    }
    Ok(core_permission_preset(preset))
}

fn rpc_permission_preset(
    preset: vanora_core::permissions::PermissionPreset,
) -> RpcPermissionPreset {
    match preset {
        vanora_core::permissions::PermissionPreset::AskForApproval => {
            RpcPermissionPreset::AskForApproval
        }
        vanora_core::permissions::PermissionPreset::ApproveForMe => {
            RpcPermissionPreset::ApproveForMe
        }
        vanora_core::permissions::PermissionPreset::FullAccess => RpcPermissionPreset::FullAccess,
        vanora_core::permissions::PermissionPreset::ReadOnly => RpcPermissionPreset::ReadOnly,
        vanora_core::permissions::PermissionPreset::Custom => RpcPermissionPreset::Custom,
    }
}

fn core_sandbox_mode(mode: vanora_protocol::SandboxMode) -> vanora_core::permissions::SandboxMode {
    match mode {
        vanora_protocol::SandboxMode::ReadOnly => vanora_core::permissions::SandboxMode::ReadOnly,
        vanora_protocol::SandboxMode::WorkspaceWrite => {
            vanora_core::permissions::SandboxMode::WorkspaceWrite
        }
        vanora_protocol::SandboxMode::DangerFullAccess => {
            vanora_core::permissions::SandboxMode::DangerFullAccess
        }
    }
}

fn rpc_sandbox_mode(mode: vanora_core::permissions::SandboxMode) -> vanora_protocol::SandboxMode {
    match mode {
        vanora_core::permissions::SandboxMode::ReadOnly => vanora_protocol::SandboxMode::ReadOnly,
        vanora_core::permissions::SandboxMode::WorkspaceWrite => {
            vanora_protocol::SandboxMode::WorkspaceWrite
        }
        vanora_core::permissions::SandboxMode::DangerFullAccess => {
            vanora_protocol::SandboxMode::DangerFullAccess
        }
    }
}

fn core_approval_policy(
    policy: vanora_protocol::ApprovalPolicy,
) -> vanora_core::permissions::ApprovalPolicy {
    match policy {
        vanora_protocol::ApprovalPolicy::OnRequest => {
            vanora_core::permissions::ApprovalPolicy::OnRequest
        }
        vanora_protocol::ApprovalPolicy::Never => vanora_core::permissions::ApprovalPolicy::Never,
    }
}

fn rpc_approval_policy(
    policy: vanora_core::permissions::ApprovalPolicy,
) -> vanora_protocol::ApprovalPolicy {
    match policy {
        vanora_core::permissions::ApprovalPolicy::OnRequest => {
            vanora_protocol::ApprovalPolicy::OnRequest
        }
        vanora_core::permissions::ApprovalPolicy::Never => vanora_protocol::ApprovalPolicy::Never,
    }
}

fn rpc_permission_settings(axes: vanora_core::permissions::PermissionAxes) -> PermissionSettings {
    PermissionSettings {
        sandbox_mode: rpc_sandbox_mode(axes.sandbox_mode),
        approval_policy: rpc_approval_policy(axes.approval),
        auto_review: axes.auto_review,
    }
}

/// Start from the preset when the client supplied one, then apply the explicit
/// axes on top.
fn apply_permission_settings(
    agent: &mut AgentSession,
    preset: Option<vanora_protocol::PermissionPreset>,
    sandbox_mode: Option<vanora_protocol::SandboxMode>,
    approval_policy: Option<vanora_protocol::ApprovalPolicy>,
    auto_review: Option<bool>,
) -> Result<()> {
    let mut axes = match preset {
        Some(preset) => core_permission_preset(preset).axes(),
        None => agent.permission_axes(),
    };
    if let Some(mode) = sandbox_mode {
        axes.sandbox_mode = core_sandbox_mode(mode);
    }
    if let Some(policy) = approval_policy {
        axes.approval = core_approval_policy(policy);
    }
    if let Some(auto_review) = auto_review {
        axes.auto_review = auto_review;
    }
    agent.set_permission_axes(axes)
}

fn core_thinking_selection(level: RpcThinkingLevel) -> ThinkingSelection {
    match level {
        RpcThinkingLevel::Off => ThinkingSelection::Off,
        RpcThinkingLevel::Minimal => ThinkingSelection::Level(ThinkingLevel::Minimal),
        RpcThinkingLevel::Low => ThinkingSelection::Level(ThinkingLevel::Low),
        RpcThinkingLevel::Medium => ThinkingSelection::Level(ThinkingLevel::Medium),
        RpcThinkingLevel::High => ThinkingSelection::Level(ThinkingLevel::High),
        RpcThinkingLevel::Xhigh => ThinkingSelection::Level(ThinkingLevel::Xhigh),
        RpcThinkingLevel::Max => ThinkingSelection::Level(ThinkingLevel::Max),
    }
}

fn rpc_thinking_level(selection: ThinkingSelection) -> RpcThinkingLevel {
    match selection {
        ThinkingSelection::Unspecified => RpcThinkingLevel::Medium,
        ThinkingSelection::Off => RpcThinkingLevel::Off,
        ThinkingSelection::Level(ThinkingLevel::Minimal) => RpcThinkingLevel::Minimal,
        ThinkingSelection::Level(ThinkingLevel::Low) => RpcThinkingLevel::Low,
        ThinkingSelection::Level(ThinkingLevel::Medium) => RpcThinkingLevel::Medium,
        ThinkingSelection::Level(ThinkingLevel::High) => RpcThinkingLevel::High,
        ThinkingSelection::Level(ThinkingLevel::Xhigh) => RpcThinkingLevel::Xhigh,
        ThinkingSelection::Level(ThinkingLevel::Max) => RpcThinkingLevel::Max,
    }
}

/// Resolve `Unspecified` to Pi's effective startup level for the selected
/// model: the default medium level when it supports reasoning, otherwise off.
fn rpc_effective_thinking_level(
    selection: ThinkingSelection,
    model: Option<&serde_json::Value>,
) -> RpcThinkingLevel {
    match selection {
        ThinkingSelection::Unspecified => {
            if model
                .and_then(|model| model.get("reasoning"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                RpcThinkingLevel::Medium
            } else {
                RpcThinkingLevel::Off
            }
        }
        selection => rpc_thinking_level(selection),
    }
}

fn thinking_level_changed_event(level: RpcThinkingLevel) -> serde_json::Value {
    json!({"type": "thinking_level_changed", "level": level})
}

fn write_thinking_level_change(
    output: &Output,
    previous: ThinkingSelection,
    current: ThinkingSelection,
) -> Result<()> {
    let level = rpc_thinking_level(current);
    if rpc_thinking_level(previous) == level {
        return Ok(());
    }
    write_record(
        output,
        &RpcOutputRecord::Event(thinking_level_changed_event(level)),
    )
}

fn respond_new_session(
    agent: &mut AgentSession,
    output: &Output,
    id: Option<String>,
    parent_session: Option<String>,
    queue_updates: &QueueUpdateEmitter,
) -> Result<()> {
    let result = agent.new_session(parent_session.as_deref());
    queue_updates.emit_if_changed(output, false)?;
    match result {
        Ok(_) => write_response(
            output,
            RpcResponse::success(
                id,
                "new_session",
                Some(serde_json::to_value(vanora_protocol::NewSessionResult {
                    cancelled: false,
                    session_id: agent.session_id().map(|session_id| session_id.to_string()),
                })?),
            ),
        ),
        Err(error) => write_failure(output, id, "new_session", format!("{error:#}")),
    }
}

/// Run one headless JSONL RPC process over stdin/stdout.
pub async fn run(agent: &mut AgentSession, switch_context: SessionSwitchContext) -> Result<()> {
    let mut model_snapshot = RpcModelSnapshot::default();
    model_snapshot.refresh(agent).await;
    let mut queue = agent.queue_handle();
    let mut queue_updates = QueueUpdateEmitter::new(queue.clone());
    let mut retry_control = agent.retry_control_handle();
    let mut bash_control = agent.bash_control_handle();
    let mut bash_executor = agent.rpc_bash_execution_handle();
    let mut session_name = agent.session_name_control_handle();
    let mut session_reader = agent.session_read_handle();
    let output = Arc::new(Mutex::new(io::stdout()));
    let (input_sender, mut input_receiver) = mpsc::unbounded_channel();
    spawn_input_reader(input_sender.clone());
    // Keep IDs unique across prompts so a delayed reply cannot target a newer request.
    let interaction_ids = InteractionIdAllocator::new();

    loop {
        match input_receiver.recv().await {
            Some(InputRecord::Record(RpcInputRecord::InteractionResponse(_))) => {}
            Some(InputRecord::Record(RpcInputRecord::Command(command))) => {
                if let RpcCommand::SwitchSession { id, session_path } = command {
                    if respond_switch_session(agent, &switch_context, &output, id, &session_path)
                        .await?
                    {
                        queue = agent.queue_handle();
                        queue_updates = QueueUpdateEmitter::new(queue.clone());
                        retry_control = agent.retry_control_handle();
                        bash_control = agent.bash_control_handle();
                        bash_executor = agent.rpc_bash_execution_handle();
                        session_name = agent.session_name_control_handle();
                        model_snapshot.refresh(agent).await;
                    }
                    session_reader = agent.session_read_handle();
                } else if let RpcCommand::Compact {
                    id,
                    custom_instructions,
                } = command
                {
                    if run_compact(CliRunCompactParams {
                        agent,
                        queue: &queue,
                        id,
                        custom_instructions,
                        output: &output,
                        model_snapshot: &model_snapshot,
                        session_reader: session_reader.as_ref(),
                        session_name: &session_name,
                        bash_control: &bash_control,
                        bash_executor: bash_executor.clone(),
                        input_sender: input_sender.clone(),
                        input: &mut input_receiver,
                    })
                    .await?
                    {
                        break;
                    }
                    session_reader = agent.session_read_handle();
                    flush_rpc_bash_results(agent, &output)?;
                } else if let RpcCommand::Bash {
                    id,
                    command,
                    exclude_from_context,
                } = command
                {
                    spawn_rpc_bash(
                        bash_executor.clone(),
                        input_sender.clone(),
                        Arc::clone(&output),
                        id,
                        command,
                        exclude_from_context,
                    );
                } else if let RpcCommand::Prompt {
                    id,
                    message,
                    images,
                    ..
                } = command
                {
                    let images = match parse_image_contents(&images) {
                        Ok(images) => images,
                        Err(error) => {
                            write_failure(&output, id, "prompt", format!("{error:#}"))?;
                            continue;
                        }
                    };
                    let pending = Arc::new(Mutex::new(PendingInteractionState::default()));
                    let (interaction_client, interaction_receiver) =
                        vanora_core::InteractionClient::channel_with_allocator(
                            interaction_ids.clone(),
                        );
                    agent.set_interaction_client(interaction_client);
                    spawn_interaction_writer(
                        interaction_receiver,
                        Arc::clone(&output),
                        Arc::clone(&pending),
                    );
                    let prompt_result = run_prompt(CliRunPromptParams {
                        agent,
                        queue: queue.clone(),
                        queue_updates: &queue_updates,
                        prompt: message,
                        images,
                        id,
                        output: Arc::clone(&output),
                        pending: Arc::clone(&pending),
                        session_reader: session_reader.clone(),
                        retry_control: retry_control.clone(),
                        session_name: session_name.clone(),
                        bash_control: bash_control.clone(),
                        bash_executor: bash_executor.clone(),
                        input_sender: input_sender.clone(),
                        input: &mut input_receiver,
                        model_snapshot: &model_snapshot,
                        notification_mode: switch_context.task_completion_notification_mode,
                    })
                    .await;
                    close_pending_interactions(&pending, &output)?;
                    agent.clear_interaction_client();
                    let (eof, new_session, manual_compaction, pending_session_switch) =
                        prompt_result?;
                    model_snapshot.refresh_active(agent);
                    if let Some(new_session) = new_session {
                        respond_new_session(
                            agent,
                            &output,
                            new_session.id,
                            new_session.parent_session,
                            &queue_updates,
                        )?;
                    }
                    if let Some(manual_compaction) = manual_compaction {
                        let compact_eof = run_compact(CliRunCompactParams {
                            agent,
                            queue: &queue,
                            id: manual_compaction.id,
                            custom_instructions: manual_compaction.custom_instructions,
                            output: &output,
                            model_snapshot: &model_snapshot,
                            session_reader: session_reader.as_ref(),
                            session_name: &session_name,
                            bash_control: &bash_control,
                            bash_executor: bash_executor.clone(),
                            input_sender: input_sender.clone(),
                            input: &mut input_receiver,
                        })
                        .await?;
                        if compact_eof {
                            break;
                        }
                    }
                    if let Some(pending_session_switch) = pending_session_switch
                        && complete_switch_session(
                            agent,
                            &switch_context,
                            &output,
                            pending_session_switch.id,
                            &pending_session_switch.target,
                            true,
                        )
                        .await?
                    {
                        queue = agent.queue_handle();
                        queue_updates = QueueUpdateEmitter::new(queue.clone());
                        retry_control = agent.retry_control_handle();
                        bash_control = agent.bash_control_handle();
                        bash_executor = agent.rpc_bash_execution_handle();
                        session_name = agent.session_name_control_handle();
                        model_snapshot.refresh(agent).await;
                    }
                    if eof {
                        break;
                    }
                    flush_rpc_bash_results(agent, &output)?;
                    session_reader = agent.session_read_handle();
                } else {
                    let starts_goal = matches!(&command, RpcCommand::SetGoal { .. });
                    handle_idle_command(
                        command,
                        agent,
                        &queue,
                        &queue_updates,
                        &output,
                        &mut model_snapshot,
                    )
                    .await?;
                    session_reader = agent.session_read_handle();
                    // A new or resumed goal starts working without another
                    // prompt, matching the TUI and server sessions.
                    if starts_goal && agent.goal_state().active().is_some() {
                        // A failed automatic turn must not end the JSONL
                        // session; report it and keep serving commands.
                        if let Err(error) = run_goal_continuation(
                            agent,
                            &interaction_ids,
                            &output,
                            &queue_updates,
                            &queue,
                            &bash_control,
                            &input_sender,
                            &mut input_receiver,
                            &model_snapshot,
                        )
                        .await
                        {
                            write_record(
                                &output,
                                &RpcOutputRecord::Event(json!({
                                    "type": "error",
                                    "message": format!("goal continuation failed: {error:#}"),
                                })),
                            )?;
                        }
                        session_reader = agent.session_read_handle();
                    }
                }
            }
            Some(InputRecord::BashFinished { id, result }) => {
                flush_rpc_bash_results(agent, &output)?;
                write_bash_result(&output, id, result)?;
                session_reader = agent.session_read_handle();
            }
            Some(InputRecord::UnknownCommand { id, command }) => {
                write_failure(
                    &output,
                    id,
                    command.clone(),
                    format!("unsupported command: {command}"),
                )?;
            }
            Some(InputRecord::ParseError(error)) => {
                write_failure(
                    &output,
                    None,
                    "parse",
                    format!("failed to parse command: {error}"),
                )?;
            }
            Some(InputRecord::ReadError(error)) => {
                write_failure(
                    &output,
                    None,
                    "input",
                    format!("could not read stdin: {error}"),
                )?;
                break;
            }
            Some(InputRecord::Eof) | None => break,
        }
    }

    queue.abort();
    queue.wait_for_idle().await;
    bash_control.abort_bash();
    bash_control.wait_for_idle().await;
    flush_rpc_bash_results(agent, &output)?;
    while let Ok(record) = input_receiver.try_recv() {
        if let InputRecord::BashFinished { id, result } = record {
            write_bash_result(&output, id, result)?;
        }
    }
    agent.clear_interaction_client();
    Ok(())
}

fn spawn_rpc_bash(
    executor: RpcBashExecutionHandle,
    input_sender: mpsc::UnboundedSender<InputRecord>,
    output: Output,
    id: Option<String>,
    command: String,
    exclude_from_context: bool,
) {
    let bash_task = executor.start(command, exclude_from_context);
    tokio::spawn(async move {
        let event_id = id.clone();
        let event_output = Arc::clone(&output);
        let mut on_output = |delta: &str| -> Result<()> {
            let mut event = json!({
                "type": "bash_execution_update",
                "delta": delta,
            });
            if let Some(id) = &event_id {
                event["id"] = json!(id);
            }
            write_record(&event_output, &RpcOutputRecord::Event(event))
        };
        let result = bash_task
            .execute_and_record(&mut on_output)
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = input_sender.send(InputRecord::BashFinished { id, result });
    });
}

fn write_bash_result(
    output: &Output,
    id: Option<String>,
    result: std::result::Result<BashExecutionResult, String>,
) -> Result<()> {
    match result {
        Ok(result) => write_response(
            output,
            RpcResponse::success(id, "bash", Some(serde_json::to_value(result)?)),
        ),
        Err(error) => write_failure(output, id, "bash", error),
    }
}

fn write_session_info_changed(output: &Output, name: Option<String>) -> Result<()> {
    let mut mapper = PiJsonEventMapper::default();
    for event in mapper.map(AgentEvent::SessionInfoChanged { name })? {
        write_record(output, &RpcOutputRecord::Event(event))?;
    }
    Ok(())
}

fn flush_rpc_bash_results(agent: &mut AgentSession, output: &Output) -> Result<()> {
    let mut event_mapper = PiJsonEventMapper::default();
    let mut sink = |event: AgentEvent| -> Result<()> {
        for value in event_mapper.map(event)? {
            write_record(output, &RpcOutputRecord::Event(value))?;
        }
        Ok(())
    };
    agent.flush_rpc_bash_results(&mut sink)?;
    Ok(())
}

struct CliRunCompactParams<'a> {
    agent: &'a mut AgentSession,
    queue: &'a AgentQueueHandle,
    id: Option<String>,
    custom_instructions: Option<String>,
    output: &'a Output,
    model_snapshot: &'a RpcModelSnapshot,
    session_reader: Option<&'a SessionReadHandle>,
    session_name: &'a SessionNameHandle,
    bash_control: &'a BashControlHandle,
    bash_executor: RpcBashExecutionHandle,
    input_sender: mpsc::UnboundedSender<InputRecord>,
    input: &'a mut mpsc::UnboundedReceiver<InputRecord>,
}

async fn run_compact(params: CliRunCompactParams<'_>) -> Result<bool> {
    let CliRunCompactParams {
        agent,
        queue,
        id,
        custom_instructions,
        output,
        model_snapshot,
        session_reader,
        session_name,
        bash_control,
        bash_executor,
        input_sender,
        input,
    } = params;
    model_snapshot.remember_model(agent.model_info().ok());
    let mut event_mapper = PiJsonEventMapper::default();
    let mut sink = |event| {
        for value in event_mapper.map(event)? {
            write_record(output, &RpcOutputRecord::Event(value))?;
        }
        Ok(())
    };
    let compact_future = agent.compact_with_events(custom_instructions.as_deref(), &mut sink);
    tokio::pin!(compact_future);
    let mut abort_ids = Vec::new();
    let mut eof = false;
    let result = loop {
        tokio::select! {
            biased;
            result = &mut compact_future => break result,
            input_record = input.recv(), if !eof => {
                match input_record {
                    Some(InputRecord::Record(RpcInputRecord::InteractionResponse(_))) => {}
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::ReplyInteraction { id, interaction_id, .. }))) => {
                        write_response(output, RpcResponse::interaction_reply(id, interaction_id, InteractionReplyStatus::NotPending))?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::Compact { id, .. }))) => {
                        write_failure(
                            output,
                            id,
                            "compact",
                            "cannot compact while the session is running; retry after it settles",
                        )?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::Abort { id }))) => {
                        queue.abort();
                        abort_ids.push(id);
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::AbortRetry { id }))) => {
                        write_response(output, RpcResponse::success(id, "abort_retry", None))?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::AbortBash { id }))) => {
                        bash_control.abort_bash();
                        write_response(output, RpcResponse::success(id, "abort_bash", None))?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::Bash { id, command, exclude_from_context }))) => {
                        spawn_rpc_bash(
                            bash_executor.clone(),
                            input_sender.clone(),
                            Arc::clone(output),
                            id,
                            command,
                            exclude_from_context,
                        );
                    }
                    Some(InputRecord::BashFinished { id, result }) => {
                        write_bash_result(output, id, result)?;
                    }
                    Some(InputRecord::UnknownCommand { id, command }) => {
                        write_failure(
                            output,
                            id,
                            command.clone(),
                            format!("unsupported command: {command}"),
                        )?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::SetSessionName { id, name }))) => {
                        match session_name.set(&name) {
                            Ok(()) => {
                                write_session_info_changed(output, session_name.get())?;
                                write_response(output, RpcResponse::success(id, "set_session_name", None))?;
                            }
                            Err(error) => write_failure(output, id, "set_session_name", format!("{error:#}"))?,
                        }
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(RpcCommand::ExportHtml { id, output_path }))) => {
                        write_export_html_response(output, id, output_path.as_deref(), session_reader)?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(command @ (
                        RpcCommand::GetState { .. }
                        | RpcCommand::GetMessages { .. }
                        | RpcCommand::GetForkMessages { .. }
                        | RpcCommand::GetEntries { .. }
                        | RpcCommand::GetTree { .. }
                        | RpcCommand::GetLastAssistantText { .. }
                        | RpcCommand::GetSessionStats { .. }
                        | RpcCommand::GetCommands { .. }
                        | RpcCommand::GetAvailableModels { .. }
                        | RpcCommand::GetAvailableThinkingLevels { .. }
                    )))) => {
                        let response = model_read_response(&command, model_snapshot).or_else(|| {
                            session_read_response(
                                &command,
                                session_reader,
                                queue,
                                SessionReadOptions {
                                    is_compacting: true,
                                    active_model: model_snapshot.active_model(),
                                    ..SessionReadOptions::default()
                                },
                            )
                        }).expect("matched session read command");
                        write_response(output, response)?;
                    }
                    Some(InputRecord::Record(RpcInputRecord::Command(command))) => {
                        write_failure(
                            output,
                            command.id().map(str::to_owned),
                            command.command_name(),
                            "cannot modify the session while compaction is running; retry after it settles",
                        )?;
                    }
                    Some(InputRecord::ParseError(error)) => write_failure(
                        output,
                        None,
                        "parse",
                        format!("failed to parse command: {error}"),
                    )?,
                    Some(InputRecord::ReadError(error)) => {
                        write_failure(
                            output,
                            None,
                            "input",
                            format!("could not read stdin: {error}"),
                        )?;
                        queue.abort();
                        eof = true;
                    }
                    Some(InputRecord::Eof) | None => {
                        queue.abort();
                        eof = true;
                    }
                }
            }
        }
    };

    match result {
        Ok(result) => write_response(
            output,
            RpcResponse::success(id, "compact", Some(compact_result_value(result)?)),
        )?,
        Err(error) => write_failure(output, id, "compact", format!("{error:#}"))?,
    }
    for id in abort_ids {
        write_response(output, RpcResponse::success(id, "abort", None))?;
    }
    Ok(eof)
}

fn compact_result_value(result: ManualCompactionResult) -> Result<serde_json::Value> {
    let usage = result.usage.as_ref().map(pi_usage);
    Ok(serde_json::to_value(CompactResult {
        summary: result.summary,
        tokens_before: result.tokens_before,
        estimated_tokens_after: result.estimated_tokens_after,
        first_kept_entry_id: result.first_kept_entry_id,
        retained_messages: result.retained_messages,
        usage,
    })?)
}

async fn handle_idle_command(
    command: RpcCommand,
    agent: &mut AgentSession,
    queue: &AgentQueueHandle,
    queue_updates: &QueueUpdateEmitter,
    output: &Output,
    model_snapshot: &mut RpcModelSnapshot,
) -> Result<()> {
    match command {
        RpcCommand::Steer {
            id,
            message,
            images,
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => return write_failure(output, id, "steer", format!("{error:#}")),
            };
            let disposition = match queue.steer_with_raw_images(message, images).await {
                Ok(disposition) => disposition,
                Err(error) => return write_failure(output, id, "steer", format!("{error:#}")),
            };
            queue_updates.emit_if_changed(output, false)?;
            let data = json!({ "disposition": disposition });
            write_response(output, RpcResponse::success(id, "steer", Some(data)))
        }
        RpcCommand::FollowUp {
            id,
            message,
            images,
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => {
                    return write_failure(output, id, "follow_up", format!("{error:#}"));
                }
            };
            let disposition = match queue.follow_up_with_raw_images(message, images).await {
                Ok(disposition) => disposition,
                Err(error) => {
                    return write_failure(output, id, "follow_up", format!("{error:#}"));
                }
            };
            queue_updates.emit_if_changed(output, false)?;
            let data = json!({ "disposition": disposition });
            write_response(output, RpcResponse::success(id, "follow_up", Some(data)))
        }
        RpcCommand::Abort { id } => {
            queue.abort();
            write_response(output, RpcResponse::success(id, "abort", None))
        }
        RpcCommand::ReplyInteraction {
            id, interaction_id, ..
        } => write_response(
            output,
            RpcResponse::interaction_reply(id, interaction_id, InteractionReplyStatus::NotPending),
        ),
        RpcCommand::ClearQueue { id } => {
            let cleared = queue.clear_queue();
            queue_updates.emit_if_changed(output, true)?;
            write_response(
                output,
                RpcResponse::success(
                    id,
                    "clear_queue",
                    Some(json!({ "steering": cleared.steering, "followUp": cleared.follow_up })),
                ),
            )
        }
        RpcCommand::SetSteeringMode { id, mode } => {
            queue.set_steering_mode(core_queue_mode(mode));
            write_response(output, RpcResponse::success(id, "set_steering_mode", None))
        }
        RpcCommand::SetFollowUpMode { id, mode } => {
            queue.set_follow_up_mode(core_queue_mode(mode));
            write_response(output, RpcResponse::success(id, "set_follow_up_mode", None))
        }
        RpcCommand::SetThinkingLevel { id, level } => {
            let previous = agent.thinking_selection();
            match agent.set_thinking_selection(core_thinking_selection(level)) {
                Ok(()) => {
                    write_thinking_level_change(output, previous, agent.thinking_selection())?;
                    write_response(output, RpcResponse::success(id, "set_thinking_level", None))
                }
                Err(error) => write_failure(output, id, "set_thinking_level", format!("{error:#}")),
            }
        }
        RpcCommand::CycleThinkingLevel { id } => {
            let previous = agent.thinking_selection();
            match agent.cycle_thinking_level() {
                Ok(level) => {
                    write_thinking_level_change(output, previous, agent.thinking_selection())?;
                    write_response(
                        output,
                        RpcResponse::success(
                            id,
                            "cycle_thinking_level",
                            level.map(|level| json!({"level": level})),
                        ),
                    )
                }
                Err(error) => {
                    write_failure(output, id, "cycle_thinking_level", format!("{error:#}"))
                }
            }
        }
        RpcCommand::SetModel {
            id,
            provider,
            model_id,
            fast,
        } => {
            let previous = agent.thinking_selection();
            let speed = vanora_core::ModelSpeed::from_fast(fast.unwrap_or_default());
            match agent
                .set_model_with_speed(&provider, &model_id, speed)
                .await
            {
                Ok(model) => {
                    write_thinking_level_change(output, previous, agent.thinking_selection())?;
                    model_snapshot.refresh(agent).await;
                    write_response(output, RpcResponse::success(id, "set_model", Some(model)))
                }
                Err(error) => write_failure(output, id, "set_model", format!("{error:#}")),
            }
        }
        RpcCommand::CycleModel { id, direction } => {
            let previous = agent.thinking_selection();
            match agent
                .cycle_model_with_direction(core_cycle_direction(direction))
                .await
            {
                Ok(result) => {
                    write_thinking_level_change(output, previous, agent.thinking_selection())?;
                    model_snapshot.refresh(agent).await;
                    write_response(output, RpcResponse::success(id, "cycle_model", result))
                }
                Err(error) => write_failure(output, id, "cycle_model", format!("{error:#}")),
            }
        }
        command @ (RpcCommand::GetAvailableModels { .. }
        | RpcCommand::GetAvailableThinkingLevels { .. }) => write_response(
            output,
            model_read_response(&command, model_snapshot).expect("matched model read command"),
        ),
        RpcCommand::SetAutoCompaction { id, enabled } => {
            match agent.set_auto_compaction_enabled(enabled) {
                Ok(()) => write_response(
                    output,
                    RpcResponse::success(id, "set_auto_compaction", None),
                ),
                Err(error) => {
                    write_failure(output, id, "set_auto_compaction", format!("{error:#}"))
                }
            }
        }
        RpcCommand::SetAutoRetry { id, enabled } => match agent.set_auto_retry_enabled(enabled) {
            Ok(()) => write_response(output, RpcResponse::success(id, "set_auto_retry", None)),
            Err(error) => write_failure(output, id, "set_auto_retry", format!("{error:#}")),
        },
        RpcCommand::AbortRetry { id } => {
            agent.retry_control_handle().abort_retry();
            write_response(output, RpcResponse::success(id, "abort_retry", None))
        }
        RpcCommand::AbortBash { id } => {
            agent.bash_control_handle().abort_bash();
            write_response(output, RpcResponse::success(id, "abort_bash", None))
        }
        RpcCommand::SetSessionName { id, name } => match agent.set_session_name(&name) {
            Ok(()) => {
                write_session_info_changed(output, agent.session_name())?;
                write_response(output, RpcResponse::success(id, "set_session_name", None))
            }
            Err(error) => write_failure(output, id, "set_session_name", format!("{error:#}")),
        },
        RpcCommand::SetGoal { id, input } => match agent.apply_goal_action(&input) {
            Ok(result) => write_response(
                output,
                RpcResponse::success(id, "set_goal", Some(json!(result))),
            ),
            Err(error) => write_failure(output, id, "set_goal", format!("{error:#}")),
        },
        RpcCommand::SetPlan { id, input } => match agent.apply_plan_action(&input) {
            Ok(plan) => write_response(
                output,
                RpcResponse::success(id, "set_plan", Some(json!(plan))),
            ),
            Err(error) => write_failure(output, id, "set_plan", format!("{error:#}")),
        },
        RpcCommand::SetPermissionPreset { id, preset } => {
            let result = permission_preset_from_command(preset)
                .and_then(|preset| agent.set_permission_preset(preset));
            match result {
                Ok(()) => write_response(
                    output,
                    RpcResponse::success(id, "set_permission_preset", None),
                ),
                Err(error) => {
                    write_failure(output, id, "set_permission_preset", format!("{error:#}"))
                }
            }
        }
        RpcCommand::SetPermissions {
            id,
            preset,
            sandbox_mode,
            approval_policy,
            auto_review,
        } => match apply_permission_settings(
            agent,
            preset,
            sandbox_mode,
            approval_policy,
            auto_review,
        ) {
            Ok(()) => write_response(
                output,
                RpcResponse::success(
                    id,
                    "set_permissions",
                    Some(json!({
                        "preset": rpc_permission_preset(agent.permission_preset()),
                        "permission": rpc_permission_settings(agent.permission_axes()),
                    })),
                ),
            ),
            Err(error) => write_failure(output, id, "set_permissions", format!("{error:#}")),
        },
        RpcCommand::ExportHtml { id, output_path } => {
            let reader = agent.session_read_handle();
            write_export_html_response(output, id, output_path.as_deref(), reader.as_ref())
        }
        RpcCommand::NewSession { id, parent_session } => {
            respond_new_session(agent, output, id, parent_session, queue_updates)
        }
        RpcCommand::Fork { id, entry_id } => {
            let entry_id = match entry_id.parse::<vanora_core::EntryId>() {
                Ok(entry_id) => entry_id,
                Err(error) => return write_failure(output, id, "fork", error.to_string()),
            };
            match agent
                .fork_session(Some(entry_id), SessionForkPosition::Before)
                .await
            {
                Ok(result) => {
                    let mut data = json!({
                        "cancelled": false,
                        "sessionId": result.session_id.to_string(),
                    });
                    if let Some(text) = result.selected_text {
                        data["text"] = json!(text);
                    }
                    if !result.selected_images.is_empty() {
                        data["selectedImages"] = json!(result.selected_images);
                    }
                    write_response(output, RpcResponse::success(id, "fork", Some(data)))
                }
                Err(error) => write_failure(output, id, "fork", format!("{error:#}")),
            }
        }
        RpcCommand::Clone { id } => match agent.fork_session(None, SessionForkPosition::At).await {
            Ok(result) => write_response(
                output,
                RpcResponse::success(
                    id,
                    "clone",
                    Some(json!({
                        "cancelled": false,
                        "sessionId": result.session_id.to_string(),
                    })),
                ),
            ),
            Err(error) => write_failure(output, id, "clone", format!("{error:#}")),
        },
        command @ (RpcCommand::GetState { .. }
        | RpcCommand::GetMessages { .. }
        | RpcCommand::GetForkMessages { .. }
        | RpcCommand::GetEntries { .. }
        | RpcCommand::GetTree { .. }
        | RpcCommand::GetLastAssistantText { .. }
        | RpcCommand::GetSessionStats { .. }
        | RpcCommand::GetCommands { .. }) => write_response(
            output,
            session_read_response(
                &command,
                agent.session_read_handle().as_ref(),
                queue,
                SessionReadOptions {
                    active_model: agent.model_info().ok(),
                    context_usage: agent.context_usage(),
                    permission_preset: Some(rpc_permission_preset(agent.permission_preset())),
                    permission: Some(rpc_permission_settings(agent.permission_axes())),
                    ..SessionReadOptions::default()
                },
            )
            .expect("matched session read command"),
        ),
        RpcCommand::Prompt { .. } => {
            unreachable!("prompt commands are handled by the session loop")
        }
        unsupported => write_failure(
            output,
            unsupported.id().map(str::to_owned),
            unsupported.command_name(),
            "this command is not implemented by the current headless runtime",
        ),
    }
}

struct CliRunPromptParams<'a> {
    agent: &'a mut AgentSession,
    queue: AgentQueueHandle,
    queue_updates: &'a QueueUpdateEmitter,
    prompt: String,
    images: Vec<RawImageContent>,
    id: Option<String>,
    output: Output,
    pending: PendingInteractions,
    session_reader: Option<SessionReadHandle>,
    retry_control: RetryControlHandle,
    session_name: SessionNameHandle,
    bash_control: BashControlHandle,
    bash_executor: RpcBashExecutionHandle,
    input_sender: mpsc::UnboundedSender<InputRecord>,
    input: &'a mut mpsc::UnboundedReceiver<InputRecord>,
    model_snapshot: &'a RpcModelSnapshot,
    notification_mode: TaskCompletionNotificationMode,
}

/// Run one automatic goal turn in a headless RPC session.
///
/// Aborts, interaction replies, and prompts are handled while the turn runs;
/// prompts are steered or followed up like a prompt turn, and commands that need
/// an idle session are put back on the input channel and handled after it
/// settles.
#[allow(clippy::too_many_arguments)]
async fn run_goal_continuation(
    agent: &mut AgentSession,
    interaction_ids: &InteractionIdAllocator,
    output: &Output,
    queue_updates: &QueueUpdateEmitter,
    queue: &AgentQueueHandle,
    bash_control: &BashControlHandle,
    input_sender: &mpsc::UnboundedSender<InputRecord>,
    input: &mut mpsc::UnboundedReceiver<InputRecord>,
    model_snapshot: &RpcModelSnapshot,
) -> Result<()> {
    let pending = Arc::new(Mutex::new(PendingInteractionState::default()));
    let (interaction_client, interaction_receiver) =
        vanora_core::InteractionClient::channel_with_allocator(interaction_ids.clone());
    agent.set_interaction_client(interaction_client);
    spawn_interaction_writer(
        interaction_receiver,
        Arc::clone(output),
        Arc::clone(&pending),
    );
    let cancellation = CancellationToken::new();
    let mut event_mapper = PiJsonEventMapper::default();
    let mut input_open = true;
    let mut abort_ids = Vec::new();
    // Commands that need an idle session are replayed after this turn in the
    // order they arrived; end-of-input goes last so they are still answered.
    let mut deferred = Vec::new();
    let mut saw_eof = false;
    let result = {
        let mut sink = |event: AgentEvent| -> Result<()> {
            if matches!(&event, AgentEvent::MessageStart { message } if message.get("role").and_then(serde_json::Value::as_str) == Some("user"))
            {
                queue_updates.emit_if_changed(output, false)?;
            }
            write_session_run_event(output, &mut event_mapper, model_snapshot, event)
        };
        let future = agent.continue_goal(&cancellation, &mut sink);
        tokio::pin!(future);
        loop {
            tokio::select! {
                biased;
                result = &mut future => break result,
                next = input.recv(), if input_open => {
                    let Some(record) = next else {
                        input_open = false;
                        continue;
                    };
                    match record {
                        InputRecord::Record(RpcInputRecord::InteractionResponse(message)) => {
                            handle_interaction_response(
                                message.id,
                                message.response,
                                &pending,
                                output,
                            )?;
                        }
                        InputRecord::Record(RpcInputRecord::Command(RpcCommand::Abort { id })) => {
                            queue.abort();
                            abort_ids.push(id);
                        }
                        InputRecord::Record(RpcInputRecord::Command(RpcCommand::AbortRetry { id })) => {
                            write_response(output, RpcResponse::success(id, "abort_retry", None))?;
                        }
                        InputRecord::Record(RpcInputRecord::Command(RpcCommand::AbortBash { id })) => {
                            bash_control.abort_bash();
                            write_response(output, RpcResponse::success(id, "abort_bash", None))?;
                        }
                        InputRecord::Record(RpcInputRecord::Command(RpcCommand::Prompt {
                            id,
                            message,
                            images,
                            streaming_behavior,
                        })) => {
                            queue_streaming_prompt(
                                id,
                                message,
                                images,
                                streaming_behavior,
                                queue,
                                queue_updates,
                                output,
                            )
                            .await?;
                        }
                        InputRecord::Eof => {
                            saw_eof = true;
                            input_open = false;
                        }
                        InputRecord::ReadError(error) => {
                            deferred.push(InputRecord::ReadError(error));
                            input_open = false;
                        }
                        record => deferred.push(record),
                    }
                }
            }
        }
    };
    for record in deferred {
        let _ = input_sender.send(record);
    }
    if saw_eof {
        let _ = input_sender.send(InputRecord::Eof);
    }
    for id in abort_ids {
        write_response(output, RpcResponse::success(id, "abort", None))?;
    }
    agent.clear_interaction_client();
    close_pending_interactions(&pending, output)?;
    flush_rpc_bash_results(agent, output)?;
    result.map(|_| ())
}

fn write_session_run_event(
    output: &Output,
    event_mapper: &mut PiJsonEventMapper,
    model_snapshot: &RpcModelSnapshot,
    event: AgentEvent,
) -> Result<()> {
    // The generic Pi output mapper omits Vanora's applied session switches.
    // RPC clients need the applied model, including an in-memory speed change.
    if let AgentEvent::SessionModelChanged { model } = &event {
        model_snapshot.remember_model(Some(model.clone()));
        return write_record(
            output,
            &RpcOutputRecord::Event(serde_json::to_value(event)?),
        );
    }

    for value in event_mapper.map(event)? {
        write_record(output, &RpcOutputRecord::Event(value))?;
    }
    Ok(())
}

async fn run_prompt(
    params: CliRunPromptParams<'_>,
) -> Result<(
    bool,
    Option<PendingNewSession>,
    Option<PendingManualCompaction>,
    Option<PendingSwitchSession>,
)> {
    let CliRunPromptParams {
        agent,
        queue,
        queue_updates,
        prompt,
        images,
        id,
        output,
        pending,
        session_reader,
        retry_control,
        session_name,
        bash_control,
        bash_executor,
        input_sender,
        input,
        model_snapshot,
        notification_mode,
    } = params;
    model_snapshot.remember_model(agent.model_info().ok());
    let cancellation = CancellationToken::new();
    let mut abort_ids = Vec::new();
    let pending_switch = agent.pending_switch_handle();
    let (result, accepted, eof, new_session, manual_compaction, pending_session_switch) = {
        let mut accepted = false;
        let mut eof = false;
        let mut new_session = None;
        let mut manual_compaction = None;
        let mut pending_session_switch = None;
        let prompt_id = id.clone();
        let notification_prompt = prompt.clone();
        let mut notification = TaskNotificationTracker::default();
        let mut event_mapper = PiJsonEventMapper::default();
        let mut sink = |event: AgentEvent| -> Result<()> {
            notification.observe(&event);
            if let AgentEvent::AgentSettled { aborted } = &event {
                notification.notify(
                    Some(&notification_prompt),
                    notification_mode,
                    *aborted,
                    true,
                );
            }
            if matches!(&event, AgentEvent::MessageStart { message } if message.get("role").and_then(serde_json::Value::as_str) == Some("user"))
            {
                queue_updates.emit_if_changed(&output, false)?;
            }
            if !accepted && matches!(&event, AgentEvent::AgentStart) {
                write_response(
                    &output,
                    RpcResponse::success(
                        prompt_id.clone(),
                        "prompt",
                        Some(json!({ "disposition": "started" })),
                    ),
                )?;
                accepted = true;
            }
            write_session_run_event(&output, &mut event_mapper, model_snapshot, event)
        };

        let result = {
            let prompt_future =
                agent.prompt_with_raw_images_with_cancel(prompt, images, &cancellation, &mut sink);
            tokio::pin!(prompt_future);
            let mut input_closed = false;
            loop {
                tokio::select! {
                    biased;
                    result = &mut prompt_future => break result,
                    next = input.recv(), if !input_closed => {
                        match next {
                            Some(InputRecord::Record(RpcInputRecord::InteractionResponse(message))) => {
                                handle_interaction_response(message.id, message.response, &pending, &output)?;
                            }
                            Some(InputRecord::Record(RpcInputRecord::Command(command))) => {
                                let is_new_session = matches!(&command, RpcCommand::NewSession { .. });
                                let is_session_switch = matches!(&command, RpcCommand::SwitchSession { .. });
                                handle_running_command(CliHandleRunningCommandParams {
                                    command,
                                    queue: &queue,
                                    queue_updates,
                                    output: &output,
                                    pending: &pending,
                                    session_reader: session_reader.as_ref(),
                                    retry_control: &retry_control,
                                    session_name: &session_name,
                                    bash_control: &bash_control,
                                    bash_executor: &bash_executor,
                                    input_sender: &input_sender,
                                    pending_new_session: &mut new_session,
                                    pending_manual_compaction: &mut manual_compaction,
                                    pending_session_switch: &mut pending_session_switch,
                                    cancellation: &cancellation,
                                    abort_ids: &mut abort_ids,
                                    model_snapshot,
                                    pending_switch: &pending_switch,
                                }).await?;
                                if (is_new_session && new_session.is_some())
                                    || (is_session_switch && pending_session_switch.is_some())
                                {
                                    cancellation.cancel();
                                    close_pending_interactions(&pending, &output)?;
                                    input_closed = true;
                                }
                            }
                            Some(InputRecord::BashFinished { id, result }) => {
                                write_bash_result(&output, id, result)?;
                            }
                            Some(InputRecord::UnknownCommand { id, command }) => {
                                write_failure(
                                    &output,
                                    id,
                                    command.clone(),
                                    format!("unsupported command: {command}"),
                                )?;
                            }
                            Some(InputRecord::ParseError(error)) => {
                                write_failure(&output, None, "parse", format!("failed to parse command: {error}"))?;
                            }
                            Some(InputRecord::ReadError(error)) => {
                                cancellation.cancel();
                                close_pending_interactions(&pending, &output)?;
                                write_failure(&output, None, "input", format!("could not read stdin: {error}"))?;
                                eof = true;
                                input_closed = true;
                            }
                            Some(InputRecord::Eof) | None => {
                                cancellation.cancel();
                                close_pending_interactions(&pending, &output)?;
                                eof = true;
                                input_closed = true;
                            }
                        }
                    }
                }
            }
        };
        drop(sink);
        (
            result,
            accepted,
            eof,
            new_session,
            manual_compaction,
            pending_session_switch,
        )
    };

    queue.wait_for_idle().await;
    if !accepted {
        match &result {
            Ok(()) => write_response(
                &output,
                RpcResponse::success(id, "prompt", Some(json!({ "disposition": "started" }))),
            )?,
            Err(error) => write_failure(&output, id, "prompt", format!("{error:#}"))?,
        }
    }
    // Reply for this run before the input loop can start another prompt.
    for id in abort_ids {
        write_response(&output, RpcResponse::success(id, "abort", None))?;
    }
    Ok((eof, new_session, manual_compaction, pending_session_switch))
}

struct CliHandleRunningCommandParams<'a> {
    command: RpcCommand,
    queue: &'a AgentQueueHandle,
    queue_updates: &'a QueueUpdateEmitter,
    output: &'a Output,
    pending: &'a PendingInteractions,
    session_reader: Option<&'a SessionReadHandle>,
    retry_control: &'a RetryControlHandle,
    session_name: &'a SessionNameHandle,
    bash_control: &'a BashControlHandle,
    bash_executor: &'a RpcBashExecutionHandle,
    input_sender: &'a mpsc::UnboundedSender<InputRecord>,
    pending_new_session: &'a mut Option<PendingNewSession>,
    pending_manual_compaction: &'a mut Option<PendingManualCompaction>,
    pending_session_switch: &'a mut Option<PendingSwitchSession>,
    cancellation: &'a CancellationToken,
    abort_ids: &'a mut Vec<Option<String>>,
    model_snapshot: &'a RpcModelSnapshot,
    pending_switch: &'a vanora_core::PendingSwitchHandle,
}

/// Queue a prompt typed while a turn is already running and report how the
/// queue took it.
///
/// Both prompt turns and goal continuations route user prompts here so typed
/// input is steered or followed up instead of waiting for the turn to settle.
async fn queue_streaming_prompt(
    id: Option<String>,
    message: String,
    images: Vec<serde_json::Value>,
    streaming_behavior: Option<StreamingBehavior>,
    queue: &AgentQueueHandle,
    queue_updates: &QueueUpdateEmitter,
    output: &Output,
) -> Result<()> {
    let images = match parse_image_contents(&images) {
        Ok(images) => images,
        Err(error) => return write_failure(output, id, "prompt", format!("{error:#}")),
    };
    let behavior = streaming_behavior.map(|behavior| match behavior {
        StreamingBehavior::Steer => PromptBehavior::Steer,
        StreamingBehavior::FollowUp => PromptBehavior::FollowUp,
    });
    match queue
        .prompt_with_raw_images(message, images, behavior)
        .await
    {
        Ok(disposition) => {
            queue_updates.emit_if_changed(output, false)?;
            write_response(
                output,
                RpcResponse::success(id, "prompt", Some(json!({ "disposition": disposition }))),
            )
        }
        Err(error) => write_failure(output, id, "prompt", format!("{error:#}")),
    }
}

async fn handle_running_command(params: CliHandleRunningCommandParams<'_>) -> Result<()> {
    let CliHandleRunningCommandParams {
        command,
        queue,
        queue_updates,
        output,
        pending,
        session_reader,
        retry_control,
        session_name,
        bash_control,
        bash_executor,
        input_sender,
        pending_new_session,
        pending_manual_compaction,
        pending_session_switch,
        cancellation,
        abort_ids,
        model_snapshot,
        pending_switch,
    } = params;
    match command {
        RpcCommand::ReplyInteraction {
            id,
            interaction_id,
            response,
        } => {
            let status = handle_interaction_response(interaction_id, response, pending, output)?;
            write_response(
                output,
                RpcResponse::interaction_reply(id, interaction_id, status),
            )
        }
        RpcCommand::Prompt {
            id,
            message,
            images,
            streaming_behavior,
        } => {
            queue_streaming_prompt(
                id,
                message,
                images,
                streaming_behavior,
                queue,
                queue_updates,
                output,
            )
            .await
        }
        RpcCommand::Steer {
            id,
            message,
            images,
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => return write_failure(output, id, "steer", format!("{error:#}")),
            };
            let disposition = match queue.steer_with_raw_images(message, images).await {
                Ok(disposition) => disposition,
                Err(error) => return write_failure(output, id, "steer", format!("{error:#}")),
            };
            queue_updates.emit_if_changed(output, false)?;
            write_response(
                output,
                RpcResponse::success(id, "steer", Some(json!({ "disposition": disposition }))),
            )
        }
        RpcCommand::FollowUp {
            id,
            message,
            images,
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => {
                    return write_failure(output, id, "follow_up", format!("{error:#}"));
                }
            };
            let disposition = match queue.follow_up_with_raw_images(message, images).await {
                Ok(disposition) => disposition,
                Err(error) => {
                    return write_failure(output, id, "follow_up", format!("{error:#}"));
                }
            };
            queue_updates.emit_if_changed(output, false)?;
            write_response(
                output,
                RpcResponse::success(id, "follow_up", Some(json!({ "disposition": disposition }))),
            )
        }
        RpcCommand::Abort { id } => {
            cancellation.cancel();
            close_pending_interactions(pending, output)?;
            abort_ids.push(id);
            Ok(())
        }
        RpcCommand::AbortRetry { id } => {
            retry_control.abort_retry();
            write_response(output, RpcResponse::success(id, "abort_retry", None))
        }
        RpcCommand::AbortBash { id } => {
            bash_control.abort_bash();
            write_response(output, RpcResponse::success(id, "abort_bash", None))
        }
        RpcCommand::Bash {
            id,
            command,
            exclude_from_context,
        } => {
            spawn_rpc_bash(
                bash_executor.clone(),
                input_sender.clone(),
                Arc::clone(output),
                id,
                command,
                exclude_from_context,
            );
            Ok(())
        }
        RpcCommand::SetSessionName { id, name } => match session_name.set(&name) {
            Ok(()) => {
                write_session_info_changed(output, session_name.get())?;
                write_response(output, RpcResponse::success(id, "set_session_name", None))
            }
            Err(error) => write_failure(output, id, "set_session_name", format!("{error:#}")),
        },
        RpcCommand::SetGoal { id, .. } => write_failure(
            output,
            id,
            "set_goal",
            "goal changes are unavailable while a turn is running; wait for it to finish"
                .to_owned(),
        ),
        RpcCommand::SetPlan { id, .. } => write_failure(
            output,
            id,
            "set_plan",
            "plan changes are unavailable while a turn is running; wait for it to finish"
                .to_owned(),
        ),
        RpcCommand::SetPermissionPreset { id, .. } => write_failure(
            output,
            id,
            "set_permission_preset",
            "permission changes are unavailable while a turn is running; wait for it to finish"
                .to_owned(),
        ),
        RpcCommand::SetPermissions { id, .. } => write_failure(
            output,
            id,
            "set_permissions",
            "permission changes are unavailable while a turn is running; wait for it to finish"
                .to_owned(),
        ),
        RpcCommand::ExportHtml { id, output_path } => {
            write_export_html_response(output, id, output_path.as_deref(), session_reader)
        }
        RpcCommand::ClearQueue { id } => {
            let cleared = queue.clear_queue();
            queue_updates.emit_if_changed(output, true)?;
            write_response(
                output,
                RpcResponse::success(
                    id,
                    "clear_queue",
                    Some(json!({ "steering": cleared.steering, "followUp": cleared.follow_up })),
                ),
            )
        }
        RpcCommand::SetSteeringMode { id, mode } => {
            queue.set_steering_mode(core_queue_mode(mode));
            write_response(output, RpcResponse::success(id, "set_steering_mode", None))
        }
        RpcCommand::SetFollowUpMode { id, mode } => {
            queue.set_follow_up_mode(core_queue_mode(mode));
            write_response(output, RpcResponse::success(id, "set_follow_up_mode", None))
        }
        RpcCommand::SetThinkingLevel { id, level } => {
            pending_switch.request_thinking(core_thinking_selection(level));
            write_record(
                output,
                &RpcOutputRecord::Event(thinking_level_changed_event(level)),
            )?;
            write_response(output, RpcResponse::success(id, "set_thinking_level", None))
        }
        RpcCommand::CycleThinkingLevel { id } => {
            pending_switch.request_thinking_cycle();
            write_response(
                output,
                RpcResponse::success(id, "cycle_thinking_level", None),
            )
        }
        RpcCommand::SetModel {
            id,
            provider,
            model_id,
            fast,
        } => match pending_switch.request_model_with_speed(
            &provider,
            &model_id,
            vanora_core::ModelSpeed::from_fast(fast.unwrap_or_default()),
        ) {
            Ok(mut model) => {
                model["pending"] = json!(true);
                write_response(output, RpcResponse::success(id, "set_model", Some(model)))
            }
            Err(error) => write_failure(output, id, "set_model", format!("{error:#}")),
        },
        RpcCommand::CycleModel { id, direction } => {
            pending_switch.request_model_cycle(core_cycle_direction(direction));
            write_response(
                output,
                RpcResponse::success(id, "cycle_model", Some(json!({ "pending": true }))),
            )
        }
        command @ (RpcCommand::GetAvailableModels { .. }
        | RpcCommand::GetAvailableThinkingLevels { .. }) => write_response(
            output,
            model_read_response(&command, model_snapshot).expect("matched model read command"),
        ),
        RpcCommand::SetAutoCompaction { id, enabled } => {
            pending_switch.request_auto_compaction(enabled);
            write_response(
                output,
                RpcResponse::success(id, "set_auto_compaction", None),
            )
        }
        RpcCommand::SetAutoRetry { id, enabled } => {
            pending_switch.request_auto_retry(enabled);
            write_response(output, RpcResponse::success(id, "set_auto_retry", None))
        }
        RpcCommand::Compact {
            id,
            custom_instructions,
        } => {
            if pending_new_session.is_some() {
                return write_failure(
                    output,
                    id,
                    "compact",
                    "cannot compact while a new session is pending",
                );
            }
            if pending_manual_compaction.is_some() {
                return write_failure(
                    output,
                    id,
                    "compact",
                    "a manual compaction is already pending",
                );
            }
            *pending_manual_compaction = Some(PendingManualCompaction {
                id,
                custom_instructions,
            });
            cancellation.cancel();
            close_pending_interactions(pending, output)
        }
        RpcCommand::NewSession { id, parent_session } => {
            if pending_manual_compaction.is_some() {
                return write_failure(
                    output,
                    id,
                    "new_session",
                    "cannot start a new session while a manual compaction is pending",
                );
            }
            if pending_session_switch.is_some() {
                return write_failure(
                    output,
                    id,
                    "new_session",
                    "cannot start a new session while a session switch is pending",
                );
            }
            match reserve_pending_new_session(pending_new_session, id.clone(), parent_session) {
                Ok(()) => Ok(()),
                Err(()) => write_failure(
                    output,
                    id,
                    "new_session",
                    "a new session is already pending; retry after it starts",
                ),
            }
        }
        RpcCommand::SwitchSession { id, session_path } => {
            if pending_new_session.is_some() || pending_manual_compaction.is_some() {
                return write_failure(
                    output,
                    id,
                    "switch_session",
                    "cannot switch sessions while another session change is pending",
                );
            }
            if pending_session_switch.is_some() {
                return write_failure(
                    output,
                    id,
                    "switch_session",
                    "a session switch is already pending; retry after it settles",
                );
            }
            match resolve_switch_target(&session_path) {
                Ok(target) => {
                    *pending_session_switch = Some(PendingSwitchSession { id, target });
                    cancellation.cancel();
                    close_pending_interactions(pending, output)
                }
                Err(error) => write_failure(output, id, "switch_session", format!("{error:#}")),
            }
        }
        RpcCommand::Fork { id, .. } => {
            write_failure(output, id, "fork", "fork requires an idle agent session")
        }
        RpcCommand::Clone { id } => {
            write_failure(output, id, "clone", "clone requires an idle agent session")
        }
        command @ (RpcCommand::GetState { .. }
        | RpcCommand::GetMessages { .. }
        | RpcCommand::GetForkMessages { .. }
        | RpcCommand::GetEntries { .. }
        | RpcCommand::GetTree { .. }
        | RpcCommand::GetLastAssistantText { .. }
        | RpcCommand::GetSessionStats { .. }
        | RpcCommand::GetCommands { .. }) => write_response(
            output,
            session_read_response(
                &command,
                session_reader,
                queue,
                SessionReadOptions {
                    active_model: model_snapshot.active_model(),
                    ..SessionReadOptions::default()
                },
            )
            .expect("matched session read command"),
        ),
    }
}

#[derive(Default)]
struct SessionReadOptions {
    is_compacting: bool,
    active_model: Option<serde_json::Value>,
    context_usage: Option<serde_json::Value>,
    permission_preset: Option<RpcPermissionPreset>,
    permission: Option<PermissionSettings>,
}

fn session_read_response(
    command: &RpcCommand,
    reader: Option<&SessionReadHandle>,
    queue: &AgentQueueHandle,
    options: SessionReadOptions,
) -> Option<RpcResponse> {
    let SessionReadOptions {
        is_compacting,
        active_model,
        context_usage,
        permission_preset,
        permission,
    } = options;
    let is_compacting = is_compacting || reader.is_some_and(SessionReadHandle::is_compacting);
    let (id, command_name, result) = match command {
        RpcCommand::GetCommands { id } => (
            id.clone(),
            "get_commands",
            Ok(queue.prompt_command_metadata(true)),
        ),
        RpcCommand::GetState { id } => {
            let session_file = reader
                .and_then(SessionReadHandle::session_file)
                .map(|path| path.to_string_lossy().into_owned());
            (
                id.clone(),
                "get_state",
                session_read_with_handle(reader, |reader| {
                    let snapshot = reader.load_state()?;
                    let queue = queue.snapshot();
                    let is_busy =
                        queue.running || !queue.steering.is_empty() || !queue.follow_up.is_empty();
                    let pending_message_count =
                        queue.steering.len().saturating_add(queue.follow_up.len());
                    let model = active_model.or(snapshot.model);
                    let thinking_level =
                        rpc_effective_thinking_level(snapshot.thinking_selection, model.as_ref());
                    Ok(serde_json::to_value(JsonlRpcSessionState {
                        model,
                        thinking_level,
                        is_streaming: queue.streaming,
                        is_compacting,
                        steering_mode: rpc_queue_mode(queue.steering_mode),
                        follow_up_mode: rpc_queue_mode(queue.follow_up_mode),
                        session_id: snapshot.session_id.map(|session_id| session_id.to_string()),
                        session_file,
                        session_name: snapshot.session_name.clone(),
                        auto_compaction_enabled: snapshot.auto_compaction_enabled,
                        message_count: snapshot.message_count,
                        pending_message_count,
                        is_busy,
                        auto_retry_enabled: snapshot.auto_retry_enabled,
                        goal: snapshot.goal,
                        todos: snapshot.todos,
                        permission_preset,
                        permission,
                    })?)
                }),
            )
        }
        RpcCommand::GetMessages { id, limit } => (
            id.clone(),
            "get_messages",
            session_read_with_handle(reader, |reader| {
                let (messages, older_before) = match limit {
                    Some(limit) => {
                        let limit = NonZeroUsize::new(*limit)
                            .filter(|limit| limit.get() <= MAX_SESSION_HISTORY_PAGE_ENTRIES)
                            .with_context(|| format!(
                                "get_messages limit must be between 1 and {MAX_SESSION_HISTORY_PAGE_ENTRIES}"
                            ))?;
                        let (snapshot, older_before) =
                            reader.load_recent_active(limit, TARGET_SESSION_HISTORY_PAGE_BYTES)?;
                        (snapshot.messages, older_before.map(|id| id.to_string()))
                    }
                    None => (reader.load_flat()?.messages, None),
                };
                Ok(serde_json::to_value(GetMessagesResult {
                    messages: pi_agent_messages(messages)?,
                    older_before,
                })?)
            }),
        ),
        RpcCommand::GetForkMessages { id } => (
            id.clone(),
            "get_fork_messages",
            session_read_with_handle(reader, |reader| {
                let messages = reader
                    .load_fork_messages()?
                    .into_iter()
                    .map(serde_json::from_value::<ForkMessage>)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(serde_json::to_value(GetForkMessagesResult { messages })?)
            }),
        ),
        RpcCommand::GetEntries { id, since } => (
            id.clone(),
            "get_entries",
            session_read_with_handle(reader, |reader| {
                let snapshot = reader.load_state_with_entries()?;
                let leaf_id = snapshot.active_leaf.clone();
                let entries = snapshot
                    .into_entries_since(since.as_deref())?
                    .iter()
                    .map(pi_session_entry)
                    .collect::<Vec<_>>();
                Ok(json!({
                    "entries": entries,
                    "leafId": leaf_id,
                }))
            }),
        ),
        RpcCommand::GetTree { id } => (
            id.clone(),
            "get_tree",
            session_read_value(reader, |snapshot| {
                let tree = snapshot.nested_tree(
                    SessionTreeOrder::Timestamp,
                    MAX_RPC_TREE_JSON_DEPTH,
                    pi_session_entry,
                )?;
                Ok(json!({
                    "tree": tree,
                    "leafId": snapshot.active_leaf,
                }))
            }),
        ),
        RpcCommand::GetLastAssistantText { id } => (
            id.clone(),
            "get_last_assistant_text",
            session_read_with_handle(reader, |reader| {
                Ok(serde_json::to_value(GetLastAssistantTextResult {
                    text: reader.load_last_assistant_text()?,
                })?)
            }),
        ),
        RpcCommand::GetSessionStats { id } => (
            id.clone(),
            "get_session_stats",
            session_read_with_handle(reader, |reader| {
                let mut stats = reader.load_stats()?;
                if context_usage.is_some() {
                    stats.context_usage = context_usage;
                }
                let omit_session_file = stats.session_file.is_none();
                let omit_context_usage = stats.context_usage.is_none();
                let mut data = serde_json::to_value(GetSessionStatsResult {
                    session_file: stats.session_file,
                    session_id: stats.session_id,
                    user_messages: stats.user_messages,
                    assistant_messages: stats.assistant_messages,
                    tool_calls: stats.tool_calls,
                    tool_results: stats.tool_results,
                    total_messages: stats.total_messages,
                    tokens: SessionStatsTokens {
                        input: stats.tokens.input,
                        output: stats.tokens.output,
                        cache_read: stats.tokens.cache_read,
                        cache_write: stats.tokens.cache_write,
                        total: stats.tokens.total,
                    },
                    cost: stats.cost,
                    context_usage: stats.context_usage,
                })?;
                let fields = data
                    .as_object_mut()
                    .ok_or_else(|| anyhow::anyhow!("session stats result must be a JSON object"))?;
                if omit_session_file {
                    fields.remove("sessionFile");
                }
                if omit_context_usage {
                    fields.remove("contextUsage");
                }
                Ok(data)
            }),
        ),
        _ => return None,
    };
    Some(match result {
        Ok(data) => RpcResponse::success(id, command_name, Some(data)),
        Err(error) => RpcResponse::failure(id, command_name, format!("{error:#}")),
    })
}

fn session_read_value(
    reader: Option<&SessionReadHandle>,
    build: impl FnOnce(SessionReadSnapshot) -> Result<serde_json::Value>,
) -> Result<serde_json::Value> {
    session_read_with_handle(reader, |reader| build(reader.load_flat()?))
}

/// Run a read that chooses its own projection, so state and statistics
/// queries do not decode the whole transcript.
fn session_read_with_handle(
    reader: Option<&SessionReadHandle>,
    build: impl FnOnce(&SessionReadHandle) -> Result<serde_json::Value>,
) -> Result<serde_json::Value> {
    let reader = reader.ok_or_else(|| anyhow::anyhow!("session history is unavailable"))?;
    build(reader)
}

/// Translate the Vanora entries that have a lossless Pi session-entry shape.
/// Other entries are returned in their original Vanora storage shape so their
/// kind and payload remain explicit instead of being mislabeled as Pi entries.
fn pi_session_entry(entry: &serde_json::Value) -> serde_json::Value {
    let Some(id) = entry.get("id").and_then(serde_json::Value::as_str) else {
        return entry.clone();
    };
    let Some(parent_id) = entry.get("parent_id") else {
        return entry.clone();
    };
    if !parent_id.is_null() && parent_id.as_str().is_none() {
        return entry.clone();
    }
    let Some(created_at_ms) = entry
        .get("created_at_ms")
        .and_then(serde_json::Value::as_u64)
    else {
        return entry.clone();
    };
    let Some(timestamp) = pi_iso_timestamp(created_at_ms) else {
        return entry.clone();
    };
    let Some(kind) = entry.get("kind").and_then(serde_json::Value::as_str) else {
        return entry.clone();
    };
    let Some(data) = entry.get("data") else {
        return entry.clone();
    };

    let base = || {
        json!({
            "id": id,
            "parentId": parent_id,
            "timestamp": timestamp,
        })
    };
    match kind {
        "message" => {
            let Some(message) = pi_session_message(data, created_at_ms) else {
                return entry.clone();
            };
            let mut mapped = base();
            mapped["type"] = json!("message");
            mapped["message"] = message;
            mapped
        }
        "thinking_level_change" => {
            let Some(thinking_level) = data.get("thinkingLevel").and_then(|v| v.as_str()) else {
                return entry.clone();
            };
            let mut mapped = base();
            mapped["type"] = json!("thinking_level_change");
            mapped["thinkingLevel"] = json!(thinking_level);
            mapped
        }
        "model_change" => {
            let Some(provider) = data.get("provider").and_then(|v| v.as_str()) else {
                return entry.clone();
            };
            let Some(model_id) = data.get("modelId").and_then(|v| v.as_str()) else {
                return entry.clone();
            };
            let mut mapped = base();
            mapped["type"] = json!("model_change");
            mapped["provider"] = json!(provider);
            mapped["modelId"] = json!(model_id);
            mapped
        }
        // The server adds the same Pi fields to its Vanora-shaped entries;
        // only the envelope around them differs.
        "label" | "branch_summary" | "compaction" => {
            let Some((entry_type, fields)) = SessionReadSnapshot::pi_entry_fields(entry) else {
                return entry.clone();
            };
            let mut mapped = base();
            mapped["type"] = json!(entry_type);
            for (key, value) in fields {
                mapped[key] = value;
            }
            mapped
        }
        _ => entry.clone(),
    }
}

/// Map Vanora's stored conversation envelope to Pi's AgentMessage.
///
/// Newer transcripts carry a Pi replay record for assistant and tool-result
/// messages. Older records fall back to the legacy projections so RPC clients
/// still receive a valid message shape instead of the internal envelope.
fn pi_session_message(data: &serde_json::Value, timestamp: u64) -> Option<serde_json::Value> {
    let kind = data.get("type")?.as_str()?;
    let payload = data.get("payload")?;
    match kind {
        "user" => Some(json!({
            "role": "user",
            "content": payload.as_str()?,
            "timestamp": timestamp,
        })),
        "user_at" => {
            let payload = payload.as_object()?;
            Some(json!({
                "role": "user",
                "content": payload.get("text")?.as_str()?,
                "timestamp": payload
                    .get("timestamp")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(timestamp),
            }))
        }
        "user_with_images" => {
            let payload = payload.as_object()?;
            let text = payload.get("text")?.as_str()?;
            let images = payload.get("images")?.as_array()?;
            let text_block_count = if text.is_empty() { 0 } else { 1 };
            let mut content = Vec::with_capacity(images.len() + text_block_count);
            if !text.is_empty() {
                content.push(json!({ "type": "text", "text": text }));
            }
            for image in images {
                if image.get("type").and_then(serde_json::Value::as_str) != Some("image") {
                    return None;
                }
                let mime_type = image
                    .get("mimeType")
                    .or_else(|| image.get("mime_type"))?
                    .as_str()?;
                content.push(json!({
                    "type": "image",
                    "data": image.get("data")?.as_str()?,
                    "mimeType": mime_type,
                }));
            }
            Some(json!({
                "role": "user",
                "content": content,
                "timestamp": payload
                    .get("timestamp")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(timestamp),
            }))
        }
        "assistant" => {
            if let Some(replay) = payload.get("replay") {
                return pi_message_with_role(replay, "assistant");
            }
            let mut message = json!({
                "role": "assistant",
                "content": [],
                "api": "",
                "provider": "",
                "model": "",
                "usage": pi_usage(&vanora_core::ProviderUsage::default()),
                "stopReason": "stop",
                "timestamp": payload
                    .get("timestamp")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(timestamp),
            });
            let content = message.get_mut("content")?.as_array_mut()?;
            if let Some(text) = payload.get("text").and_then(serde_json::Value::as_str)
                && !text.is_empty()
            {
                content.push(json!({"type": "text", "text": text}));
            }
            if let Some(tool_calls) = payload
                .get("tool_calls")
                .and_then(serde_json::Value::as_array)
            {
                for call in tool_calls {
                    content.push(json!({
                        "type": "toolCall",
                        "id": call.get("id")?.as_str()?,
                        "name": call.get("name")?.as_str()?,
                        "arguments": call.get("input").cloned().unwrap_or_else(|| json!({})),
                    }));
                }
            }
            if let Some(stop_reason) = payload
                .get("stop_reason")
                .and_then(serde_json::Value::as_str)
            {
                message["stopReason"] = json!(pi_stop_reason(stop_reason));
            }
            if let Some(response_id) = payload
                .get("response_id")
                .and_then(serde_json::Value::as_str)
            {
                message["responseId"] = json!(response_id);
            }
            if let Some(usage) = payload.get("usage")
                && let Ok(usage) =
                    serde_json::from_value::<vanora_core::ProviderUsage>(usage.clone())
            {
                message["usage"] = pi_usage(&usage);
            }
            Some(message)
        }
        "branch_summary" => {
            let from_id = payload.get("fromId")?.as_str()?;
            let summary = payload.get("summary")?.as_str()?;
            Some(json!({
                "role": "branchSummary",
                "summary": summary,
                "fromId": from_id,
                "timestamp": payload
                    .get("timestamp")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(timestamp),
            }))
        }
        "tool_result" => {
            if let Some(replay) = payload.get("replay") {
                return pi_message_with_role(replay, "toolResult");
            }
            Some(json!({
                "role": "toolResult",
                "toolCallId": payload.get("id")?.as_str()?,
                "toolName": payload
                    .get("tool_name")
                    .or_else(|| payload.get("toolName"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(""),
                "content": [{
                    "type": "text",
                    "text": payload.get("content")?.as_str()?,
                }],
                "isError": payload
                    .get("is_error")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                "timestamp": payload
                    .get("timestamp")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(timestamp),
            }))
        }
        _ => None,
    }
}

fn pi_stop_reason(reason: &str) -> &str {
    match reason {
        "tool_use" => "toolUse",
        "pending" | "stop" | "length" | "toolUse" | "error" | "aborted" | "deferred" => reason,
        _ => reason,
    }
}

/// Translate every internal message from `get_messages` into Pi's AgentMessage
/// wire shape. A malformed internal envelope is reported instead of leaking it.
fn pi_agent_messages(messages: Vec<serde_json::Value>) -> Result<Vec<serde_json::Value>> {
    messages
        .into_iter()
        .map(|message| {
            if message.get("role").is_some() {
                return Ok(message);
            }
            let kind = message
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            pi_session_message(&message, 0)
                .with_context(|| format!("decode persisted {kind} message for RPC output"))
        })
        .collect()
}

fn pi_message_with_role(message: &serde_json::Value, role: &str) -> Option<serde_json::Value> {
    let mut message = message.as_object()?.clone();
    message.insert("role".to_owned(), json!(role));
    Some(serde_json::Value::Object(message))
}

/// Format Unix milliseconds as JavaScript Date.toISOString() does, which is
/// Pi's SessionEntry timestamp representation. Values outside the JavaScript
/// Date range stay in the original Vanora shape.
pub(super) fn pi_iso_timestamp(timestamp_ms: u64) -> Option<String> {
    vanora_core::pi_iso_timestamp(timestamp_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_preset_rpc_values_map_to_core_presets() {
        for (rpc, core) in [
            (
                vanora_protocol::PermissionPreset::AskForApproval,
                vanora_core::permissions::PermissionPreset::AskForApproval,
            ),
            (
                vanora_protocol::PermissionPreset::ApproveForMe,
                vanora_core::permissions::PermissionPreset::ApproveForMe,
            ),
            (
                vanora_protocol::PermissionPreset::FullAccess,
                vanora_core::permissions::PermissionPreset::FullAccess,
            ),
            (
                vanora_protocol::PermissionPreset::ReadOnly,
                vanora_core::permissions::PermissionPreset::ReadOnly,
            ),
        ] {
            assert_eq!(core_permission_preset(rpc), core);
        }
    }

    #[test]
    fn preset_commands_reject_the_custom_label() {
        let error = permission_preset_from_command(vanora_protocol::PermissionPreset::Custom)
            .expect_err("custom carries no permission bundle");
        assert!(error.to_string().contains("set_permissions"), "{error}");
        assert_eq!(
            permission_preset_from_command(vanora_protocol::PermissionPreset::ReadOnly)
                .expect("a bundle preset maps"),
            vanora_core::permissions::PermissionPreset::ReadOnly
        );
    }

    #[test]
    fn get_messages_converts_every_internal_message_kind() {
        let messages = vec![
            json!({"type": "user", "payload": "plain"}),
            json!({
                "type": "user_at",
                "payload": {"text": "timestamped", "timestamp": 101},
            }),
            json!({
                "type": "user_with_images",
                "payload": {
                    "text": "look",
                    "images": [{
                        "type": "image",
                        "data": "YWJj",
                        "mime_type": "image/png",
                    }],
                    "timestamp": 102,
                },
            }),
            json!({
                "type": "assistant",
                "payload": {
                    "text": "answer",
                    "tool_calls": [],
                    "replay": {
                        "content": [{"type": "text", "text": "answer"}],
                        "api": "openai-responses",
                        "provider": "openai",
                        "model": "fixture",
                        "usage": {
                            "input": 10,
                            "output": 2,
                            "cacheRead": 0,
                            "cacheWrite": 0,
                            "totalTokens": 12,
                            "cost": {
                                "input": 0.0,
                                "output": 0.0,
                                "cacheRead": 0.0,
                                "cacheWrite": 0.0,
                                "total": 0.0,
                            },
                        },
                        "stopReason": "stop",
                        "timestamp": 103,
                    },
                },
            }),
            json!({
                "type": "tool_result",
                "payload": {
                    "id": "call-1",
                    "content": "ok",
                    "is_error": false,
                    "replay": {
                        "toolCallId": "call-1",
                        "toolName": "read",
                        "content": [{"type": "text", "text": "ok"}],
                        "isError": false,
                        "timestamp": 104,
                    },
                },
            }),
            json!({
                "type": "branch_summary",
                "payload": {
                    "fromId": "old-leaf",
                    "summary": "abandoned branch",
                    "details": {"readFiles": ["src/lib.rs"]},
                },
            }),
        ];
        let converted = pi_agent_messages(messages).unwrap();
        assert_eq!(converted.len(), 6);
        for message in &converted {
            assert!(message.get("role").is_some());
            assert!(message.get("type").is_none());
            assert!(message.get("payload").is_none());
        }
        assert_eq!(converted[0]["role"], "user");
        assert_eq!(converted[0]["content"], "plain");
        assert_eq!(converted[1]["content"], "timestamped");
        assert_eq!(converted[1]["timestamp"], 101);
        assert_eq!(converted[2]["content"][1]["mimeType"], "image/png");
        assert_eq!(converted[3]["role"], "assistant");
        assert_eq!(converted[3]["content"][0]["text"], "answer");
        assert_eq!(converted[4]["role"], "toolResult");
        assert_eq!(converted[4]["toolCallId"], "call-1");
        assert_eq!(converted[5]["role"], "branchSummary");
        assert_eq!(converted[5]["fromId"], "old-leaf");
        assert_eq!(converted[5]["summary"], "abandoned branch");
        assert_eq!(converted[5]["timestamp"], 0);
    }

    #[test]
    fn session_entries_map_pi_label_entries() {
        let id = vanora_core::EntryId::new();
        let target = vanora_core::EntryId::new();
        let entry = json!({
            "id": id.to_string(),
            "parent_id": target.to_string(),
            "created_at_ms": 0,
            "kind": "label",
            "data": {"targetId": target.to_string(), "label": "checkpoint"},
        });

        let mapped = pi_session_entry(&entry);
        assert_eq!(mapped["type"], json!("label"));
        assert_eq!(mapped["id"], json!(id.to_string()));
        assert_eq!(mapped["parentId"], json!(target.to_string()));
        assert_eq!(mapped["targetId"], json!(target.to_string()));
        assert_eq!(mapped["label"], json!("checkpoint"));
        assert_eq!(mapped["timestamp"], json!("1970-01-01T00:00:00.000Z"));
        assert!(mapped.get("kind").is_none());
        assert!(mapped.get("data").is_none());

        let cleared = json!({
            "id": id.to_string(),
            "parent_id": target.to_string(),
            "created_at_ms": 0,
            "kind": "label",
            "data": {"targetId": target.to_string()},
        });
        let mapped = pi_session_entry(&cleared);
        assert_eq!(mapped["type"], json!("label"));
        assert!(mapped.get("label").is_none());
    }

    #[test]
    fn session_entries_map_pi_branch_summary_entries() {
        let id = vanora_core::EntryId::new();
        let target = vanora_core::EntryId::new();
        let entry = json!({
            "id": id.to_string(),
            "parent_id": target.to_string(),
            "created_at_ms": 0,
            "kind": "branch_summary",
            "data": {
                "fromId": "old-leaf",
                "summary": "branch context",
                "details": {"readFiles": ["src/lib.rs"], "modifiedFiles": []},
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "cache_read_tokens": 0,
                    "cache_write_tokens": 0,
                    "total_tokens": 120,
                },
                "fromHook": true,
            },
        });

        let mapped = pi_session_entry(&entry);
        assert_eq!(mapped["type"], json!("branch_summary"));
        assert_eq!(mapped["id"], json!(id.to_string()));
        assert_eq!(mapped["parentId"], json!(target.to_string()));
        assert_eq!(mapped["fromId"], json!("old-leaf"));
        assert_eq!(mapped["summary"], json!("branch context"));
        assert_eq!(mapped["details"]["readFiles"], json!(["src/lib.rs"]));
        assert_eq!(mapped["usage"]["input"], json!(100));
        assert_eq!(mapped["usage"]["totalTokens"], json!(120));
        assert_eq!(mapped["fromHook"], json!(true));
        assert_eq!(mapped["timestamp"], json!("1970-01-01T00:00:00.000Z"));
        assert!(mapped.get("kind").is_none());
        assert!(mapped.get("data").is_none());
    }

    #[test]
    fn session_entries_map_pi_compaction_entries() {
        let id = vanora_core::EntryId::new();
        let first_kept = vanora_core::EntryId::new();
        let entry = json!({
            "id": id.to_string(),
            "parent_id": first_kept.to_string(),
            "created_at_ms": 0,
            "kind": "compaction",
            "data": {
                "summary": "compacted context",
                "firstKeptEntryId": first_kept.to_string(),
                "tokensBefore": 50_000,
                "details": {"kind": "vanora_compaction_checkpoint"},
                "fromHook": false,
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "cache_read_tokens": 0,
                    "cache_write_tokens": 0,
                    "total_tokens": 120,
                },
            },
        });

        let mapped = pi_session_entry(&entry);
        assert_eq!(mapped["type"], json!("compaction"));
        assert_eq!(mapped["id"], json!(id.to_string()));
        assert_eq!(mapped["parentId"], json!(first_kept.to_string()));
        assert_eq!(mapped["summary"], json!("compacted context"));
        assert_eq!(mapped["firstKeptEntryId"], json!(first_kept.to_string()));
        assert_eq!(mapped["tokensBefore"], json!(50_000));
        assert_eq!(
            mapped["details"]["kind"],
            json!("vanora_compaction_checkpoint")
        );
        assert_eq!(mapped["usage"]["input"], json!(100));
        assert_eq!(mapped["usage"]["totalTokens"], json!(120));
        assert_eq!(mapped["fromHook"], json!(false));
        assert_eq!(mapped["timestamp"], json!("1970-01-01T00:00:00.000Z"));
        assert!(mapped.get("kind").is_none());
        assert!(mapped.get("data").is_none());

        let without_boundary = json!({
            "id": id.to_string(),
            "parent_id": null,
            "created_at_ms": 0,
            "kind": "compaction",
            "data": {"summary": "", "tokensBefore": 7, "fromHook": false},
        });
        let mapped = pi_session_entry(&without_boundary);
        assert_eq!(mapped["type"], json!("compaction"));
        assert_eq!(mapped["firstKeptEntryId"], json!(id.to_string()));
    }

    #[test]
    fn compact_result_usage_uses_pi_token_names() {
        let value = compact_result_value(ManualCompactionResult {
            summary: Some("summary".to_owned()),
            tokens_before: 100,
            estimated_tokens_after: 20,
            first_kept_entry_id: None,
            retained_messages: 1,
            usage: Some(vanora_core::ProviderUsage {
                input_tokens: 100,
                output_tokens: 5,
                cache_read_tokens: 3,
                cache_write_tokens: 2,
                total_tokens: 110,
                ..vanora_core::ProviderUsage::default()
            }),
        })
        .unwrap();
        assert_eq!(value["usage"]["input"], 100);
        assert_eq!(value["usage"]["output"], 5);
        assert_eq!(value["usage"]["cacheRead"], 3);
        assert_eq!(value["usage"]["cacheWrite"], 2);
        assert_eq!(value["usage"]["totalTokens"], 110);
        assert!(value["usage"].get("inputTokens").is_none());
    }

    #[test]
    fn unknown_commands_keep_their_request_id_and_name() {
        let line = br#"{"type": "set_theme", "id": "req-1"}"#;
        assert!(parse_input_record(line).is_err());
        assert_eq!(
            unknown_command_record(line),
            Some((Some("req-1".to_owned()), "set_theme".to_owned()))
        );
        assert!(!is_known_input_record_type("set_theme"));
        assert!(is_known_input_record_type("switch_session"));
        assert!(is_known_input_record_type("get_state"));
        assert_eq!(
            unknown_command_record(br#"{"type": "switch_session", "id": "req-2"}"#),
            None,
            "a known command that fails to decode keeps the parse error"
        );
        assert_eq!(unknown_command_record(b"not json"), None);
    }

    #[test]
    fn switch_session_requires_a_camel_case_path() {
        let record = parse_input_record(
            br#"{"type": "switch_session", "id": "req-1", "sessionPath": "s.jsonl"}"#,
        )
        .unwrap();
        let RpcInputRecord::Command(RpcCommand::SwitchSession { id, session_path }) = record else {
            panic!("expected switch_session command");
        };
        assert_eq!(id.as_deref(), Some("req-1"));
        assert_eq!(session_path, "s.jsonl");

        assert!(
            parse_input_record(br#"{"type": "switch_session", "session_path": "s.jsonl"}"#)
                .is_err()
        );
    }

    #[test]
    fn unspecified_thinking_uses_the_model_effective_level() {
        assert_eq!(
            rpc_effective_thinking_level(
                ThinkingSelection::Unspecified,
                Some(&json!({"reasoning": false}))
            ),
            RpcThinkingLevel::Off
        );
        assert_eq!(
            rpc_effective_thinking_level(
                ThinkingSelection::Unspecified,
                Some(&json!({"reasoning": true}))
            ),
            RpcThinkingLevel::Medium
        );
    }

    #[test]
    fn a_second_pending_new_session_is_rejected_without_losing_the_first() {
        let mut pending = None;
        reserve_pending_new_session(&mut pending, Some("first".to_owned()), None).unwrap();
        assert!(
            reserve_pending_new_session(&mut pending, Some("second".to_owned()), None).is_err()
        );
        assert_eq!(
            pending.as_ref().and_then(|pending| pending.id.as_deref()),
            Some("first")
        );
    }

    #[test]
    fn deferred_thinking_switch_emits_a_state_change_event() {
        assert_eq!(
            thinking_level_changed_event(RpcThinkingLevel::High),
            json!({"type": "thinking_level_changed", "level": "high"})
        );
    }

    #[tokio::test]
    async fn wrong_kind_leaves_stdio_interaction_pending() {
        let (client, mut receiver) = vanora_core::InteractionClient::channel();
        let waiting = tokio::spawn(async move {
            client
                .request(CoreInteractionKind::Question {
                    question: "Continue?".to_owned(),
                    choices: vec!["yes".to_owned()],
                })
                .await
        });
        let InteractionEvent::Request(request) = receiver.recv().await.unwrap() else {
            panic!("expected an interaction request");
        };
        let id = request.id();
        let pending = Arc::new(Mutex::new(PendingInteractionState::default()));
        lock(&pending).requests.insert(id, request);
        let output = Arc::new(Mutex::new(io::stdout()));

        assert_eq!(
            handle_interaction_response(
                id,
                InteractionResponse::Permission(vanora_protocol::PermissionDecision::Deny),
                &pending,
                &output,
            )
            .unwrap(),
            InteractionReplyStatus::WrongKind
        );

        let request = lock(&pending).requests.remove(&id).unwrap();
        let answer = CoreInteractionResponse::Answer("yes".to_owned());
        request.respond(answer.clone()).unwrap();
        assert_eq!(waiting.await.unwrap().unwrap(), answer);
        assert_eq!(
            handle_interaction_response(
                id,
                InteractionResponse::Answer("yes".to_owned()),
                &pending,
                &output,
            )
            .unwrap(),
            InteractionReplyStatus::NotPending
        );
    }
}
