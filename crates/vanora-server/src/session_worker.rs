//! The per-session command loop that owns one `AgentSession`.

use anyhow::Result;
use serde::Serialize;
use serde_json::json;
use std::{
    collections::{VecDeque, hash_map::Entry},
    num::NonZeroUsize,
    sync::Arc,
};
use tokio::{sync::Semaphore, sync::mpsc, sync::oneshot, sync::watch};
use uuid::Uuid;
use vanora_core::session_rpc::{
    SessionHistoryFormat, is_session_runtime_request, model_scope_changed_event,
    model_scope_read_response, public_model_info, reload_workspace_response,
    replace_session_model_scope, session_history_response, session_runtime_response,
    session_tree_change_event, session_tree_mutation_response,
};
use vanora_core::{
    AgentEvent, AgentQueueHandle, AgentQueueSnapshot, AgentQueueStatus, AgentSession,
    BashControlHandle, CancellationToken, InteractionClient, InteractionEvent,
    InteractionIdAllocator, InteractionReceiver, InteractionRequest, ManualCompactionResult,
    ModelCycleDirection, PromptBehavior, QueueMode, RawImageContent, RetryControlHandle,
    SessionNameHandle, SessionReadHandle, SessionReadSnapshot, ThinkingLevel, ThinkingSelection,
    parse_image_contents, pi_events::PiJsonEventMapper,
};
use vanora_protocol::{
    CompactResult, GetEntriesResult, InteractionKind, InteractionReplyStatus,
    InteractionRequestMessage, InteractionRequestType, InteractionResolvedMessage,
    InteractionResolvedType, InteractionResponse, MessageAuthor, MessageIntent, PROTOCOL_VERSION,
    RpcCommand, RpcCycleDirection, RpcInputRecord, RpcOutputRecord, RpcQueueMode, RpcResponse,
    RpcSessionState, RpcThinkingLevel, SessionBashSummary, SessionRecentHistory, SessionRunOutcome,
    SessionRunSummary, SessionSettingChange, SessionSnapshotResponse, StreamingBehavior,
};

use crate::compaction_activity::CompactionEvents;
use crate::sessions::{
    AbortResponses, ActivityUpdate, HostCoordinationTicket, PendingInteraction,
    PendingInteractionRouter, PendingInteractions, SESSION_WORKER_IDLE_CHECK, SessionEventHub,
    SessionWorkerRetirement, WorkerRequest, WorkerRequestAuth, WorkerRpcRequest,
};
use crate::sync::{mutex_lock, read_lock};

use crate::active_bash;
use crate::session_history;

use anyhow::Context;

const RPC_ACTIVITY_ID_BYTES: usize = 1024;
const BASH_ACTIVITY_ERROR_BYTES: usize = 8 * 1024;
const MAX_DEFERRED_RUNTIME_REQUESTS: usize = 32;

#[derive(Default)]
struct RpcModelSnapshot {
    models: Option<std::result::Result<Vec<serde_json::Value>, String>>,
    thinking_levels: Option<std::result::Result<Vec<String>, String>>,
    scoped_models: Vec<vanora_protocol::RpcScopedModel>,
    model_scope_defaults: Option<Arc<vanora_core::ScopedModelDefaults>>,
}

impl RpcModelSnapshot {
    async fn refresh(&mut self, agent: &AgentSession) {
        self.models = Some(
            agent
                .available_models()
                .await
                .map(|models| models.into_iter().map(public_model_info).collect())
                .map_err(|error| format!("{error:#}")),
        );
        self.scoped_models = agent.scoped_models().iter().map(Into::into).collect();
        self.refresh_thinking_levels(agent);
    }

    fn refresh_thinking_levels(&mut self, agent: &AgentSession) {
        self.thinking_levels = Some(
            agent
                .available_thinking_levels()
                .map_err(|error| format!("{error:#}")),
        );
    }
}

pub(crate) fn emit<T: Serialize>(events: &SessionEventHub, value: T) -> Result<()> {
    let value = serde_json::to_value(value).context("serialize server event")?;
    events.publish(RpcOutputRecord::Event(value))
}

fn emit_session_info_changed(events: &SessionEventHub, name: Option<String>) {
    let _ = emit(events, AgentEvent::SessionInfoChanged { name });
}

fn emit_goal_todo_state_changed(
    events: &SessionEventHub,
    goal: &vanora_core::GoalState,
    todos: &vanora_core::TodoState,
) {
    let _ = emit(
        events,
        AgentEvent::GoalTodoStateChanged {
            goal: goal.clone(),
            todos: todos.clone(),
        },
    );
}

fn emit_session_thinking_level_changed(events: &SessionEventHub, level: &str) {
    let _ = events.publish(RpcOutputRecord::Event(json!({
        "type": "session_thinking_level_changed",
        "level": level,
    })));
}

fn set_session_steering_mode(
    queue: &AgentQueueHandle,
    events: &SessionEventHub,
    mode: RpcQueueMode,
) {
    let core_mode = core_queue_mode(mode);
    if queue.status().steering_mode != core_mode {
        queue.set_steering_mode(core_mode);
        events.publish_setting(SessionSettingChange::SteeringMode(mode));
    }
}

fn set_session_follow_up_mode(
    queue: &AgentQueueHandle,
    events: &SessionEventHub,
    mode: RpcQueueMode,
) {
    let core_mode = core_queue_mode(mode);
    if queue.status().follow_up_mode != core_mode {
        queue.set_follow_up_mode(core_mode);
        events.publish_setting(SessionSettingChange::FollowUpMode(mode));
    }
}

fn add_run_metadata(value: &mut serde_json::Value, prompt_id: Option<&str>, run_id: &str) {
    if let Some(object) = value.as_object_mut() {
        object.insert("promptId".to_owned(), json!(prompt_id));
        object.insert("runId".to_owned(), json!(run_id));
    }
}

fn applied_switch_records(event: &AgentEvent) -> Option<Vec<serde_json::Value>> {
    let records = match event {
        AgentEvent::SessionModelChanged { model } => vec![json!({
            "type": "session_model_changed",
            "model": public_model_info(model.clone()),
        })],
        AgentEvent::SessionThinkingLevelChanged { level } => vec![json!({
            "type": "session_thinking_level_changed",
            "level": level,
        })],
        AgentEvent::SessionSettingsChanged {
            auto_compaction_enabled,
            auto_retry_enabled,
        } => {
            let mut records = Vec::new();
            if let Some(enabled) = auto_compaction_enabled {
                records.push(json!({
                    "type": "session_settings_changed",
                    "setting": "autoCompactionEnabled",
                    "value": enabled,
                }));
            }
            if let Some(enabled) = auto_retry_enabled {
                records.push(json!({
                    "type": "session_settings_changed",
                    "setting": "autoRetryEnabled",
                    "value": enabled,
                }));
            }
            records
        }
        _ => return None,
    };
    Some(records)
}

fn emit_applied_switch_event(
    events: &SessionEventHub,
    prompt_id: Option<&str>,
    run_id: &str,
    event: &AgentEvent,
) -> Result<bool> {
    let Some(records) = applied_switch_records(event) else {
        return Ok(false);
    };
    for mut value in records {
        add_run_metadata(&mut value, prompt_id, run_id);
        events.publish_with_activity(RpcOutputRecord::Event(value), ActivityUpdate::Unchanged)?;
    }
    Ok(true)
}

fn emit_prompt_event(
    events: &SessionEventHub,
    prompt_id: Option<&str>,
    run_id: &str,
    compaction: &mut CompactionEvents,
    mapper: &mut PiJsonEventMapper,
    event: AgentEvent,
) -> Result<()> {
    if emit_applied_switch_event(events, prompt_id, run_id, &event)? {
        return Ok(());
    }
    let records = mapper.map(event.clone())?;
    for mut value in records {
        add_run_metadata(&mut value, prompt_id, run_id);
        let update = compaction
            .observe(&event, &mut value, Some(run_id), None)
            .map_or(
                ActivityUpdate::PromptEvent(&event),
                ActivityUpdate::Compaction,
            );
        events.publish_with_activity(RpcOutputRecord::Event(value), update)?;
    }
    Ok(())
}

fn emit_compaction_event(
    events: &SessionEventHub,
    command_id: Option<&str>,
    compaction: &mut CompactionEvents,
    mapper: &mut PiJsonEventMapper,
    event: AgentEvent,
) -> Result<()> {
    let records = mapper.map(event.clone())?;
    for mut value in records {
        let update = compaction
            .observe(&event, &mut value, None, command_id)
            .map_or(ActivityUpdate::Unchanged, ActivityUpdate::Compaction);
        events.publish_with_activity(RpcOutputRecord::Event(value), update)?;
    }
    Ok(())
}

fn model_read_response(command: &RpcCommand, snapshot: &RpcModelSnapshot) -> Option<RpcResponse> {
    match command {
        RpcCommand::GetScopedModels { id } => Some(model_scope_read_response(
            id.clone(),
            &snapshot.scoped_models,
            snapshot.models.as_ref(),
        )),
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

fn model_selection_changed(previous: &serde_json::Value, current: &serde_json::Value) -> bool {
    ["provider", "id", "api", "modelSpeed"]
        .into_iter()
        .any(|field| previous.get(field) != current.get(field))
}

fn emit_interaction(
    events: &SessionEventHub,
    pending: &PendingInteractions,
    request: InteractionRequest,
) {
    let id = request.id();
    let kind = request.kind().clone();
    let mut pending = mutex_lock(pending);
    if pending.closed || !request.is_pending() {
        return;
    }
    let record = InteractionRequestMessage {
        message_type: InteractionRequestType::Request,
        id,
        kind,
        deferred: request.is_deferred(),
    };
    pending.requests.insert(
        id,
        PendingInteraction {
            request,
            record: record.clone(),
        },
    );
    let _ = events.publish(RpcOutputRecord::InteractionRequest(record));
}

fn resolve_interaction(
    interaction_id: u64,
    response: InteractionResponse,
    auth: &WorkerRequestAuth,
    multi_user_privacy: bool,
    pending: &PendingInteractions,
    events: &SessionEventHub,
) -> std::result::Result<InteractionReplyStatus, String> {
    let mut pending = mutex_lock(pending);
    let Entry::Occupied(entry) = pending.requests.entry(interaction_id) else {
        return Ok(InteractionReplyStatus::NotPending);
    };
    match entry.get().request.kind() {
        InteractionKind::Permission {
            owner_only: true, ..
        } if !auth.is_owner => {
            return Err(
                "permission denied: only the Host Owner may approve high-risk actions in a multi-user session"
                    .to_owned(),
            );
        }
        InteractionKind::PlanApproval { .. } if multi_user_privacy && !auth.is_owner => {
            return Err(
                "permission denied: only the Host Owner may approve plans in a multi-user session"
                    .to_owned(),
            );
        }
        InteractionKind::Question {
            target: Some(target),
            ..
        } if !target.is_any()
            && !auth.is_owner
            && auth.author.as_ref().map(|a| a.id.as_str())
                != Some(target.participant_id.as_str()) =>
        {
            return Err(format!(
                "permission denied: this question is addressed to {}",
                target.participant_name
            ));
        }
        _ => {}
    }
    if entry.get().request.validate_response(&response).is_err() {
        return Ok(InteractionReplyStatus::WrongKind);
    }
    let status = if entry
        .remove()
        .request
        .respond_authored(response, auth.author.clone())
        .is_ok()
    {
        InteractionReplyStatus::Accepted
    } else {
        InteractionReplyStatus::NotPending
    };
    let _ = events.publish(RpcOutputRecord::InteractionResolved(
        InteractionResolvedMessage {
            message_type: InteractionResolvedType::Resolved,
            id: interaction_id,
        },
    ));
    Ok(status)
}

fn interaction_reply_response(
    id: Option<String>,
    interaction_id: u64,
    result: std::result::Result<InteractionReplyStatus, String>,
) -> RpcResponse {
    match result {
        Ok(status) => RpcResponse::interaction_reply(id, interaction_id, status),
        Err(error) => RpcResponse::failure(id, "reply_interaction", error),
    }
}

pub(crate) fn is_host_coordination_reply(record: &RpcInputRecord) -> bool {
    let response = match record {
        RpcInputRecord::Command(RpcCommand::ReplyInteraction { response, .. }) => response,
        RpcInputRecord::InteractionResponse(message) => &message.response,
        _ => return false,
    };
    matches!(response, InteractionResponse::HostCoordination(_))
}

fn handle_host_coordination_reply(
    request: WorkerRpcRequest,
    pending: &PendingInteractions,
    events: &SessionEventHub,
) -> Option<WorkerRpcRequest> {
    if !is_host_coordination_reply(&request.record) {
        return Some(request);
    }
    let auth = request.auth.clone();
    // The websocket may have queued this response before a reconnect took
    // ownership. Keep the owner locked through resolution to order handoff
    // against acceptance by the waiting tool.
    let answer = request.host_coordination.as_ref().and_then(|ticket| {
        ticket.while_active(|| match request.record {
            RpcInputRecord::InteractionResponse(message) => {
                let _ = resolve_interaction(
                    message.id,
                    message.response,
                    &auth,
                    false,
                    pending,
                    events,
                );
                None
            }
            RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                id,
                interaction_id,
                response,
            }) => Some(RpcOutputRecord::Response(interaction_reply_response(
                id,
                interaction_id,
                resolve_interaction(interaction_id, response, &auth, false, pending, events),
            ))),
            _ => unreachable!("matched a Host coordination response"),
        })
    });
    let _ = request
        .response
        .send(answer.ok_or_else(|| "This connection does not coordinate Host tasks".to_owned()));
    None
}

async fn forward_interactions(
    mut receiver: InteractionReceiver,
    events: SessionEventHub,
    pending: PendingInteractions,
) {
    while let Some(event) = receiver.recv().await {
        match event {
            InteractionEvent::Request(request) => emit_interaction(&events, &pending, request),
            InteractionEvent::Withdrawn(id) => withdraw_interaction(&events, &pending, id),
        }
    }
}

/// Drop a pending request the agent no longer waits for and tell remote
/// clients to remove its prompt.
fn withdraw_interaction(events: &SessionEventHub, pending: &PendingInteractions, id: u64) {
    let mut pending = mutex_lock(pending);
    if pending.requests.remove(&id).is_none() {
        return;
    }
    let _ = events.publish(RpcOutputRecord::InteractionResolved(
        InteractionResolvedMessage {
            message_type: InteractionResolvedType::Resolved,
            id,
        },
    ));
}

fn close_pending_interactions(
    pending: &PendingInteractions,
    events: &SessionEventHub,
    session_closing: bool,
) {
    let mut pending = mutex_lock(pending);
    pending.closed = session_closing;
    pending.requests.retain(|id, entry| {
        if !session_closing
            && (entry.request.is_deferred() || entry.request.is_background())
            && entry.request.is_pending()
        {
            return true;
        }
        let id = *id;
        let _ = events.publish(RpcOutputRecord::InteractionResolved(
            InteractionResolvedMessage {
                message_type: InteractionResolvedType::Resolved,
                id,
            },
        ));
        false
    });
}

pub(crate) async fn wait_for_worker_shutdown(shutdown: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

fn reject_worker_request(request: WorkerRequest, reason: &str) {
    let request = match request {
        WorkerRequest::Rpc(request) => request,
        WorkerRequest::Snapshot { reply, .. } => {
            let _ = reply.send(Err(anyhow::Error::msg(reason.to_owned())));
            return;
        }
    };
    match request.record {
        RpcInputRecord::InteractionResponse(_) => {
            let _ = request.response.send(Ok(None));
        }
        RpcInputRecord::Command(command) => send_failure(
            request.response,
            command.id().map(str::to_owned),
            command.command_name(),
            reason,
        ),
    }
}

/// Steer or stop a subagent run at once from the run registry. Every state of
/// the worker answers these instead of queueing them behind the turn, since a
/// run is usually steered or stopped while the turn that started it goes on.
fn answer_subagent_control(
    request: WorkerRpcRequest,
    control: &vanora_core::SubagentControl,
) -> Option<WorkerRpcRequest> {
    let RpcInputRecord::Command(command) = &request.record else {
        return Some(request);
    };
    if !vanora_core::session_rpc::is_subagent_control_request(command) {
        return Some(request);
    }
    let response = vanora_core::session_rpc::subagent_control_response(command, control)
        .expect("matched subagent control request");
    send_response(request.response, response);
    None
}

// Local TUI settings wait for the current turn to release the session. Keep
// the same ordering for remote views and cross-session messages.
fn defer_runtime_request(
    request: WorkerRpcRequest,
    deferred: &mut VecDeque<WorkerRpcRequest>,
) -> Option<WorkerRpcRequest> {
    if !matches!(&request.record, RpcInputRecord::Command(command) if is_session_runtime_request(command) || matches!(command, RpcCommand::SetScopedModels { .. }))
    {
        return Some(request);
    }
    deferred.retain(|pending| !pending.response.is_closed());
    if deferred.len() == MAX_DEFERRED_RUNTIME_REQUESTS {
        reject_worker_request(
            WorkerRequest::Rpc(request),
            "too many queued session requests",
        );
    } else if !request.response.is_closed() {
        deferred.push_back(request);
    }
    None
}

pub(crate) struct SessionWorkerOptions {
    pub(crate) operation_gate: Arc<Semaphore>,
    pub(crate) retirement: Option<SessionWorkerRetirement>,
    pub(crate) model_scope_defaults: Option<Arc<vanora_core::ScopedModelDefaults>>,
    pub(crate) host_coordination: Arc<std::sync::atomic::AtomicBool>,
}

pub(crate) async fn run_worker(
    mut agent: AgentSession,
    mut commands: mpsc::Receiver<WorkerRequest>,
    events: SessionEventHub,
    pending: PendingInteractionRouter,
    mut shutdown: watch::Receiver<bool>,
    options: SessionWorkerOptions,
) {
    let SessionWorkerOptions {
        operation_gate,
        retirement,
        model_scope_defaults,
        host_coordination,
    } = options;
    let mut model_snapshot = RpcModelSnapshot {
        model_scope_defaults,
        ..Default::default()
    };
    model_snapshot.refresh(&agent).await;
    let queue = agent.queue_handle();
    let initial_queue = queue.status();
    let retry_control = agent.retry_control_handle();
    let bash_control = agent.bash_control_handle();
    let session_name = agent.session_name_control_handle();
    let session_reader = agent.session_read_handle();
    let subagent_control = agent.subagent_control();
    if !agent.is_host_task() {
        queue.enable_background_input();
    }
    let pending = Arc::clone(&read_lock(&pending));
    let (interaction_client, interaction_receiver) = InteractionClient::channel_with_allocator(
        InteractionIdAllocator::for_remote(Uuid::new_v4().as_u128() as u64),
    );
    let coordinated_interaction = interaction_client
        .clone()
        .with_host_coordination(host_coordination);
    agent.set_interaction_client(interaction_client.clone());
    let interaction_task = tokio::spawn(forward_interactions(
        interaction_receiver,
        events.clone(),
        Arc::clone(&pending),
    ));
    let mut deferred_runtime = VecDeque::<WorkerRpcRequest>::new();
    'worker: loop {
        let run = 'next_run: {
            let request = tokio::select! {
                biased;
                _ = wait_for_worker_shutdown(&mut shutdown) => {
                    queue.clear_queue();
                    queue.abort();
                    bash_control.abort_bash();
                    commands.close();
                    for request in deferred_runtime.drain(..) {
                        reject_worker_request(WorkerRequest::Rpc(request), "server is shutting down");
                    }
                    while let Some(request) = commands.recv().await {
                        reject_worker_request(request, "server is shutting down");
                    }
                    break 'worker;
                }
                request = async { deferred_runtime.pop_front() }, if !deferred_runtime.is_empty() => {
                    let Some(request) = request.filter(|request| !request.response.is_closed()) else {
                        continue 'worker;
                    };
                    WorkerRequest::Rpc(request)
                }
                text = queue.next_background_input() => break 'next_run RunInput::Background(text),
                request = commands.recv() => {
                    let Some(request) = request else {
                        queue.clear_queue();
                        queue.abort();
                        bash_control.abort_bash();
                        break 'worker;
                    };
                    request
                }
                _ = tokio::time::sleep(SESSION_WORKER_IDLE_CHECK), if retirement.is_some() => {
                    let retirement = retirement.as_ref().expect("idle reclamation is enabled");
                    let status = queue.status();
                    let can_restore = !session_is_busy(status, events.is_bash_running(), events.is_compacting())
                        && session_reader
                            .as_ref()
                            .and_then(SessionReadHandle::session_file)
                            .is_some()
                        && status.steering_mode == initial_queue.steering_mode
                        && status.follow_up_mode == initial_queue.follow_up_mode
                        && !agent.has_nonpersistent_runtime_state()
                        && mutex_lock(&pending).requests.is_empty();
                    if let Some(_attach) = retirement.begin(&mut commands, can_restore) {
                        // The command loop is between requests. Dispose of the
                        // old agent before allowing another attachment to open it.
                        agent.shutdown_plugins().await;
                        drop(agent);
                        interaction_task.abort();
                        let _ = interaction_task.await;
                        retirement.finish();
                        return;
                    }
                    continue 'worker;
                }
            };
            let Some(request) = request
                .handle_snapshot(session_reader.as_ref(), &queue, &events)
                .and_then(|request| handle_host_coordination_reply(request, &pending, &events))
                .and_then(|request| answer_subagent_control(request, &subagent_control))
            else {
                continue 'worker;
            };
            let multi_user_privacy = agent.multi_user_context().is_privacy_enforced();
            let caller_auth = request.auth;
            match request.record {
                RpcInputRecord::InteractionResponse(message) => {
                    let _ = resolve_interaction(
                        message.id,
                        message.response,
                        &caller_auth,
                        multi_user_privacy,
                        &pending,
                        &events,
                    );
                    let _ = request.response.send(Ok(None));
                    continue 'worker;
                }
                RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                    id,
                    interaction_id,
                    response,
                }) => {
                    let result = resolve_interaction(
                        interaction_id,
                        response,
                        &caller_auth,
                        multi_user_privacy,
                        &pending,
                        &events,
                    );
                    send_response(
                        request.response,
                        interaction_reply_response(id, interaction_id, result),
                    );
                    continue 'worker;
                }
                RpcInputRecord::Command(RpcCommand::Bash {
                    id,
                    command,
                    exclude_from_context,
                }) => {
                    run_bash(RunBashParams {
                        agent: &mut agent,
                        id,
                        command,
                        exclude_from_context,
                        response: request.response,
                        commands: &mut commands,
                        deferred_runtime: &mut deferred_runtime,
                        pending: &pending,
                        events: &events,
                        session_reader: session_reader.as_ref(),
                        queue: &queue,
                        bash_control: &bash_control,
                        session_name: &session_name,
                        shutdown: &mut shutdown,
                        operation_gate: &operation_gate,
                        model_snapshot: &model_snapshot,
                    })
                    .await;
                    continue 'worker;
                }
                RpcInputRecord::Command(RpcCommand::Prompt {
                    id,
                    message,
                    images,
                    intent,
                    ..
                }) => {
                    let images = match parse_image_contents(&images) {
                        Ok(images) => images,
                        Err(error) => {
                            send_failure(request.response, id, "prompt", format!("{error:#}"));
                            continue 'worker;
                        }
                    };
                    RunInput::Prompt {
                        message,
                        images,
                        author: caller_auth.author,
                        intent,
                        id,
                        response: request.response,
                        coordinate_hosts: request
                            .host_coordination
                            .as_ref()
                            .is_some_and(HostCoordinationTicket::is_active),
                        desktop_connection: request.desktop_connection,
                    }
                }
                RpcInputRecord::Command(RpcCommand::Compact {
                    id,
                    custom_instructions,
                }) => {
                    run_compact(RunCompactParams {
                        agent: &mut agent,
                        queue: &queue,
                        id,
                        custom_instructions,
                        response: request.response,
                        commands: &mut commands,
                        deferred_runtime: &mut deferred_runtime,
                        pending: &pending,
                        events: &events,
                        session_reader: session_reader.as_ref(),
                        session_name: &session_name,
                        shutdown: &mut shutdown,
                        operation_gate: &operation_gate,
                        model_snapshot: &model_snapshot,
                    })
                    .await;
                    continue 'worker;
                }
                RpcInputRecord::Command(command) => {
                    let operation_guard = operation_gate
                        .acquire()
                        .await
                        .expect("operation gate is never closed");
                    let starts_goal = matches!(&command, RpcCommand::SetGoal { input, .. }
                    if vanora_core::goal_action_starts_run(input));
                    let response = handle_idle_command(
                        command,
                        caller_auth.author,
                        &mut agent,
                        &queue,
                        session_reader.as_ref(),
                        &events,
                        &mut model_snapshot,
                    )
                    .await;
                    sync_agent_state(&agent, &events);
                    let goal_applied = matches!(&response, Ok(Some(RpcOutputRecord::Response(reply))) if reply.success);
                    let tree_event = match &response {
                        Ok(Some(RpcOutputRecord::Response(reply))) => {
                            session_tree_change_event(reply)
                        }
                        _ => None,
                    };
                    events.publish_queue_state(queue.status());
                    let _ = request.response.send(response);
                    if let Some(event) = tree_event {
                        close_pending_interactions(&pending, &events, false);
                        let _ = events.publish(RpcOutputRecord::Event(event));
                    }
                    drop(operation_guard);
                    if !starts_goal
                        || !goal_applied
                        || agent.goal_state().active().is_none()
                        || agent.plan_state().is_active()
                    {
                        continue 'worker;
                    }
                    RunInput::GoalContinuation {
                        coordinate_hosts: request
                            .host_coordination
                            .as_ref()
                            .is_some_and(HostCoordinationTicket::is_active),
                        desktop_connection: request.desktop_connection,
                    }
                }
            }
        };
        let interactive_client = if matches!(
            &run,
            RunInput::Prompt {
                coordinate_hosts: true,
                ..
            } | RunInput::GoalContinuation {
                coordinate_hosts: true,
                ..
            }
        ) {
            &coordinated_interaction
        } else {
            &interaction_client
        };
        agent.set_interaction_client(interactive_client.clone());
        let desktop_connection = match &run {
            RunInput::Prompt {
                desktop_connection, ..
            }
            | RunInput::GoalContinuation {
                desktop_connection, ..
            } => desktop_connection.clone(),
            RunInput::Background(_) => None,
        };
        let desktop_control = agent.computer_use_control();
        // Keep the session future off the worker stack when wrapping it for disconnects.
        let run = Box::pin(run_session(RunSessionParams {
            agent: &mut agent,
            queue: &queue,
            run,
            commands: &mut commands,
            deferred_runtime: &mut deferred_runtime,
            events: &events,
            pending: &pending,
            session_reader: session_reader.as_ref(),
            retry_control: &retry_control,
            session_name: &session_name,
            shutdown: &mut shutdown,
            operation_gate: &operation_gate,
            model_snapshot: &model_snapshot,
        }));
        let pending_compaction = match desktop_connection {
            Some(connection) => {
                desktop_control
                    .with_remote_connection(connection, run)
                    .await
            }
            None => run.await,
        };
        model_snapshot.refresh_thinking_levels(&agent);
        if let Some(compaction) = pending_compaction {
            if *shutdown.borrow() {
                send_failure(
                    compaction.response,
                    compaction.id,
                    "compact",
                    "server is shutting down",
                );
            } else {
                run_compact(RunCompactParams {
                    agent: &mut agent,
                    queue: &queue,
                    id: compaction.id,
                    custom_instructions: compaction.custom_instructions,
                    response: compaction.response,
                    commands: &mut commands,
                    deferred_runtime: &mut deferred_runtime,
                    pending: &pending,
                    events: &events,
                    session_reader: session_reader.as_ref(),
                    session_name: &session_name,
                    shutdown: &mut shutdown,
                    operation_gate: &operation_gate,
                    model_snapshot: &model_snapshot,
                })
                .await;
            }
        }
    }
    queue.abort();
    queue.wait_for_idle().await;
    close_pending_interactions(&pending, &events, true);
    agent.clear_interaction_client();
    agent.shutdown_plugins().await;
    interaction_task.abort();
    // The forwarder holds the event hub and its database lock until it exits.
    let _ = interaction_task.await;
}

struct RunBashParams<'a> {
    agent: &'a mut AgentSession,
    id: Option<String>,
    command: String,
    exclude_from_context: bool,
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    commands: &'a mut mpsc::Receiver<WorkerRequest>,
    deferred_runtime: &'a mut VecDeque<WorkerRpcRequest>,
    pending: &'a PendingInteractions,
    events: &'a SessionEventHub,
    session_reader: Option<&'a SessionReadHandle>,
    queue: &'a AgentQueueHandle,
    bash_control: &'a BashControlHandle,
    session_name: &'a SessionNameHandle,
    shutdown: &'a mut watch::Receiver<bool>,
    operation_gate: &'a Arc<Semaphore>,
    model_snapshot: &'a RpcModelSnapshot,
}

async fn run_bash(params: RunBashParams<'_>) {
    let RunBashParams {
        agent,
        id,
        command,
        exclude_from_context,
        response,
        commands,
        deferred_runtime,
        pending,
        events,
        session_reader,
        queue,
        bash_control,
        session_name,
        shutdown,
        operation_gate,
        model_snapshot,
    } = params;
    let subagent_control = agent.subagent_control();
    let multi_user = agent.multi_user_context();
    let _operation_guard = operation_gate
        .acquire()
        .await
        .expect("operation gate is never closed");
    let execution_id = Uuid::new_v4().to_string();
    let activity_id = id
        .as_ref()
        .filter(|id| id.len() <= RPC_ACTIVITY_ID_BYTES)
        .cloned();
    if let Err(error) = events.begin_bash(active_bash::start(
        execution_id.clone(),
        activity_id.clone(),
        &command,
        exclude_from_context,
    )) {
        send_failure(response, id, "bash", format!("{error:#}"));
        return;
    }
    let permission_control = agent.begin_live_permissions();
    let result = {
        let mut sink = |event| emit(events, event);
        let mut on_output = |chunk: &str| -> Result<()> {
            let mut value = json!({
                "type": "bash_execution_update",
                "executionId": execution_id,
                "delta": chunk,
            });
            if let Some(id) = &id {
                value["id"] = json!(id);
            }
            events.publish_with_activity(
                RpcOutputRecord::Event(value),
                ActivityUpdate::BashOutput(chunk),
            )
        };
        let bash_future =
            agent.execute_bash_rpc(&command, exclude_from_context, &mut on_output, &mut sink);
        tokio::pin!(bash_future);
        let mut commands_open = true;
        let mut shutdown_open = true;
        loop {
            if !commands_open {
                break bash_future.await;
            }
            tokio::select! {
                biased;
                result = &mut bash_future => break result,
                _ = wait_for_worker_shutdown(shutdown), if shutdown_open => {
                    shutdown_open = false;
                    commands_open = false;
                    queue.clear_queue();
                    queue.abort();
                    bash_control.abort_bash();
                }
                request = commands.recv() => {
                    let Some(request) = request else {
                        commands_open = false;
                        bash_control.abort_bash();
                        continue;
                    };
                    let Some(request) = request.handle_snapshot(session_reader, queue, events)
                        .and_then(|request| handle_host_coordination_reply(request, pending, events))
                        .and_then(|request| answer_subagent_control(request, &subagent_control))
                        .and_then(|request| handle_live_permissions(request, &permission_control, events))
                        .and_then(|request| defer_runtime_request(request, deferred_runtime)) else {
                        continue;
                    };
                    let multi_user_privacy = multi_user.is_privacy_enforced();
                    let caller_auth = request.auth;
                    match request.record {
                        RpcInputRecord::InteractionResponse(message) => {
                            let _ = resolve_interaction(
                                message.id,
                                message.response,
                                &caller_auth,
                                multi_user_privacy,
                                pending,
                                events,
                            );
                            let _ = request.response.send(Ok(None));
                        }
                        RpcInputRecord::Command(RpcCommand::AbortBash { id }) => {
                            bash_control.abort_bash();
                            send_response(request.response, RpcResponse::success(id, "abort_bash", None));
                        }
                        RpcInputRecord::Command(RpcCommand::ReplyInteraction { id, interaction_id, response }) => send_response(
                            request.response,
                            interaction_reply_response(
                                id,
                                interaction_id,
                                resolve_interaction(
                                    interaction_id,
                                    response,
                                    &caller_auth,
                                    multi_user_privacy,
                                    pending,
                                    events,
                                ),
                            ),
                        ),
                        RpcInputRecord::Command(RpcCommand::SetSessionName { id, name }) => {
                            match session_name.set(&name) {
                                Ok(()) => {
                                    emit_session_info_changed(events, session_name.get());
                                    send_response(
                                        request.response,
                                        RpcResponse::success(id, "set_session_name", None),
                                    );
                                }
                                Err(error) => send_failure(
                                    request.response,
                                    id,
                                    "set_session_name",
                                    format!("{error:#}"),
                                ),
                            }
                        }
                        RpcInputRecord::Command(RpcCommand::ExportHtml { id, output_path }) => {
                            send_export_html_response(
                                request.response,
                                id,
                                output_path.as_deref(),
                                session_reader,
                                events.is_read_only(),
                            );
                        }
                        RpcInputRecord::Command(command @ (
                            RpcCommand::GetState { .. }
                            | RpcCommand::GetMessages { .. }
                            | RpcCommand::GetForkMessages { .. }
                            | RpcCommand::GetEntries { .. }
                            | RpcCommand::GetTree { .. }
                            | RpcCommand::GetHtmlPreview { .. }
                            | RpcCommand::GetLastAssistantText { .. }
                            | RpcCommand::GetSessionStats { .. }
                            | RpcCommand::GetCommands { .. }
                            | RpcCommand::GetAvailableModels { .. }
                            | RpcCommand::GetScopedModels { .. }
                            | RpcCommand::GetAvailableThinkingLevels { .. }
                        )) => send_response(
                            request.response,
                            model_read_response(&command, model_snapshot)
                                .or_else(|| {
                                    session_read_response(
                                        &command,
                                        session_reader,
                                        queue,
                                        events,
                                        None,
                                    )
                                })
                                .expect("matched session read command"),
                        ),
                        RpcInputRecord::Command(command) => send_failure(
                            request.response,
                            command.id().map(str::to_owned),
                            command.command_name(),
                            "cannot modify the session while direct bash is running; retry after it settles",
                        ),
                    }
                }
            }
        }
    };
    agent.finish_live_permissions();
    sync_agent_state(agent, events);
    let (cancelled, exit_code) = result
        .as_ref()
        .map_or((false, None), |result| (result.cancelled, result.exit_code));
    let reply = match result {
        Ok(result) => match serde_json::to_value(result) {
            Ok(data) => RpcResponse::success(id, "bash", Some(data)),
            Err(error) => RpcResponse::failure(id, "bash", format!("serialize result: {error}")),
        },
        Err(error) => RpcResponse::failure(id, "bash", format!("{error:#}")),
    };
    let summary = SessionBashSummary {
        execution_id,
        id: activity_id,
        success: reply.success,
        cancelled,
        exit_code,
        error: reply
            .error
            .as_deref()
            .map(|error| active_bash::bounded_prefix(error, BASH_ACTIVITY_ERROR_BYTES).to_owned()),
    };
    if let Err(error) = events.settle_bash(summary) {
        eprintln!("vanora: publish direct Bash outcome: {error:#}");
    }
    send_response(response, reply);
}

fn send_response(
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    value: RpcResponse,
) {
    let _ = response.send(Ok(Some(RpcOutputRecord::Response(value))));
}

struct RunCompactParams<'a> {
    agent: &'a mut AgentSession,
    queue: &'a AgentQueueHandle,
    id: Option<String>,
    custom_instructions: Option<String>,
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    commands: &'a mut mpsc::Receiver<WorkerRequest>,
    deferred_runtime: &'a mut VecDeque<WorkerRpcRequest>,
    pending: &'a PendingInteractions,
    events: &'a SessionEventHub,
    session_reader: Option<&'a SessionReadHandle>,
    session_name: &'a SessionNameHandle,
    shutdown: &'a mut watch::Receiver<bool>,
    operation_gate: &'a Arc<Semaphore>,
    model_snapshot: &'a RpcModelSnapshot,
}

async fn run_compact(params: RunCompactParams<'_>) {
    let RunCompactParams {
        agent,
        queue,
        id,
        custom_instructions,
        response,
        commands,
        deferred_runtime,
        pending,
        events,
        session_reader,
        session_name,
        shutdown,
        operation_gate,
        model_snapshot,
    } = params;
    let subagent_control = agent.subagent_control();
    let multi_user = agent.multi_user_context();
    let _operation_guard = operation_gate
        .acquire()
        .await
        .expect("operation gate is never closed");
    let command_id = id
        .as_ref()
        .filter(|id| id.len() <= RPC_ACTIVITY_ID_BYTES)
        .cloned();
    let mut compaction = CompactionEvents::default();
    let mut mapper = PiJsonEventMapper::default();
    let mut sink = |event: AgentEvent| {
        emit_compaction_event(
            events,
            command_id.as_deref(),
            &mut compaction,
            &mut mapper,
            event,
        )
    };
    let permission_control = agent.begin_live_permissions();
    let mut compact_future =
        Box::pin(agent.compact_with_events(custom_instructions.as_deref(), &mut sink));
    let mut abort_responses = AbortResponses::new();
    let mut commands_open = true;
    let mut shutdown_open = true;
    let result = loop {
        tokio::select! {
            biased;
            result = &mut compact_future => break result,
            _ = wait_for_worker_shutdown(shutdown), if shutdown_open => {
                shutdown_open = false;
                commands_open = false;
                queue.clear_queue();
                queue.abort();
            }
            request = commands.recv(), if commands_open => {
                let Some(request) = request else {
                    commands_open = false;
                    queue.abort();
                    continue;
                };
                let Some(request) = request.handle_snapshot(session_reader, queue, events)
                        .and_then(|request| handle_host_coordination_reply(request, pending, events))
                        .and_then(|request| answer_subagent_control(request, &subagent_control))
                        .and_then(|request| handle_live_permissions(request, &permission_control, events))
                        .and_then(|request| defer_runtime_request(request, deferred_runtime)) else {
                    continue;
                };
                let multi_user_privacy = multi_user.is_privacy_enforced();
                let caller_auth = request.auth;
                match request.record {
                    RpcInputRecord::InteractionResponse(message) => {
                        let _ = resolve_interaction(
                            message.id,
                            message.response,
                            &caller_auth,
                            multi_user_privacy,
                            pending,
                            events,
                        );
                        let _ = request.response.send(Ok(None));
                    }
                    RpcInputRecord::Command(RpcCommand::Compact { id, .. }) => send_failure(
                        request.response,
                        id,
                        "compact",
                        "cannot compact while the session is running; retry after it settles",
                    ),
                    RpcInputRecord::Command(RpcCommand::Abort { id }) => {
                        queue.abort();
                        abort_responses.push((id, request.response));
                    }
                    RpcInputRecord::Command(RpcCommand::AbortRetry { id }) => send_response(
                        request.response,
                        RpcResponse::success(id, "abort_retry", None),
                    ),
                    RpcInputRecord::Command(RpcCommand::AbortBash { id }) => send_response(
                        request.response,
                        RpcResponse::success(id, "abort_bash", None),
                    ),
                    RpcInputRecord::Command(RpcCommand::ReplyInteraction { id, interaction_id, response }) => send_response(
                        request.response,
                        interaction_reply_response(
                            id,
                            interaction_id,
                            resolve_interaction(
                                interaction_id,
                                response,
                                &caller_auth,
                                multi_user_privacy,
                                pending,
                                events,
                            ),
                        ),
                    ),
                    RpcInputRecord::Command(RpcCommand::SetSessionName { id, name }) => {
                        match session_name.set(&name) {
                            Ok(()) => {
                                emit_session_info_changed(events, session_name.get());
                                send_response(
                                    request.response,
                                    RpcResponse::success(id, "set_session_name", None),
                                );
                            }
                            Err(error) => send_failure(
                                request.response,
                                id,
                                "set_session_name",
                                format!("{error:#}"),
                            ),
                        }
                    }
                    RpcInputRecord::Command(RpcCommand::ExportHtml { id, output_path }) => {
                        send_export_html_response(
                            request.response,
                            id,
                            output_path.as_deref(),
                            session_reader,
                            events.is_read_only(),
                        );
                    }
                    RpcInputRecord::Command(command @ (
                        RpcCommand::GetState { .. }
                        | RpcCommand::GetMessages { .. }
                        | RpcCommand::GetForkMessages { .. }
                        | RpcCommand::GetEntries { .. }
                        | RpcCommand::GetTree { .. }
                        | RpcCommand::GetHtmlPreview { .. }
                        | RpcCommand::GetLastAssistantText { .. }
                        | RpcCommand::GetSessionStats { .. }
                        | RpcCommand::GetCommands { .. }
                        | RpcCommand::GetAvailableModels { .. }
                            | RpcCommand::GetScopedModels { .. }
                        | RpcCommand::GetAvailableThinkingLevels { .. }
                    )) => send_response(
                        request.response,
                        model_read_response(&command, model_snapshot)
                            .or_else(|| {
                                session_read_response(
                                    &command,
                                    session_reader,
                                    queue,
                                    events,
                                    None,
                                )
                            })
                            .expect("matched session read command"),
                    ),
                    RpcInputRecord::Command(command) => send_failure(
                        request.response,
                        command.id().map(str::to_owned),
                        command.command_name(),
                        "cannot modify the session while compaction is running; retry after it settles",
                    ),
                }
            }
        }
    };
    drop(compact_future);
    agent.finish_live_permissions();
    sync_agent_state(agent, events);

    match result {
        Ok(result) => match compact_result_value(result) {
            Ok(data) => send_response(response, RpcResponse::success(id, "compact", Some(data))),
            Err(error) => send_failure(response, id, "compact", format!("{error:#}")),
        },
        Err(error) => send_failure(response, id, "compact", format!("{error:#}")),
    }
    for (id, response) in abort_responses {
        send_response(response, RpcResponse::success(id, "abort", None));
    }
}

pub(crate) fn compact_result_value(
    result: ManualCompactionResult,
) -> std::result::Result<serde_json::Value, String> {
    let usage = result.usage.as_ref().map(vanora_core::pi_events::pi_usage);
    serde_json::to_value(CompactResult {
        summary: result.summary,
        tokens_before: result.tokens_before,
        estimated_tokens_after: result.estimated_tokens_after,
        first_kept_entry_id: result.first_kept_entry_id,
        retained_messages: result.retained_messages,
        usage,
    })
    .map_err(|error| format!("serialize compact result: {error}"))
}

fn send_failure(
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    id: Option<String>,
    command: impl Into<String>,
    error: impl Into<String>,
) {
    send_response(response, RpcResponse::failure(id, command, error));
}

fn validate_export_html_request(
    output_path: Option<&str>,
    read_only: bool,
) -> std::result::Result<(), String> {
    if read_only {
        return Err("export_html is disabled when session permissions are read-only".to_owned());
    }
    let Some(path) = output_path else {
        return Ok(());
    };
    if path.trim().is_empty() {
        return Err("HTML export output path cannot be empty".to_owned());
    }
    if path.ends_with('/') || path.ends_with('\\') {
        return Err("HTML export output path must end with .html or .htm".to_owned());
    }
    let has_html_ext = std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"));
    if !has_html_ext {
        return Err("HTML export output path must end with .html or .htm".to_owned());
    }
    Ok(())
}

fn send_export_html_response(
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    id: Option<String>,
    output_path: Option<&str>,
    reader: Option<&SessionReadHandle>,
    read_only: bool,
) {
    if let Err(error) = validate_export_html_request(output_path, read_only) {
        return send_failure(response, id, "export_html", error);
    }
    let Some(reader) = reader else {
        return send_failure(
            response,
            id,
            "export_html",
            "cannot export an in-memory session to HTML",
        );
    };
    match reader.export_html(output_path) {
        Ok(path) => send_response(
            response,
            RpcResponse::success(
                id,
                "export_html",
                Some(json!({ "path": path.to_string_lossy().into_owned() })),
            ),
        ),
        Err(error) => send_failure(response, id, "export_html", format!("{error:#}")),
    }
}

pub(crate) fn success(
    id: Option<String>,
    command: impl Into<String>,
    data: Option<serde_json::Value>,
) -> RpcOutputRecord {
    RpcOutputRecord::Response(RpcResponse::success(id, command, data))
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
) -> anyhow::Result<vanora_core::permissions::PermissionPreset> {
    if preset == vanora_protocol::PermissionPreset::Custom {
        anyhow::bail!(
            "set_permission_preset cannot apply \"custom\" because it carries no permission bundle; send set_permissions with explicit axes instead"
        );
    }
    Ok(core_permission_preset(preset))
}

pub(crate) fn rpc_permission_preset(
    preset: vanora_core::permissions::PermissionPreset,
) -> vanora_protocol::PermissionPreset {
    match preset {
        vanora_core::permissions::PermissionPreset::AskForApproval => {
            vanora_protocol::PermissionPreset::AskForApproval
        }
        vanora_core::permissions::PermissionPreset::ApproveForMe => {
            vanora_protocol::PermissionPreset::ApproveForMe
        }
        vanora_core::permissions::PermissionPreset::FullAccess => {
            vanora_protocol::PermissionPreset::FullAccess
        }
        vanora_core::permissions::PermissionPreset::ReadOnly => {
            vanora_protocol::PermissionPreset::ReadOnly
        }
        vanora_core::permissions::PermissionPreset::Custom => {
            vanora_protocol::PermissionPreset::Custom
        }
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

pub(crate) fn rpc_permission_settings(
    axes: vanora_core::permissions::PermissionAxes,
) -> vanora_protocol::PermissionSettings {
    vanora_protocol::PermissionSettings {
        sandbox_mode: rpc_sandbox_mode(axes.sandbox_mode),
        approval_policy: axes.approval.into(),
        auto_review: axes.auto_review,
    }
}

pub(crate) fn agent_model_speed(agent: &AgentSession) -> vanora_core::ModelSpeed {
    agent
        .model_info()
        .ok()
        .and_then(|info| {
            info.get("modelSpeed")
                .and_then(serde_json::Value::as_str)
                .map(|speed| vanora_core::ModelSpeed::from_fast(speed == "fast"))
        })
        .unwrap_or(vanora_core::ModelSpeed::Standard)
}

fn sync_agent_state(agent: &AgentSession, events: &SessionEventHub) {
    events.set_permissions(
        rpc_permission_preset(agent.permission_preset()),
        rpc_permission_settings(agent.permission_axes()),
    );
    events.set_model_speed(agent_model_speed(agent));
}

/// Start from the preset when the client supplied one, then apply the explicit
/// axes on top.
fn apply_permission_settings(
    agent: &mut AgentSession,
    preset: Option<vanora_protocol::PermissionPreset>,
    sandbox_mode: Option<vanora_protocol::SandboxMode>,
    approval_policy: Option<vanora_protocol::ApprovalPolicy>,
    auto_review: Option<bool>,
) -> anyhow::Result<()> {
    agent.set_permission_axes(updated_permission_axes(
        agent.permission_axes(),
        preset,
        sandbox_mode,
        approval_policy,
        auto_review,
    ))
}

fn updated_permission_axes(
    current: vanora_core::permissions::PermissionAxes,
    preset: Option<vanora_protocol::PermissionPreset>,
    sandbox_mode: Option<vanora_protocol::SandboxMode>,
    approval_policy: Option<vanora_protocol::ApprovalPolicy>,
    auto_review: Option<bool>,
) -> vanora_core::permissions::PermissionAxes {
    let mut axes = match preset {
        Some(vanora_protocol::PermissionPreset::Custom) | None => current,
        Some(preset) => core_permission_preset(preset).axes(),
    };
    if let Some(mode) = sandbox_mode {
        axes.sandbox_mode = core_sandbox_mode(mode);
    }
    if let Some(policy) = approval_policy {
        axes.approval = policy.into();
    }
    if let Some(auto_review) = auto_review {
        axes.auto_review = auto_review;
    }
    axes
}

fn handle_live_permissions(
    request: WorkerRpcRequest,
    control: &vanora_core::SessionPermissionControl,
    events: &SessionEventHub,
) -> Option<WorkerRpcRequest> {
    let (id, name, result) = match &request.record {
        RpcInputRecord::Command(RpcCommand::SetPermissionPreset { id, preset }) => (
            id,
            "set_permission_preset",
            permission_preset_from_command(*preset)
                .and_then(|preset| control.update(|_| preset.axes()))
                .map(|(preset, axes)| {
                    let rpc_preset = rpc_permission_preset(preset);
                    events.set_permissions(rpc_preset, rpc_permission_settings(axes));
                    json!({ "preset": rpc_preset })
                }),
        ),
        RpcInputRecord::Command(RpcCommand::SetPermissions {
            id,
            preset,
            sandbox_mode,
            approval_policy,
            auto_review,
        }) => (
            id,
            "set_permissions",
            control
                .update(|current| {
                    updated_permission_axes(
                        current,
                        *preset,
                        *sandbox_mode,
                        *approval_policy,
                        *auto_review,
                    )
                })
                .map(|(preset, axes)| {
                    let rpc_preset = rpc_permission_preset(preset);
                    let rpc_settings = rpc_permission_settings(axes);
                    events.set_permissions(rpc_preset, rpc_settings);
                    json!({
                        "preset": rpc_preset,
                        "permission": rpc_settings,
                    })
                }),
        ),
        _ => return Some(request),
    };
    let response = match result {
        Ok(data) => RpcResponse::success(id.clone(), name, Some(data)),
        Err(error) => RpcResponse::failure(id.clone(), name, format!("{error:#}")),
    };
    send_response(request.response, response);
    None
}
fn core_cycle_direction(direction: RpcCycleDirection) -> ModelCycleDirection {
    match direction {
        RpcCycleDirection::Forward => ModelCycleDirection::Forward,
        RpcCycleDirection::Backward => ModelCycleDirection::Backward,
    }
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

fn rpc_thinking_level_name(level: RpcThinkingLevel) -> &'static str {
    match level {
        RpcThinkingLevel::Off => "off",
        RpcThinkingLevel::Minimal => "minimal",
        RpcThinkingLevel::Low => "low",
        RpcThinkingLevel::Medium => "medium",
        RpcThinkingLevel::High => "high",
        RpcThinkingLevel::Xhigh => "xhigh",
        RpcThinkingLevel::Max => "max",
    }
}

async fn handle_idle_command(
    command: RpcCommand,
    caller_author: Option<MessageAuthor>,
    agent: &mut AgentSession,
    queue: &AgentQueueHandle,
    session_reader: Option<&SessionReadHandle>,
    events: &SessionEventHub,
    model_snapshot: &mut RpcModelSnapshot,
) -> Result<Option<RpcOutputRecord>, String> {
    match command {
        RpcCommand::Steer {
            id,
            message,
            images,
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => {
                    return Ok(Some(failure(id, "steer", format!("{error:#}"))));
                }
            };
            let disposition = match queue
                .steer_with_raw_images_authored(message, images, caller_author)
                .await
            {
                Ok(disposition) => disposition,
                Err(error) => return Ok(Some(failure(id, "steer", format!("{error:#}")))),
            };
            Ok(Some(success(
                id,
                "steer",
                Some(json!({ "disposition": disposition })),
            )))
        }
        RpcCommand::FollowUp {
            id,
            message,
            images,
            intent,
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => {
                    return Ok(Some(failure(id, "follow_up", format!("{error:#}"))));
                }
            };
            let disposition = match queue
                .follow_up_with_raw_images_authored(
                    message,
                    images,
                    caller_author,
                    intent.unwrap_or_default(),
                )
                .await
            {
                Ok(disposition) => disposition,
                Err(error) => {
                    return Ok(Some(failure(id, "follow_up", format!("{error:#}"))));
                }
            };
            Ok(Some(success(
                id,
                "follow_up",
                Some(json!({ "disposition": disposition })),
            )))
        }
        RpcCommand::Abort { id } => {
            queue.abort();
            Ok(Some(success(id, "abort", None)))
        }
        RpcCommand::ClearQueue { id } => {
            let cleared = queue.clear_queue();
            Ok(Some(success(
                id,
                "clear_queue",
                Some(json!({ "steering": cleared.steering, "followUp": cleared.follow_up })),
            )))
        }
        RpcCommand::SetSteeringMode { id, mode } => {
            set_session_steering_mode(queue, events, mode);
            Ok(Some(success(id, "set_steering_mode", None)))
        }
        RpcCommand::SetFollowUpMode { id, mode } => {
            set_session_follow_up_mode(queue, events, mode);
            Ok(Some(success(id, "set_follow_up_mode", None)))
        }
        RpcCommand::SetThinkingLevel { id, level } => {
            let previous = agent.thinking_selection();
            match agent.set_thinking_selection(core_thinking_selection(level)) {
                Ok(()) => {
                    let current = agent.thinking_selection();
                    if previous != current
                        && let Some(level) = rpc_thinking_level(current)
                    {
                        emit_session_thinking_level_changed(events, rpc_thinking_level_name(level));
                    }
                    Ok(Some(success(id, "set_thinking_level", None)))
                }
                Err(error) => Ok(Some(failure(
                    id,
                    "set_thinking_level",
                    format!("{error:#}"),
                ))),
            }
        }
        RpcCommand::CycleThinkingLevel { id } => match agent.cycle_thinking_level() {
            Ok(Some(level)) => {
                emit_session_thinking_level_changed(events, &level);
                Ok(Some(success(
                    id,
                    "cycle_thinking_level",
                    Some(json!({ "level": level })),
                )))
            }
            Ok(None) => Ok(Some(success(id, "cycle_thinking_level", None))),
            Err(error) => Ok(Some(failure(
                id,
                "cycle_thinking_level",
                format!("{error:#}"),
            ))),
        },
        RpcCommand::SetModel {
            id,
            provider,
            model_id,
            fast,
        } => {
            let previous = agent.model_info().ok().map(public_model_info);
            let speed = vanora_core::ModelSpeed::from_fast(fast.unwrap_or_default());
            match agent
                .set_model_with_speed(&provider, &model_id, speed)
                .await
            {
                Ok(model) => {
                    model_snapshot.refresh(agent).await;
                    let model = public_model_info(model);
                    if previous
                        .as_ref()
                        .is_some_and(|previous| model_selection_changed(previous, &model))
                    {
                        let _ = events.publish(RpcOutputRecord::Event(json!({
                            "type": "session_model_changed",
                            "model": model,
                        })));
                    }
                    Ok(Some(success(id, "set_model", Some(model))))
                }
                Err(error) => Ok(Some(failure(id, "set_model", format!("{error:#}")))),
            }
        }
        RpcCommand::CycleModel { id, direction } => {
            let previous = agent.model_info().ok().map(public_model_info);
            let previous_thinking_selection = agent.thinking_selection();
            match agent
                .cycle_model_with_direction(core_cycle_direction(direction))
                .await
            {
                Ok(mut result) => {
                    model_snapshot.refresh(agent).await;
                    if let Some(result) = result.as_mut()
                        && let Some(model) = result.get("model").cloned()
                    {
                        let model = public_model_info(model);
                        result["model"] = model.clone();
                        if previous
                            .as_ref()
                            .is_some_and(|previous| model_selection_changed(previous, &model))
                        {
                            let _ = events.publish(RpcOutputRecord::Event(json!({
                                "type": "session_model_changed",
                                "model": model,
                            })));
                        }
                    }
                    let current_thinking_selection = agent.thinking_selection();
                    if previous_thinking_selection != current_thinking_selection
                        && let Some(level) = rpc_thinking_level(current_thinking_selection)
                    {
                        emit_session_thinking_level_changed(events, rpc_thinking_level_name(level));
                    }
                    Ok(Some(success(id, "cycle_model", result)))
                }
                Err(error) => Ok(Some(failure(id, "cycle_model", format!("{error:#}")))),
            }
        }
        command @ RpcCommand::GetScopedModels { id: Some(_) } => {
            model_snapshot.refresh(agent).await;
            Ok(Some(RpcOutputRecord::Response(
                model_read_response(&command, model_snapshot).expect("model scope read command"),
            )))
        }
        command @ (RpcCommand::GetAvailableModels { .. }
        | RpcCommand::GetScopedModels { .. }
        | RpcCommand::GetAvailableThinkingLevels { .. }) => Ok(Some(RpcOutputRecord::Response(
            model_read_response(&command, model_snapshot).expect("matched model read command"),
        ))),
        RpcCommand::SetAutoCompaction { id, enabled } => {
            let changed = agent.auto_compaction_enabled() != enabled;
            match agent.set_auto_compaction_enabled(enabled) {
                Ok(()) => {
                    if changed {
                        events
                            .publish_setting(SessionSettingChange::AutoCompactionEnabled(enabled));
                    }
                    Ok(Some(success(id, "set_auto_compaction", None)))
                }
                Err(error) => Ok(Some(failure(
                    id,
                    "set_auto_compaction",
                    format!("{error:#}"),
                ))),
            }
        }
        RpcCommand::SetAutoRetry { id, enabled } => {
            let changed = agent.auto_retry_enabled() != enabled;
            match agent.set_auto_retry_enabled(enabled) {
                Ok(()) => {
                    if changed {
                        events.publish_setting(SessionSettingChange::AutoRetryEnabled(enabled));
                    }
                    Ok(Some(success(id, "set_auto_retry", None)))
                }
                Err(error) => Ok(Some(failure(id, "set_auto_retry", format!("{error:#}")))),
            }
        }
        RpcCommand::SetScopedModels {
            id,
            models,
            save_default,
        } => {
            let result =
                replace_model_scope(agent, model_snapshot, events, models, save_default).await;
            Ok(Some(match result {
                Ok(()) => success(id, vanora_protocol::COMMAND_SET_SCOPED_MODELS, None),
                Err(error) => failure(
                    id,
                    vanora_protocol::COMMAND_SET_SCOPED_MODELS,
                    format!("{error:#}"),
                ),
            }))
        }
        RpcCommand::SetImageAutoResize {
            id,
            enabled,
            save_default,
        } => {
            let result = apply_image_auto_resize(
                Some(agent.image_auto_resize()),
                enabled,
                save_default,
                events,
            )
            .await;
            Ok(Some(RpcOutputRecord::Response(image_auto_resize_response(
                id, result,
            ))))
        }
        RpcCommand::AbortRetry { id } => {
            agent.retry_control_handle().abort_retry();
            Ok(Some(success(id, "abort_retry", None)))
        }
        RpcCommand::AbortBash { id } => {
            agent.bash_control_handle().abort_bash();
            Ok(Some(success(id, "abort_bash", None)))
        }
        RpcCommand::ReplyInteraction {
            id, interaction_id, ..
        } => Ok(Some(RpcOutputRecord::Response(
            RpcResponse::interaction_reply(id, interaction_id, InteractionReplyStatus::NotPending),
        ))),
        RpcCommand::SetSessionName { id, name } => match agent.set_session_name(&name) {
            Ok(()) => {
                emit_session_info_changed(events, agent.session_name());
                Ok(Some(success(id, "set_session_name", None)))
            }
            Err(error) => Ok(Some(failure(id, "set_session_name", format!("{error:#}")))),
        },
        RpcCommand::ReloadWorkspaceResources { id } => {
            let response = reload_workspace_response(agent, id, false).await;
            if response.success {
                let _ = events.publish(RpcOutputRecord::Event(json!({
                    "type": vanora_protocol::EVENT_WORKSPACE_RESOURCES_RELOADED,
                })));
            }
            Ok(Some(RpcOutputRecord::Response(response)))
        }
        command if is_session_runtime_request(&command) => Ok(Some(RpcOutputRecord::Response(
            session_runtime_response(&command, agent).expect("matched session runtime command"),
        ))),
        command @ (RpcCommand::SetEntryLabel { .. }
        | RpcCommand::NavigateTree { .. }
        | RpcCommand::Undo { .. }
        | RpcCommand::Redo { .. }) => {
            let response = session_tree_mutation_response(&command, agent)
                .await
                .expect("matched session tree mutation");
            Ok(Some(RpcOutputRecord::Response(response)))
        }
        RpcCommand::SetGoal { id, input } => match agent.apply_goal_action(&input) {
            Ok(result) => {
                if result.objective_text.is_none() {
                    emit_goal_todo_state_changed(events, agent.goal_state(), agent.todo_state());
                }
                Ok(Some(success(id, "set_goal", Some(result.into_rpc_data()))))
            }
            Err(error) => Ok(Some(failure(id, "set_goal", format!("{error:#}")))),
        },
        RpcCommand::SetPlan { id, input } => match agent.apply_plan_action(&input) {
            Ok(plan) => Ok(Some(success(id, "set_plan", Some(json!(plan))))),
            Err(error) => Ok(Some(failure(id, "set_plan", format!("{error:#}")))),
        },
        RpcCommand::SetPermissionPreset { id, preset } => {
            let result = permission_preset_from_command(preset)
                .and_then(|preset| agent.set_permission_preset(preset));
            match result {
                Ok(()) => Ok(Some(success(
                    id,
                    "set_permission_preset",
                    Some(json!({
                        "preset": rpc_permission_preset(agent.permission_preset())
                    })),
                ))),
                Err(error) => Ok(Some(failure(
                    id,
                    "set_permission_preset",
                    format!("{error:#}"),
                ))),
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
            Ok(()) => Ok(Some(success(
                id,
                "set_permissions",
                Some(json!({
                    "preset": rpc_permission_preset(agent.permission_preset()),
                    "permission": rpc_permission_settings(agent.permission_axes()),
                })),
            ))),
            Err(error) => Ok(Some(failure(id, "set_permissions", format!("{error:#}")))),
        },
        RpcCommand::ExportHtml { id, output_path } => {
            let read_only = agent.permission_preset()
                == vanora_core::permissions::PermissionPreset::ReadOnly
                || agent.permission_axes().sandbox_mode
                    == vanora_core::permissions::SandboxMode::ReadOnly;
            if let Err(error) = validate_export_html_request(output_path.as_deref(), read_only) {
                return Ok(Some(failure(id, "export_html", error)));
            }
            let reader = agent.session_read_handle();
            match reader
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("cannot export an in-memory session to HTML"))
                .and_then(|reader| reader.export_html(output_path.as_deref()))
            {
                Ok(path) => Ok(Some(success(
                    id,
                    "export_html",
                    Some(json!({ "path": path.to_string_lossy().into_owned() })),
                ))),
                Err(error) => Ok(Some(failure(id, "export_html", format!("{error:#}")))),
            }
        }
        RpcCommand::GetState { id } => {
            let queue = queue.snapshot();
            let queue_status = queue_status_from_snapshot(&queue);
            events.publish_queue_state(queue_status);
            let bash_running = events.is_bash_running();
            let compacting = events.is_compacting();
            let state = vanora_protocol::RpcSessionState {
                session_id: agent.session_id().map(|session_id| session_id.to_string()),
                session_name: agent.session_name(),
                model: Some(public_model_info(
                    agent.model_info().map_err(|error| format!("{error:#}"))?,
                )),
                message_count: agent.message_count(),
                is_busy: Some(session_is_busy(queue_status, bash_running, compacting)),
                is_bash_running: Some(bash_running),
                is_compacting: Some(compacting),
                pending_message_count: Some(
                    queue_status
                        .steering_count
                        .saturating_add(queue_status.follow_up_count),
                ),
                pending_steering_count: Some(queue_status.steering_count),
                pending_follow_up_count: Some(queue_status.follow_up_count),
                pending_steering: Some(queue.steering.clone()),
                pending_follow_up: Some(queue.follow_up.clone()),
                steering_mode: Some(rpc_queue_mode(queue_status.steering_mode)),
                follow_up_mode: Some(rpc_queue_mode(queue_status.follow_up_mode)),
                thinking_level: rpc_thinking_level(agent.thinking_selection()),
                auto_compaction_enabled: agent.auto_compaction_enabled(),
                auto_retry_enabled: agent.auto_retry_enabled(),
                auto_resize_images: Some(agent.auto_resize_images()),
                goal: serde_json::to_value(agent.goal_state())
                    .map_err(|error| format!("serialize session state: {error}"))?,
                todos: serde_json::to_value(agent.todo_state())
                    .map_err(|error| format!("serialize TODO state: {error}"))?,
                plan: serde_json::to_value(agent.plan_state())
                    .map_err(|error| format!("serialize plan state: {error}"))?,
                permission_preset: Some(rpc_permission_preset(agent.permission_preset())),
                permission: Some(rpc_permission_settings(agent.permission_axes())),
                participants: {
                    let participants = events.participants();
                    (!participants.is_empty()).then_some(participants)
                },
            };
            let data = serde_json::to_value(state)
                .map_err(|error| format!("serialize session state: {error}"))?;
            Ok(Some(success(id, "get_state", Some(data))))
        }
        command @ (RpcCommand::GetMessages { .. }
        | RpcCommand::GetForkMessages { .. }
        | RpcCommand::GetEntries { .. }
        | RpcCommand::GetTree { .. }
        | RpcCommand::GetHtmlPreview { .. }
        | RpcCommand::GetLastAssistantText { .. }
        | RpcCommand::GetSessionStats { .. }
        | RpcCommand::GetCommands { .. }) => Ok(Some(RpcOutputRecord::Response(
            session_read_response(
                &command,
                session_reader,
                queue,
                events,
                agent.context_usage(),
            )
            .expect("matched session read command"),
        ))),
        RpcCommand::Prompt { .. } => unreachable!("prompt is dispatched separately"),
        unsupported => Ok(Some(failure(
            unsupported.id().map(str::to_owned),
            unsupported.command_name(),
            "this command is not implemented by the current headless runtime",
        ))),
    }
}

pub(crate) fn failure(
    id: Option<String>,
    command: impl Into<String>,
    error: impl Into<String>,
) -> RpcOutputRecord {
    RpcOutputRecord::Response(RpcResponse::failure(id, command, error))
}

enum RunInput {
    Prompt {
        message: String,
        images: Vec<RawImageContent>,
        author: Option<MessageAuthor>,
        intent: Option<MessageIntent>,
        id: Option<String>,
        response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
        coordinate_hosts: bool,
        desktop_connection: Option<CancellationToken>,
    },
    GoalContinuation {
        coordinate_hosts: bool,
        desktop_connection: Option<CancellationToken>,
    },
    Background(vanora_core::BackgroundInput),
}

enum SessionPrompt {
    User(
        String,
        Vec<RawImageContent>,
        Option<MessageAuthor>,
        Option<MessageIntent>,
    ),
    Goal,
    Background(vanora_core::BackgroundInput),
}

struct RunSessionParams<'a> {
    agent: &'a mut AgentSession,
    queue: &'a AgentQueueHandle,
    run: RunInput,
    commands: &'a mut mpsc::Receiver<WorkerRequest>,
    deferred_runtime: &'a mut VecDeque<WorkerRpcRequest>,
    events: &'a SessionEventHub,
    pending: &'a PendingInteractions,
    session_reader: Option<&'a SessionReadHandle>,
    retry_control: &'a RetryControlHandle,
    session_name: &'a SessionNameHandle,
    shutdown: &'a mut watch::Receiver<bool>,
    operation_gate: &'a Arc<Semaphore>,
    model_snapshot: &'a RpcModelSnapshot,
}

struct PendingManualCompaction {
    id: Option<String>,
    custom_instructions: Option<String>,
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
}

async fn run_session(params: RunSessionParams<'_>) -> Option<PendingManualCompaction> {
    let RunSessionParams {
        agent,
        queue,
        run,
        commands,
        deferred_runtime,
        events,
        pending,
        session_reader,
        retry_control,
        session_name,
        shutdown,
        operation_gate,
        model_snapshot,
    } = params;
    let subagent_control = agent.subagent_control();
    let multi_user = agent.multi_user_context();
    let _operation_guard = operation_gate
        .acquire()
        .await
        .expect("operation gate is never closed");
    let (prompt, id, mut response) = match run {
        RunInput::Prompt {
            message,
            images,
            author,
            intent,
            id,
            response,
            ..
        } => (
            SessionPrompt::User(message, images, author, intent),
            id,
            Some(response),
        ),
        RunInput::GoalContinuation { .. } => (SessionPrompt::Goal, None, None),
        RunInput::Background(text) => (SessionPrompt::Background(text), None, None),
    };
    let run_id = Uuid::new_v4().to_string();
    if let Err(error) = events.begin_run(&run_id, id.as_deref()).await {
        if let Some(response) = response {
            send_failure(
                response,
                id,
                "prompt",
                format!("record prompt run start: {error:#}"),
            );
        }
        return None;
    }
    let pending_switch = agent.pending_switch_handle();
    let permission_control = agent.begin_live_permissions();
    let goal_control = agent.begin_live_goals();

    let mut abort_responses = AbortResponses::new();
    let mut pending_compaction = None;
    let prompt_id = id.clone();
    let mut outcome = SessionRunOutcome::Completed;
    let mut compaction = CompactionEvents::default();
    let mut mapper = PiJsonEventMapper::default();
    let mut sink = |event: AgentEvent| -> Result<()> {
        if matches!(&event, AgentEvent::MessageStart { message } if message["role"] == "user") {
            events.publish_queue_state(queue.status());
        }
        match &event {
            AgentEvent::TurnEnd { stop_reason, .. } => {
                // A failed turn can be followed by a successful retry.
                outcome = match stop_reason.as_deref() {
                    Some("error") => SessionRunOutcome::Failed,
                    Some("aborted") => SessionRunOutcome::Aborted,
                    _ => SessionRunOutcome::Completed,
                };
            }
            AgentEvent::AgentSettled { aborted: true } => outcome = SessionRunOutcome::Aborted,
            _ => {}
        }
        if response.is_some() && matches!(&event, AgentEvent::AgentStart) {
            send_response(
                response.take().expect("response checked as present"),
                RpcResponse::success(
                    prompt_id.clone(),
                    "prompt",
                    Some(json!({ "disposition": "started", "runId": run_id.clone() })),
                ),
            );
        }
        emit_prompt_event(
            events,
            prompt_id.as_deref(),
            &run_id,
            &mut compaction,
            &mut mapper,
            event,
        )
    };

    let automatic_run = matches!(prompt, SessionPrompt::Background(_) | SessionPrompt::Goal);
    let result = {
        // Image normalization starts before core registers the token with the queue.
        let prompt_cancellation = CancellationToken::new();
        let run_future = async {
            match prompt {
                SessionPrompt::User(message, images, author, intent) => {
                    agent
                        .prompt_with_raw_images_authored(
                            message,
                            images,
                            author,
                            intent,
                            &prompt_cancellation,
                            &mut sink,
                        )
                        .await
                }
                SessionPrompt::Background(text) => agent
                    .prompt_from_background(text, &prompt_cancellation, &mut sink)
                    .await
                    .map(|()| vanora_core::PromptRunResult::default()),
                SessionPrompt::Goal => agent
                    .continue_goal(&prompt_cancellation, &mut sink)
                    .await
                    .map(|_| vanora_core::PromptRunResult::default()),
            }
        };
        tokio::pin!(run_future);
        let mut commands_open = true;
        let mut shutdown_open = true;
        loop {
            tokio::select! {
                biased;
                result = &mut run_future => break result,
                _ = wait_for_worker_shutdown(shutdown), if shutdown_open => {
                    shutdown_open = false;
                    commands_open = false;
                    queue.clear_queue();
                    prompt_cancellation.cancel();
                }
                request = commands.recv(), if commands_open => {
                    let Some(request) = request else {
                        commands_open = false;
                        prompt_cancellation.cancel();
                        continue;
                    };
                    let Some(request) = request.handle_snapshot(session_reader, queue, events)
                        .and_then(|request| handle_host_coordination_reply(request, pending, events))
                        .and_then(|request| answer_subagent_control(request, &subagent_control))
                        .and_then(|request| handle_live_permissions(request, &permission_control, events))
                        .and_then(|request| defer_runtime_request(request, deferred_runtime)) else {
                            continue;
                        };
                    if let RpcInputRecord::Command(command) = &request.record
                        && vanora_core::session_rpc::is_fresh_undo(command)
                    {
                        if let Some(reply) = vanora_core::session_rpc::undo_queued_prompt_response(command, queue) {
                            events.publish_queue_state(queue.status());
                            send_response(request.response, reply);
                        } else if deferred_runtime.len() == MAX_DEFERRED_RUNTIME_REQUESTS {
                            reject_worker_request(WorkerRequest::Rpc(request), "too many queued session requests");
                        } else if !request.response.is_closed() {
                            deferred_runtime.push_back(request);
                            prompt_cancellation.cancel();
                        }
                        continue;
                    }
                    let WorkerRpcRequest {
                        record,
                        response,
                        auth,
                        ..
                    } = request;
                    let multi_user_privacy = multi_user.is_privacy_enforced();
                    match record {
                        RpcInputRecord::InteractionResponse(message) => {
                            let _ = resolve_interaction(
                                message.id,
                                message.response,
                                &auth,
                                multi_user_privacy,
                                pending,
                                events,
                            );
                            let _ = response.send(Ok(None));
                        }
                        RpcInputRecord::Command(command) => {
                            handle_running_command(HandleRunningCommandParams {
                                goal_control: &goal_control,
                                response,
                                command,
                                auth,
                                multi_user_privacy,
                                queue,
                                prompt_cancellation: &prompt_cancellation,
                                pending,
                                events,
                                run_id: &run_id,
                                session_reader,
                                retry_control,
                                session_name,
                                abort_responses: &mut abort_responses,
                                pending_compaction: &mut pending_compaction,
                                model_snapshot,
                                pending_switch: &pending_switch,
                            })
                            .await;
                            events.publish_queue_state(queue.status());
                        }
                    }
                }
            }
        }
    };
    drop(goal_control);
    agent.finish_live_permissions();
    sync_agent_state(agent, events);
    let mut prompt_succeeded = result.is_ok();
    let silent = result
        .as_ref()
        .map(|run_result| run_result.silent)
        .unwrap_or(false);
    let mut settled_error = result.as_ref().err().map(|error| format!("{error:#}"));
    let settled_prompt_id = id.clone();
    drop(sink);
    if !prompt_succeeded {
        outcome = SessionRunOutcome::Failed;
    }
    close_pending_interactions(pending, events, false);

    if let Some(response) = response.take() {
        match result {
            Ok(_) => send_response(
                response,
                RpcResponse::success(
                    id,
                    "prompt",
                    Some(json!({ "disposition": "started", "runId": run_id.clone() })),
                ),
            ),
            Err(error) => {
                let mut failure_response = RpcResponse::failure(id, "prompt", format!("{error:#}"));
                failure_response.data = Some(json!({ "runId": run_id.clone() }));
                send_response(response, failure_response)
            }
        }
    }

    queue.wait_for_idle().await;
    if agent.is_host_task()
        && let Err(error) = agent.settle_host_task_processes().await
    {
        outcome = SessionRunOutcome::Interrupted;
        prompt_succeeded = false;
        settled_error = Some(format!("{error:#}"));
    }
    events.publish_queue_state(queue.status());
    let _ = events
        .settle_run(
            SessionRunSummary {
                run_id,
                outcome,
                silent,
            },
            settled_prompt_id,
            prompt_succeeded,
            settled_error,
            automatic_run,
        )
        .await;
    for (id, response) in abort_responses {
        send_response(response, RpcResponse::success(id, "abort", None));
    }
    pending_compaction
}

struct HandleRunningCommandParams<'a> {
    goal_control: &'a vanora_core::SessionGoalControl,
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    command: RpcCommand,
    auth: WorkerRequestAuth,
    multi_user_privacy: bool,
    queue: &'a AgentQueueHandle,
    prompt_cancellation: &'a CancellationToken,
    pending: &'a PendingInteractions,
    events: &'a SessionEventHub,
    run_id: &'a str,
    session_reader: Option<&'a SessionReadHandle>,
    retry_control: &'a RetryControlHandle,
    session_name: &'a SessionNameHandle,
    abort_responses: &'a mut AbortResponses,
    pending_compaction: &'a mut Option<PendingManualCompaction>,
    model_snapshot: &'a RpcModelSnapshot,
    pending_switch: &'a vanora_core::PendingSwitchHandle,
}

async fn handle_running_command(params: HandleRunningCommandParams<'_>) {
    let HandleRunningCommandParams {
        goal_control,
        response,
        command,
        auth,
        multi_user_privacy,
        queue,
        prompt_cancellation,
        pending,
        events,
        run_id,
        session_reader,
        retry_control,
        session_name,
        abort_responses,
        pending_compaction,
        model_snapshot,
        pending_switch,
    } = params;
    match command {
        RpcCommand::Prompt {
            id,
            message,
            images,
            streaming_behavior,
            intent,
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => {
                    send_failure(response, id, "prompt", format!("{error:#}"));
                    return;
                }
            };
            let behavior = streaming_behavior.map(|behavior| match behavior {
                StreamingBehavior::Steer => PromptBehavior::Steer,
                StreamingBehavior::FollowUp => PromptBehavior::FollowUp,
            });
            match queue
                .prompt_with_raw_images_authored(
                    message,
                    images,
                    behavior,
                    auth.author,
                    intent.unwrap_or_default(),
                )
                .await
            {
                Ok(disposition) => send_response(
                    response,
                    RpcResponse::success(
                        id,
                        "prompt",
                        Some(json!({
                            "disposition": disposition,
                            "runId": run_id
                        })),
                    ),
                ),
                Err(error) => send_failure(response, id, "prompt", format!("{error:#}")),
            }
        }
        RpcCommand::Steer {
            id,
            message,
            images,
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => {
                    send_failure(response, id, "steer", format!("{error:#}"));
                    return;
                }
            };
            let disposition = match queue
                .steer_with_raw_images_authored(message, images, auth.author)
                .await
            {
                Ok(disposition) => disposition,
                Err(error) => {
                    send_failure(response, id, "steer", format!("{error:#}"));
                    return;
                }
            };
            send_response(
                response,
                RpcResponse::success(
                    id,
                    "steer",
                    Some(json!({ "disposition": disposition, "runId": run_id })),
                ),
            );
        }
        RpcCommand::FollowUp {
            id,
            message,
            images,
            intent,
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => {
                    send_failure(response, id, "follow_up", format!("{error:#}"));
                    return;
                }
            };
            let disposition = match queue
                .follow_up_with_raw_images_authored(
                    message,
                    images,
                    auth.author,
                    intent.unwrap_or_default(),
                )
                .await
            {
                Ok(disposition) => disposition,
                Err(error) => {
                    send_failure(response, id, "follow_up", format!("{error:#}"));
                    return;
                }
            };
            send_response(
                response,
                RpcResponse::success(
                    id,
                    "follow_up",
                    Some(json!({ "disposition": disposition, "runId": run_id })),
                ),
            );
        }
        RpcCommand::Abort { id } => {
            close_pending_interactions(pending, events, false);
            prompt_cancellation.cancel();
            abort_responses.push((id, response));
        }
        RpcCommand::AbortRetry { id } => {
            retry_control.abort_retry();
            send_response(response, RpcResponse::success(id, "abort_retry", None));
        }
        RpcCommand::AbortBash { id } => {
            send_response(response, RpcResponse::success(id, "abort_bash", None));
        }
        RpcCommand::ReplyInteraction {
            id,
            interaction_id,
            response: decision,
        } => {
            let result = resolve_interaction(
                interaction_id,
                decision,
                &auth,
                multi_user_privacy,
                pending,
                events,
            );
            send_response(
                response,
                interaction_reply_response(id, interaction_id, result),
            );
        }
        RpcCommand::SetSessionName { id, name } => match session_name.set(&name) {
            Ok(()) => {
                emit_session_info_changed(events, session_name.get());
                send_response(response, RpcResponse::success(id, "set_session_name", None));
            }
            Err(error) => send_failure(response, id, "set_session_name", format!("{error:#}")),
        },
        command @ (RpcCommand::SetEntryLabel { .. }
        | RpcCommand::NavigateTree { .. }
        | RpcCommand::Undo { .. }
        | RpcCommand::Redo { .. }) => send_failure(
            response,
            command.id().map(str::to_owned),
            command.command_name(),
            "session tree changes require an idle session",
        ),
        RpcCommand::SetGoal { id, input } => {
            goal_control.submit(input, move |result| {
                match result {
                    Ok(result) => send_response(
                        response,
                        RpcResponse::success(id, "set_goal", Some(result.into_rpc_data())),
                    ),
                    Err(error) => send_failure(response, id, "set_goal", format!("{error:#}")),
                }
                Ok(())
            });
        }
        RpcCommand::SetPlan { id, .. } => send_failure(
            response,
            id,
            "set_plan",
            "plan changes are unavailable while a turn is running; wait for it to finish"
                .to_owned(),
        ),
        RpcCommand::ExportHtml { id, output_path } => send_export_html_response(
            response,
            id,
            output_path.as_deref(),
            session_reader,
            events.is_read_only(),
        ),
        RpcCommand::ClearQueue { id } => {
            let cleared = queue.clear_queue();
            send_response(
                response,
                RpcResponse::success(
                    id,
                    "clear_queue",
                    Some(json!({ "steering": cleared.steering, "followUp": cleared.follow_up })),
                ),
            );
        }
        RpcCommand::SetSteeringMode { id, mode } => {
            set_session_steering_mode(queue, events, mode);
            send_response(
                response,
                RpcResponse::success(id, "set_steering_mode", None),
            );
        }
        RpcCommand::SetFollowUpMode { id, mode } => {
            set_session_follow_up_mode(queue, events, mode);
            send_response(
                response,
                RpcResponse::success(id, "set_follow_up_mode", None),
            );
        }
        RpcCommand::SetThinkingLevel { id, level } => {
            pending_switch.request_thinking(core_thinking_selection(level));
            emit_session_thinking_level_changed(events, rpc_thinking_level_name(level));
            send_response(
                response,
                RpcResponse::success(id, "set_thinking_level", None),
            );
        }
        RpcCommand::CycleThinkingLevel { id } => {
            pending_switch.request_thinking_cycle();
            send_response(
                response,
                RpcResponse::success(id, "cycle_thinking_level", None),
            );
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
            Ok(model) => {
                let mut model = public_model_info(model);
                if let Some(object) = model.as_object_mut() {
                    object.insert("pending".to_owned(), json!(true));
                }
                send_response(response, RpcResponse::success(id, "set_model", Some(model)));
            }
            Err(error) => send_failure(response, id, "set_model", format!("{error:#}")),
        },
        RpcCommand::CycleModel { id, direction } => {
            pending_switch.request_model_cycle(core_cycle_direction(direction));
            send_response(
                response,
                RpcResponse::success(id, "cycle_model", Some(json!({ "pending": true }))),
            );
        }
        command @ (RpcCommand::GetAvailableModels { .. }
        | RpcCommand::GetScopedModels { .. }
        | RpcCommand::GetAvailableThinkingLevels { .. }) => send_response(
            response,
            model_read_response(&command, model_snapshot).expect("matched model read command"),
        ),
        RpcCommand::SetAutoCompaction { id, enabled } => {
            pending_switch.request_auto_compaction(enabled);
            events.publish_setting(SessionSettingChange::AutoCompactionEnabled(enabled));
            send_response(
                response,
                RpcResponse::success(
                    id,
                    "set_auto_compaction",
                    Some(json!({
                        "pending": true,
                        "setting": "autoCompactionEnabled",
                        "value": enabled,
                    })),
                ),
            );
        }
        RpcCommand::SetAutoRetry { id, enabled } => {
            pending_switch.request_auto_retry(enabled);
            events.publish_setting(SessionSettingChange::AutoRetryEnabled(enabled));
            send_response(
                response,
                RpcResponse::success(
                    id,
                    "set_auto_retry",
                    Some(json!({
                        "pending": true,
                        "setting": "autoRetryEnabled",
                        "value": enabled,
                    })),
                ),
            );
        }
        RpcCommand::SetImageAutoResize {
            id,
            enabled,
            save_default,
        } => {
            let result = apply_image_auto_resize(
                session_reader.map(SessionReadHandle::image_auto_resize),
                enabled,
                save_default,
                events,
            )
            .await;
            send_response(response, image_auto_resize_response(id, result));
        }
        RpcCommand::ReloadWorkspaceResources { id } => send_failure(
            response,
            id,
            vanora_protocol::COMMAND_RELOAD_WORKSPACE_RESOURCES,
            "workspace resource reload requires an idle session",
        ),
        RpcCommand::Bash { id, .. } => send_failure(
            response,
            id,
            "bash",
            "cannot execute direct bash while the session is running; retry after it settles",
        ),
        RpcCommand::Compact {
            id,
            custom_instructions,
        } => {
            if pending_compaction.is_some() {
                send_failure(
                    response,
                    id,
                    "compact",
                    "a manual compaction is already pending",
                );
                return;
            }
            close_pending_interactions(pending, events, false);
            prompt_cancellation.cancel();
            *pending_compaction = Some(PendingManualCompaction {
                id,
                custom_instructions,
                response,
            });
        }
        command @ (RpcCommand::GetState { .. }
        | RpcCommand::GetMessages { .. }
        | RpcCommand::GetForkMessages { .. }
        | RpcCommand::GetEntries { .. }
        | RpcCommand::GetTree { .. }
        | RpcCommand::GetHtmlPreview { .. }
        | RpcCommand::GetLastAssistantText { .. }
        | RpcCommand::GetSessionStats { .. }
        | RpcCommand::GetCommands { .. }) => send_response(
            response,
            session_read_response(&command, session_reader, queue, events, None)
                .expect("matched session read command"),
        ),
        RpcCommand::NewSession { id, .. } => send_failure(
            response,
            id,
            "new_session",
            "new_session requires the server connection to switch workers",
        ),
        unsupported => send_failure(
            response,
            unsupported.id().map(str::to_owned),
            unsupported.command_name(),
            "this command is not implemented by the current headless runtime",
        ),
    }
}

pub(crate) fn capture_session_snapshot(
    reader: Option<&SessionReadHandle>,
    queue: &AgentQueueHandle,
    events: &SessionEventHub,
    recent_limit: Option<NonZeroUsize>,
) -> Result<SessionSnapshotResponse> {
    // Persistent writes and cursor-bearing events originate in this worker.
    // Its other futures cannot advance while this synchronous read runs.
    // Pending interactions are cursorless and sent separately on attach.
    let reader = reader.context("session snapshot requires a persistent session")?;
    let (snapshot, recent_history) = match recent_limit {
        Some(limit) => {
            let (snapshot, older_before) =
                reader.load_recent_active(limit, session_history::TARGET_PAGE_BYTES)?;
            (
                snapshot,
                Some(SessionRecentHistory {
                    older_before: older_before.map(|id| id.to_string()),
                }),
            )
        }
        // The response carries state and entries only, so the messages and
        // statistics of a full projection would be built and discarded.
        None => (reader.load_state_with_entries()?, None),
    };
    let queue = queue.snapshot();
    events.publish_queue_state(queue_status_from_snapshot(&queue));
    let activity = events.snapshot_activity();
    let state = session_state_from_snapshot(
        &snapshot,
        Some(&queue),
        activity.active_bash.is_some(),
        activity.active_compaction.is_some(),
        activity.model_speed,
        reader.image_auto_resize().enabled(),
        (activity.permission_preset, activity.permission),
        events.participants(),
    );
    Ok(SessionSnapshotResponse {
        protocol_version: PROTOCOL_VERSION,
        cursor: activity.cursor,
        state,
        entries: GetEntriesResult {
            entries: snapshot
                .entries
                .into_iter()
                .map(|entry| SessionHistoryFormat::VanoraWebSocket.encode_entry(entry))
                .collect(),
            leaf_id: snapshot.active_leaf,
        },
        active_run: activity.active_run,
        last_run: activity.last_run,
        active_bash: activity.active_bash,
        last_bash: activity.last_bash,
        active_compaction: activity.active_compaction,
        last_compaction: activity.last_compaction,
        recent_history,
    })
}

/// Counts, modes, and running state of one queue read, so a session state never
/// pairs counts with texts from a different queue moment.
fn queue_status_from_snapshot(snapshot: &AgentQueueSnapshot) -> AgentQueueStatus {
    AgentQueueStatus {
        running: snapshot.running,
        steering_count: snapshot.steering.len(),
        follow_up_count: snapshot.follow_up.len(),
        steering_mode: snapshot.steering_mode,
        follow_up_mode: snapshot.follow_up_mode,
    }
}

async fn replace_model_scope(
    agent: &mut AgentSession,
    snapshot: &mut RpcModelSnapshot,
    events: &SessionEventHub,
    models: Vec<vanora_protocol::RpcScopedModel>,
    save_default: bool,
) -> Result<()> {
    if replace_session_model_scope(
        agent,
        snapshot.models.as_ref(),
        &models,
        save_default,
        snapshot.model_scope_defaults.as_ref(),
    )
    .await?
    {
        snapshot.scoped_models = models;
        let _ = events.publish(RpcOutputRecord::Event(model_scope_changed_event(
            &snapshot.scoped_models,
        )));
    }
    Ok(())
}

async fn apply_image_auto_resize(
    control: Option<&vanora_core::ImageAutoResizeHandle>,
    enabled: bool,
    save_default: bool,
    events: &SessionEventHub,
) -> Result<()> {
    let control = control.context("image resizing requires a live session")?;
    let changed = if save_default {
        let control = control.clone();
        tokio::task::spawn_blocking(move || control.set(enabled, true)).await??
    } else {
        control.set(enabled, false)?
    };
    if changed {
        events.publish_image_auto_resize(enabled);
    }
    Ok(())
}

fn image_auto_resize_response(id: Option<String>, result: Result<()>) -> RpcResponse {
    let command = vanora_protocol::COMMAND_SET_IMAGE_AUTO_RESIZE;
    match result {
        Ok(()) => RpcResponse::success(id, command, None),
        Err(error) => RpcResponse::failure(id, command, format!("{error:#}")),
    }
}

#[allow(clippy::too_many_arguments)]
fn session_state_from_snapshot(
    snapshot: &SessionReadSnapshot,
    queue: Option<&AgentQueueSnapshot>,
    bash_running: bool,
    compacting: bool,
    model_speed: vanora_core::ModelSpeed,
    auto_resize_images: bool,
    permissions: (
        Option<vanora_protocol::PermissionPreset>,
        Option<vanora_protocol::PermissionSettings>,
    ),
    participants: Vec<vanora_protocol::SessionParticipant>,
) -> RpcSessionState {
    let (permission_preset, permission) = permissions;
    let queue_status = queue.map(queue_status_from_snapshot);
    RpcSessionState {
        session_id: snapshot.session_id.map(|session_id| session_id.to_string()),
        session_name: snapshot.session_name.clone(),
        model: snapshot.model.clone().map(|model| {
            let mut model = public_model_info(model);
            if let Some(model) = model.as_object_mut() {
                model.insert("modelSpeed".to_owned(), json!(model_speed.as_str()));
            }
            model
        }),
        message_count: snapshot.message_count,
        is_busy: queue_status.map(|status| session_is_busy(status, bash_running, compacting)),
        is_bash_running: queue_status.map(|_| bash_running),
        is_compacting: queue_status.map(|_| compacting),
        pending_message_count: queue_status
            .map(|status| status.steering_count.saturating_add(status.follow_up_count)),
        pending_steering_count: queue_status.map(|status| status.steering_count),
        pending_follow_up_count: queue_status.map(|status| status.follow_up_count),
        pending_steering: queue.map(|queue| queue.steering.clone()),
        pending_follow_up: queue.map(|queue| queue.follow_up.clone()),
        steering_mode: queue_status.map(|status| rpc_queue_mode(status.steering_mode)),
        follow_up_mode: queue_status.map(|status| rpc_queue_mode(status.follow_up_mode)),
        thinking_level: rpc_thinking_level(snapshot.thinking_selection),
        auto_compaction_enabled: snapshot.auto_compaction_enabled,
        auto_retry_enabled: snapshot.auto_retry_enabled,
        auto_resize_images: Some(auto_resize_images),
        goal: snapshot.goal.clone(),
        todos: snapshot.todos.clone(),
        plan: snapshot.plan.clone(),
        permission_preset,
        permission,
        participants: (!participants.is_empty()).then_some(participants),
    }
}

pub(crate) fn session_is_busy(
    queue: AgentQueueStatus,
    bash_running: bool,
    compacting: bool,
) -> bool {
    bash_running
        || compacting
        || queue.running
        || queue.steering_count > 0
        || queue.follow_up_count > 0
}

fn session_read_response(
    command: &RpcCommand,
    reader: Option<&SessionReadHandle>,
    queue: &AgentQueueHandle,
    events: &SessionEventHub,
    context_usage: Option<serde_json::Value>,
) -> Option<RpcResponse> {
    let (id, command_name, result) = match command {
        RpcCommand::GetCommands { id } => (
            id.clone(),
            "get_commands",
            Ok(queue.prompt_command_metadata(false)),
        ),
        RpcCommand::GetState { id } => (
            id.clone(),
            "get_state",
            session_read_with_handle(reader, |reader| {
                let snapshot = reader.load_state()?;
                let queue = queue.snapshot();
                events.publish_queue_state(queue_status_from_snapshot(&queue));
                let permissions = events.permissions();
                Ok(serde_json::to_value(session_state_from_snapshot(
                    &snapshot,
                    Some(&queue),
                    events.is_bash_running(),
                    events.is_compacting(),
                    events.model_speed(),
                    reader.image_auto_resize().enabled(),
                    permissions,
                    events.participants(),
                ))?)
            }),
        ),
        _ => {
            return session_history_response(
                command,
                reader,
                context_usage,
                SessionHistoryFormat::VanoraWebSocket,
            );
        }
    };
    Some(match result {
        Ok(data) => RpcResponse::success(id, command_name, Some(data)),
        Err(error) => RpcResponse::failure(id, command_name, format!("{error:#}")),
    })
}

fn session_read_with_handle(
    reader: Option<&SessionReadHandle>,
    build: impl FnOnce(&SessionReadHandle) -> Result<serde_json::Value>,
) -> Result<serde_json::Value> {
    let reader =
        reader.ok_or_else(|| anyhow::anyhow!("session history requires a persistent session"))?;
    build(reader)
}

#[cfg(test)]
mod permission_preset_tests {
    use super::*;

    #[test]
    fn running_worker_does_not_defer_permission_changes() {
        let commands = [
            RpcCommand::SetPermissionPreset {
                id: Some("preset".to_owned()),
                preset: vanora_protocol::PermissionPreset::ReadOnly,
            },
            RpcCommand::SetPermissions {
                id: Some("axes".to_owned()),
                preset: None,
                sandbox_mode: None,
                approval_policy: None,
                auto_review: Some(false),
            },
        ];
        let mut deferred = VecDeque::new();
        for command in commands {
            let (response, _reply) = oneshot::channel();
            let request = WorkerRpcRequest {
                record: RpcInputRecord::Command(command),
                response,
                host_coordination: None,
                desktop_connection: None,
                auth: WorkerRequestAuth::default(),
            };
            assert!(defer_runtime_request(request, &mut deferred).is_some());
        }
        assert!(deferred.is_empty());
    }

    #[test]
    fn preset_commands_reject_the_custom_label() {
        let error = permission_preset_from_command(vanora_protocol::PermissionPreset::Custom)
            .expect_err("custom carries no permission bundle");
        let message = format!("{error:#}");
        assert!(message.contains("set_permissions"), "{message}");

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
            assert_eq!(
                permission_preset_from_command(rpc).expect("a bundle preset maps"),
                core
            );
        }
    }

    #[test]
    fn export_html_validation_enforces_readonly_and_html_extension() {
        assert!(validate_export_html_request(None, false).is_ok());
        assert!(validate_export_html_request(Some("report.html"), false).is_ok());
        assert!(validate_export_html_request(Some("REPORT.HTML"), false).is_ok());
        assert!(validate_export_html_request(Some("nested/page.htm"), false).is_ok());
        assert!(validate_export_html_request(Some("nested/page.HtM"), false).is_ok());

        for bad in [
            "",
            "   ",
            "script.sh",
            "notes.txt",
            ".bashrc",
            ".html",
            "report.html.txt",
            "dir.html/",
            "dir.html\\",
            "report.html ",
        ] {
            assert!(
                validate_export_html_request(Some(bad), false).is_err(),
                "path {bad:?} must be rejected"
            );
        }

        assert!(validate_export_html_request(None, true).is_err());
        assert!(validate_export_html_request(Some("report.html"), true).is_err());
    }

    #[test]
    fn custom_permission_preset_preserves_existing_axes() {
        let current = vanora_core::permissions::PermissionAxes {
            sandbox_mode: vanora_core::permissions::SandboxMode::ReadOnly,
            approval: vanora_core::permissions::ApprovalPolicy::Never,
            auto_review: false,
        };
        let updated = updated_permission_axes(
            current,
            Some(vanora_protocol::PermissionPreset::Custom),
            None,
            None,
            Some(true),
        );
        assert_eq!(updated.sandbox_mode, current.sandbox_mode);
        assert_eq!(updated.approval, current.approval);
        assert!(updated.auto_review);
    }
}
