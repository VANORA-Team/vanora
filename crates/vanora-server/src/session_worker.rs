//! The per-session command loop that owns one `AgentSession`.

use anyhow::Result;
use serde::Serialize;
use serde_json::json;
use std::{collections::hash_map::Entry, num::NonZeroUsize, sync::Arc, sync::Mutex};
use tokio::{sync::Semaphore, sync::mpsc, sync::oneshot, sync::watch};
use uuid::Uuid;
use vanora_core::{
    AgentEvent, AgentQueueHandle, AgentQueueSnapshot, AgentQueueStatus, AgentSession,
    BashControlHandle, CancellationToken, InteractionClient, InteractionEvent,
    InteractionIdAllocator, InteractionKind, InteractionReceiver, InteractionRequest,
    InteractionResponse as CoreInteractionResponse, ManualCompactionResult, ModelCycleDirection,
    PromptBehavior, QueueMode, RawImageContent, RetryControlHandle, SessionNameHandle,
    SessionReadHandle, SessionReadSnapshot, SessionTreeOrder, ThinkingLevel, ThinkingSelection,
    parse_image_contents, pi_events::PiJsonEventMapper, pi_iso_timestamp,
};
use vanora_protocol::{
    CompactResult, ForkMessage, GetEntriesResult, GetForkMessagesResult,
    GetLastAssistantTextResult, GetMessagesResult, GetSessionStatsResult, GetTreeResult,
    InteractionKind as ProtocolInteractionKind, InteractionReplyStatus, InteractionRequestMessage,
    InteractionRequestType, InteractionResolvedMessage, InteractionResolvedType,
    InteractionResponse as ProtocolInteractionResponse, MAX_RPC_TREE_JSON_DEPTH,
    MAX_SESSION_HISTORY_PAGE_ENTRIES, PROTOCOL_VERSION, RpcCommand, RpcCycleDirection,
    RpcInputRecord, RpcOutputRecord, RpcQueueMode, RpcResponse, RpcSessionState, RpcThinkingLevel,
    SessionBashSummary, SessionRecentHistory, SessionRunOutcome, SessionRunSummary,
    SessionSettingChange, SessionSnapshotResponse, SessionStatsTokens, StreamingBehavior,
};

use crate::compaction_activity::CompactionEvents;
use crate::sessions::{
    AbortResponses, ActivityUpdate, PendingInteraction, PendingInteractionRouter,
    PendingInteractionState, PendingInteractions, SessionEventHub, WorkerRequest, WorkerRpcRequest,
};
use crate::sync::{mutex_lock, read_lock, write_lock};

use crate::active_bash;
use crate::session_history;

use anyhow::Context;

const RPC_ACTIVITY_ID_BYTES: usize = 1024;
const BASH_ACTIVITY_ERROR_BYTES: usize = 8 * 1024;

#[derive(Default)]
struct RpcModelSnapshot {
    models: Option<std::result::Result<Vec<serde_json::Value>, String>>,
    thinking_levels: Option<std::result::Result<Vec<String>, String>>,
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

/// Remove server-side provider configuration from model data sent to remote
/// clients. These fields are enough for session display and model controls.
fn public_model_info(model: serde_json::Value) -> serde_json::Value {
    const PUBLIC_FIELDS: &[&str] = &[
        "provider",
        "id",
        "name",
        "api",
        "modelSpeed",
        "supportsFast",
        "reasoning",
        "thinkingLevelMap",
        "input",
        "contextWindow",
        "maxTokens",
        "cost",
        "promptCache",
        "inputLimits",
    ];

    let Some(object) = model.as_object() else {
        return serde_json::Value::Null;
    };
    let mut public = serde_json::Map::new();
    for field in PUBLIC_FIELDS {
        if let Some(value) = object.get(*field) {
            public.insert((*field).to_owned(), value.clone());
        }
    }
    serde_json::Value::Object(public)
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
    let kind = match request.kind() {
        InteractionKind::Question { question, choices } => ProtocolInteractionKind::Question {
            question: question.clone(),
            choices: choices.clone(),
        },
        InteractionKind::Permission { tool_name, input } => ProtocolInteractionKind::Permission {
            tool_name: tool_name.clone(),
            input: input.clone(),
        },
        InteractionKind::PlanApproval { plan } => {
            ProtocolInteractionKind::PlanApproval { plan: plan.clone() }
        }
    };
    let mut pending = mutex_lock(pending);
    if pending.closed {
        return;
    }
    let record = InteractionRequestMessage {
        message_type: InteractionRequestType::Request,
        id,
        kind,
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
    response: ProtocolInteractionResponse,
    pending: &PendingInteractions,
    events: &SessionEventHub,
) -> InteractionReplyStatus {
    let response = match response {
        ProtocolInteractionResponse::Answer(answer) => CoreInteractionResponse::Answer(answer),
        ProtocolInteractionResponse::Permission(decision) => {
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
        ProtocolInteractionResponse::Plan(decision) => {
            CoreInteractionResponse::Plan(match decision {
                vanora_protocol::PlanDecision::Execute => vanora_core::PlanDecision::Execute,
                vanora_protocol::PlanDecision::KeepPlanning => {
                    vanora_core::PlanDecision::KeepPlanning
                }
                vanora_protocol::PlanDecision::Deny => vanora_core::PlanDecision::Deny,
            })
        }
    };
    let mut pending = mutex_lock(pending);
    let Entry::Occupied(entry) = pending.requests.entry(interaction_id) else {
        return InteractionReplyStatus::NotPending;
    };
    if entry.get().request.validate_response(&response).is_err() {
        return InteractionReplyStatus::WrongKind;
    }
    let status = if entry.remove().request.respond(response).is_ok() {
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
    status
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

fn close_pending_interactions(pending: &PendingInteractions, events: &SessionEventHub) {
    let mut pending = mutex_lock(pending);
    pending.closed = true;
    for id in pending.requests.keys().copied().collect::<Vec<_>>() {
        let _ = events.publish(RpcOutputRecord::InteractionResolved(
            InteractionResolvedMessage {
                message_type: InteractionResolvedType::Resolved,
                id,
            },
        ));
    }
    pending.requests.clear();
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

pub(crate) async fn run_worker(
    mut agent: AgentSession,
    mut commands: mpsc::Receiver<WorkerRequest>,
    events: SessionEventHub,
    pending: PendingInteractionRouter,
    mut shutdown: watch::Receiver<bool>,
    operation_gate: Arc<Semaphore>,
) {
    let mut model_snapshot = RpcModelSnapshot::default();
    model_snapshot.refresh(&agent).await;
    let queue = agent.queue_handle();
    let retry_control = agent.retry_control_handle();
    let bash_control = agent.bash_control_handle();
    let session_name = agent.session_name_control_handle();
    let session_reader = agent.session_read_handle();
    let interaction_ids = InteractionIdAllocator::for_remote(Uuid::new_v4().as_u128() as u64);
    loop {
        let request = tokio::select! {
            biased;
            _ = wait_for_worker_shutdown(&mut shutdown) => {
                queue.clear_queue();
                queue.abort();
                bash_control.abort_bash();
                commands.close();
                while let Some(request) = commands.recv().await {
                    reject_worker_request(request, "server is shutting down");
                }
                break;
            }
            request = commands.recv() => {
                let Some(request) = request else {
                    queue.clear_queue();
                    queue.abort();
                    bash_control.abort_bash();
                    break;
                };
                request
            }
        };
        let Some(request) = request.handle_snapshot(session_reader.as_ref(), &queue, &events)
        else {
            continue;
        };
        match request.record {
            RpcInputRecord::InteractionResponse(message) => {
                // Match stdio RPC behavior: stale interaction replies are
                // ignored once the prompt that issued them has settled.
                let _ = message;
                let _ = request.response.send(Ok(None));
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
            }
            RpcInputRecord::Command(RpcCommand::Prompt {
                id,
                message,
                images,
                ..
            }) => {
                let images = match parse_image_contents(&images) {
                    Ok(images) => images,
                    Err(error) => {
                        send_failure(request.response, id, "prompt", format!("{error:#}"));
                        continue;
                    }
                };
                let pending_compaction = run_prompt(RunPromptParams {
                    agent: &mut agent,
                    queue: &queue,
                    prompt: message,
                    images,
                    id,
                    response: request.response,
                    commands: &mut commands,
                    events: &events,
                    pending_router: &pending,
                    interaction_ids: &interaction_ids,
                    session_reader: session_reader.as_ref(),
                    retry_control: &retry_control,
                    session_name: &session_name,
                    shutdown: &mut shutdown,
                    operation_gate: &operation_gate,
                    model_snapshot: &model_snapshot,
                })
                .await;
                if let Some(pending) = pending_compaction {
                    if *shutdown.borrow() {
                        send_failure(
                            pending.response,
                            pending.id,
                            "compact",
                            "server is shutting down",
                        );
                    } else {
                        run_compact(RunCompactParams {
                            agent: &mut agent,
                            queue: &queue,
                            id: pending.id,
                            custom_instructions: pending.custom_instructions,
                            response: pending.response,
                            commands: &mut commands,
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
            RpcInputRecord::Command(command) => {
                if let RpcCommand::Compact {
                    id,
                    custom_instructions,
                } = command
                {
                    run_compact(RunCompactParams {
                        agent: &mut agent,
                        queue: &queue,
                        id,
                        custom_instructions,
                        response: request.response,
                        commands: &mut commands,
                        events: &events,
                        session_reader: session_reader.as_ref(),
                        session_name: &session_name,
                        shutdown: &mut shutdown,
                        operation_gate: &operation_gate,
                        model_snapshot: &model_snapshot,
                    })
                    .await;
                } else {
                    let _operation_guard = operation_gate
                        .acquire()
                        .await
                        .expect("operation gate is never closed");
                    let starts_goal = matches!(&command, RpcCommand::SetGoal { .. });
                    let response = handle_idle_command(
                        command,
                        &mut agent,
                        &queue,
                        session_reader.as_ref(),
                        &events,
                        &mut model_snapshot,
                    )
                    .await;
                    events.publish_queue_state(queue.status());
                    let _ = request.response.send(response);
                    drop(_operation_guard);
                    // Codex starts a continuation as soon as a goal becomes
                    // active, without waiting for the next user message.
                    if starts_goal && agent.goal_state().active().is_some() {
                        run_goal_continuation(RunGoalParams {
                            agent: &mut agent,
                            queue: &queue,
                            events: &events,
                            pending_router: &pending,
                            interaction_ids: &interaction_ids,
                            shutdown: &mut shutdown,
                            operation_gate: &operation_gate,
                        })
                        .await;
                    }
                }
            }
        }
    }
    queue.abort();
    queue.wait_for_idle().await;
    close_pending_interactions(&Arc::clone(&read_lock(&pending)), &events);
    agent.clear_interaction_client();
}

struct RunBashParams<'a> {
    agent: &'a mut AgentSession,
    id: Option<String>,
    command: String,
    exclude_from_context: bool,
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    commands: &'a mut mpsc::Receiver<WorkerRequest>,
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
        events,
        session_reader,
        queue,
        bash_control,
        session_name,
        shutdown,
        operation_gate,
        model_snapshot,
    } = params;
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
                    let Some(request) = request.handle_snapshot(session_reader, queue, events) else {
                        continue;
                    };
                    match request.record {
                        RpcInputRecord::InteractionResponse(_) => {
                            let _ = request.response.send(Ok(None));
                        }
                        RpcInputRecord::Command(RpcCommand::AbortBash { id }) => {
                            bash_control.abort_bash();
                            send_response(request.response, RpcResponse::success(id, "abort_bash", None));
                        }
                        RpcInputRecord::Command(RpcCommand::ReplyInteraction { id, interaction_id, .. }) => send_response(
                            request.response,
                            RpcResponse::interaction_reply(id, interaction_id, InteractionReplyStatus::NotPending),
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
                            );
                        }
                        RpcInputRecord::Command(command @ (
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
        events,
        session_reader,
        session_name,
        shutdown,
        operation_gate,
        model_snapshot,
    } = params;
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
    let compact_future = agent.compact_with_events(custom_instructions.as_deref(), &mut sink);
    tokio::pin!(compact_future);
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
                let Some(request) = request.handle_snapshot(session_reader, queue, events) else {
                    continue;
                };
                match request.record {
                    RpcInputRecord::InteractionResponse(_) => {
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
                    RpcInputRecord::Command(RpcCommand::ReplyInteraction { id, interaction_id, .. }) => send_response(
                        request.response,
                        RpcResponse::interaction_reply(id, interaction_id, InteractionReplyStatus::NotPending),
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
                        );
                    }
                    RpcInputRecord::Command(command @ (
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

fn send_export_html_response(
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    id: Option<String>,
    output_path: Option<&str>,
    reader: Option<&SessionReadHandle>,
) {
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

fn rpc_permission_preset(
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

fn rpc_permission_settings(
    axes: vanora_core::permissions::PermissionAxes,
) -> vanora_protocol::PermissionSettings {
    vanora_protocol::PermissionSettings {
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
) -> anyhow::Result<()> {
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
            let disposition = match queue.steer_with_raw_images(message, images).await {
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
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => {
                    return Ok(Some(failure(id, "follow_up", format!("{error:#}"))));
                }
            };
            let disposition = match queue.follow_up_with_raw_images(message, images).await {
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
        command @ (RpcCommand::GetAvailableModels { .. }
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
        RpcCommand::SetGoal { id, input } => match agent.apply_goal_action(&input) {
            Ok(result) => {
                emit_goal_todo_state_changed(events, agent.goal_state(), agent.todo_state());
                Ok(Some(success(id, "set_goal", Some(json!(result)))))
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
                goal: serde_json::to_value(agent.goal_state())
                    .map_err(|error| format!("serialize session state: {error}"))?,
                todos: serde_json::to_value(agent.todo_state())
                    .map_err(|error| format!("serialize TODO state: {error}"))?,
                plan: serde_json::to_value(agent.plan_state())
                    .map_err(|error| format!("serialize plan state: {error}"))?,
                permission_preset: Some(rpc_permission_preset(agent.permission_preset())),
                permission: Some(rpc_permission_settings(agent.permission_axes())),
            };
            let data = serde_json::to_value(state)
                .map_err(|error| format!("serialize session state: {error}"))?;
            Ok(Some(success(id, "get_state", Some(data))))
        }
        command @ (RpcCommand::GetMessages { .. }
        | RpcCommand::GetForkMessages { .. }
        | RpcCommand::GetEntries { .. }
        | RpcCommand::GetTree { .. }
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

struct RunGoalParams<'a> {
    agent: &'a mut AgentSession,
    queue: &'a AgentQueueHandle,
    events: &'a SessionEventHub,
    pending_router: &'a PendingInteractionRouter,
    interaction_ids: &'a InteractionIdAllocator,
    shutdown: &'a mut watch::Receiver<bool>,
    operation_gate: &'a Arc<Semaphore>,
}

/// Run one automatic goal turn for an idle session.
///
/// Mirrors the prompt path's run bookkeeping and interaction plumbing without an
/// RPC response: the continuation is a developer turn, not a user prompt.
async fn run_goal_continuation(params: RunGoalParams<'_>) {
    let RunGoalParams {
        agent,
        queue,
        events,
        pending_router,
        interaction_ids,
        shutdown,
        operation_gate,
    } = params;
    let _operation_guard = operation_gate
        .acquire()
        .await
        .expect("operation gate is never closed");
    let run_id = Uuid::new_v4().to_string();
    if events.begin_run(&run_id, None).await.is_err() {
        return;
    }
    let pending = Arc::new(Mutex::new(PendingInteractionState::default()));
    *write_lock(pending_router) = Arc::clone(&pending);
    let (interaction_client, interaction_receiver) =
        InteractionClient::channel_with_allocator(interaction_ids.clone());
    agent.set_interaction_client(interaction_client);
    let interaction_task = tokio::spawn(forward_interactions(
        interaction_receiver,
        events.clone(),
        Arc::clone(&pending),
    ));

    let cancellation = CancellationToken::new();
    let mut outcome = SessionRunOutcome::Completed;
    let result = {
        let mut compaction = CompactionEvents::default();
        let mut mapper = PiJsonEventMapper::default();
        let mut sink = |event: AgentEvent| -> Result<()> {
            match &event {
                AgentEvent::TurnEnd { stop_reason, .. } => {
                    outcome = match stop_reason.as_deref() {
                        Some("error") => SessionRunOutcome::Failed,
                        Some("aborted") => SessionRunOutcome::Aborted,
                        _ => SessionRunOutcome::Completed,
                    };
                }
                AgentEvent::AgentSettled { aborted: true } => {
                    outcome = SessionRunOutcome::Aborted;
                }
                _ => {}
            }
            emit_prompt_event(events, None, &run_id, &mut compaction, &mut mapper, event)
        };
        let future = agent.continue_goal(&cancellation, &mut sink);
        tokio::pin!(future);
        let mut shutdown_open = true;
        loop {
            tokio::select! {
                biased;
                result = &mut future => break result,
                _ = wait_for_worker_shutdown(shutdown), if shutdown_open => {
                    shutdown_open = false;
                    queue.clear_queue();
                    cancellation.cancel();
                }
            }
        }
    };

    let succeeded = result.is_ok();
    let error = result.as_ref().err().map(|error| format!("{error:#}"));
    agent.clear_interaction_client();
    interaction_task.abort();
    close_pending_interactions(&pending, events);
    queue.wait_for_idle().await;
    events.publish_queue_state(queue.status());
    let _ = events
        .settle_run(
            SessionRunSummary { run_id, outcome },
            None,
            succeeded,
            error,
        )
        .await;
}

struct RunPromptParams<'a> {
    agent: &'a mut AgentSession,
    queue: &'a AgentQueueHandle,
    prompt: String,
    images: Vec<RawImageContent>,
    id: Option<String>,
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    commands: &'a mut mpsc::Receiver<WorkerRequest>,
    events: &'a SessionEventHub,
    pending_router: &'a PendingInteractionRouter,
    interaction_ids: &'a InteractionIdAllocator,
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

async fn run_prompt(params: RunPromptParams<'_>) -> Option<PendingManualCompaction> {
    let RunPromptParams {
        agent,
        queue,
        prompt,
        images,
        id,
        response,
        commands,
        events,
        pending_router,
        interaction_ids,
        session_reader,
        retry_control,
        session_name,
        shutdown,
        operation_gate,
        model_snapshot,
    } = params;
    let _operation_guard = operation_gate
        .acquire()
        .await
        .expect("operation gate is never closed");
    let run_id = Uuid::new_v4().to_string();
    if let Err(error) = events.begin_run(&run_id, id.as_deref()).await {
        send_failure(
            response,
            id,
            "prompt",
            format!("record prompt run start: {error:#}"),
        );
        return None;
    }
    let pending = Arc::new(Mutex::new(PendingInteractionState::default()));
    *write_lock(pending_router) = Arc::clone(&pending);
    let (interaction_client, interaction_receiver) =
        InteractionClient::channel_with_allocator(interaction_ids.clone());
    agent.set_interaction_client(interaction_client);
    let pending_switch = agent.pending_switch_handle();
    let interaction_task = tokio::spawn(forward_interactions(
        interaction_receiver,
        events.clone(),
        Arc::clone(&pending),
    ));
    {
        let mut state = mutex_lock(&pending);
        state.closed = false;
        state.requests.clear();
    }

    let mut response = Some(response);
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

    let result = {
        // Image normalization starts before core registers the token with the queue.
        let prompt_cancellation = CancellationToken::new();
        let prompt_future = agent.prompt_with_raw_images_with_cancel(
            prompt,
            images,
            &prompt_cancellation,
            &mut sink,
        );
        tokio::pin!(prompt_future);
        let mut commands_open = true;
        let mut shutdown_open = true;
        loop {
            tokio::select! {
                biased;
                result = &mut prompt_future => break result,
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
                    let Some(WorkerRpcRequest { record, response }) =
                        request.handle_snapshot(session_reader, queue, events) else {
                            continue;
                        };
                    match record {
                        RpcInputRecord::InteractionResponse(message) => {
                            resolve_interaction(message.id, message.response, &pending, events);
                            let _ = response.send(Ok(None));
                        }
                        RpcInputRecord::Command(command) => {
                            handle_running_command(HandleRunningCommandParams {
                                response,
                                command,
                                queue,
                                prompt_cancellation: &prompt_cancellation,
                                pending: &pending,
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
    let prompt_succeeded = result.is_ok();
    let settled_error = result.as_ref().err().map(|error| format!("{error:#}"));
    let settled_prompt_id = id.clone();
    drop(sink);
    if !prompt_succeeded {
        outcome = SessionRunOutcome::Failed;
    }
    agent.clear_interaction_client();
    interaction_task.abort();
    close_pending_interactions(&pending, events);

    if let Some(response) = response.take() {
        match result {
            Ok(()) => send_response(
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
    events.publish_queue_state(queue.status());
    let _ = events
        .settle_run(
            SessionRunSummary { run_id, outcome },
            settled_prompt_id,
            prompt_succeeded,
            settled_error,
        )
        .await;
    for (id, response) in abort_responses {
        send_response(response, RpcResponse::success(id, "abort", None));
    }
    pending_compaction
}

struct HandleRunningCommandParams<'a> {
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    command: RpcCommand,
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
        response,
        command,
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
                .prompt_with_raw_images(message, images, behavior)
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
            let disposition = match queue.steer_with_raw_images(message, images).await {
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
        } => {
            let images = match parse_image_contents(&images) {
                Ok(images) => images,
                Err(error) => {
                    send_failure(response, id, "follow_up", format!("{error:#}"));
                    return;
                }
            };
            let disposition = match queue.follow_up_with_raw_images(message, images).await {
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
            close_pending_interactions(pending, events);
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
            let status = resolve_interaction(interaction_id, decision, pending, events);
            send_response(
                response,
                RpcResponse::interaction_reply(id, interaction_id, status),
            );
        }
        RpcCommand::SetSessionName { id, name } => match session_name.set(&name) {
            Ok(()) => {
                emit_session_info_changed(events, session_name.get());
                send_response(response, RpcResponse::success(id, "set_session_name", None));
            }
            Err(error) => send_failure(response, id, "set_session_name", format!("{error:#}")),
        },
        RpcCommand::SetGoal { id, .. } => send_failure(
            response,
            id,
            "set_goal",
            "goal changes are unavailable while a turn is running; wait for it to finish"
                .to_owned(),
        ),
        RpcCommand::SetPlan { id, .. } => send_failure(
            response,
            id,
            "set_plan",
            "plan changes are unavailable while a turn is running; wait for it to finish"
                .to_owned(),
        ),
        RpcCommand::SetPermissionPreset { id, .. } => send_failure(
            response,
            id,
            "set_permission_preset",
            "permission changes are unavailable while a turn is running; wait for it to finish"
                .to_owned(),
        ),
        RpcCommand::SetPermissions { id, .. } => send_failure(
            response,
            id,
            "set_permissions",
            "permission changes are unavailable while a turn is running; wait for it to finish"
                .to_owned(),
        ),
        RpcCommand::ExportHtml { id, output_path } => {
            send_export_html_response(response, id, output_path.as_deref(), session_reader)
        }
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
            close_pending_interactions(pending, events);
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
    );
    Ok(SessionSnapshotResponse {
        protocol_version: PROTOCOL_VERSION,
        cursor: activity.cursor,
        state,
        entries: GetEntriesResult {
            entries: snapshot
                .entries
                .into_iter()
                .map(into_pi_compatible_session_entry)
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

fn session_state_from_snapshot(
    snapshot: &SessionReadSnapshot,
    queue: Option<&AgentQueueSnapshot>,
    bash_running: bool,
    compacting: bool,
    model_speed: vanora_core::ModelSpeed,
) -> RpcSessionState {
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
        goal: snapshot.goal.clone(),
        todos: snapshot.todos.clone(),
        plan: snapshot.plan.clone(),
        permission_preset: None,
        permission: None,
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
                Ok(serde_json::to_value(session_state_from_snapshot(
                    &snapshot,
                    Some(&queue),
                    events.is_bash_running(),
                    events.is_compacting(),
                    events.model_speed(),
                ))?)
            }),
        ),
        RpcCommand::GetMessages { id, limit } => (
            id.clone(),
            "get_messages",
            session_read_with_handle(reader, |reader| {
                let limit = *limit;
                let (messages, older_before) = match limit {
                    Some(limit) => {
                        let limit = NonZeroUsize::new(limit)
                            .filter(|limit| limit.get() <= MAX_SESSION_HISTORY_PAGE_ENTRIES)
                            .with_context(|| {
                                format!(
                                    "get_messages limit must be between 1 and {MAX_SESSION_HISTORY_PAGE_ENTRIES}"
                                )
                            })?;
                        let (snapshot, older_before) =
                            reader.load_recent_active(limit, session_history::TARGET_PAGE_BYTES)?;
                        (snapshot.messages, older_before.map(|id| id.to_string()))
                    }
                    None => (reader.load_flat()?.messages, None),
                };
                Ok(serde_json::to_value(GetMessagesResult {
                    messages,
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
                    .into_iter()
                    .map(into_pi_compatible_session_entry)
                    .collect();
                Ok(serde_json::to_value(GetEntriesResult { entries, leaf_id })?)
            }),
        ),
        RpcCommand::GetTree { id } => (
            id.clone(),
            "get_tree",
            session_read_value(reader, |snapshot| {
                Ok(serde_json::to_value(GetTreeResult {
                    tree: snapshot.nested_tree(
                        SessionTreeOrder::Append,
                        MAX_RPC_TREE_JSON_DEPTH,
                        pi_compatible_session_entry,
                    )?,
                    leaf_id: snapshot.active_leaf,
                })?)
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
                Ok(serde_json::to_value(GetSessionStatsResult {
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
                })?)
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
    let reader =
        reader.ok_or_else(|| anyhow::anyhow!("session history requires a persistent session"))?;
    build(reader.load_flat()?)
}

fn session_read_with_handle(
    reader: Option<&SessionReadHandle>,
    build: impl FnOnce(&SessionReadHandle) -> Result<serde_json::Value>,
) -> Result<serde_json::Value> {
    let reader =
        reader.ok_or_else(|| anyhow::anyhow!("session history requires a persistent session"))?;
    build(reader)
}

/// Add Pi's entry discriminator and fields to the server's otherwise
/// Vanora-shaped entry. Existing `kind`/`data` fields remain so protocol v4
/// clients can keep projecting the slot and tree.
pub(crate) fn pi_compatible_session_entry(entry: &serde_json::Value) -> serde_json::Value {
    into_pi_compatible_session_entry(entry.clone())
}

/// [`pi_compatible_session_entry`] for an entry the caller owns, which is
/// extended in place instead of being copied.
fn into_pi_compatible_session_entry(mut entry: serde_json::Value) -> serde_json::Value {
    // Only label, branch-summary, and compaction entries have Pi fields, and
    // every check happens before the entry is changed.
    let Some((entry_type, fields)) = SessionReadSnapshot::pi_entry_fields(&entry) else {
        return entry;
    };
    let Some(timestamp) = entry
        .get("created_at_ms")
        .and_then(serde_json::Value::as_u64)
        .and_then(pi_iso_timestamp)
    else {
        return entry;
    };
    let parent_id = entry
        .get("parent_id")
        .filter(|parent| !parent.is_null())
        .cloned();
    if let Some(object) = entry.as_object_mut() {
        object.insert("type".to_owned(), json!(entry_type));
        if let Some(parent_id) = parent_id {
            object.insert("parentId".to_owned(), parent_id);
        }
        object.insert("timestamp".to_owned(), json!(timestamp));
        for (key, value) in fields {
            object.insert(key.to_owned(), value);
        }
    }
    entry
}

#[cfg(test)]
mod permission_preset_tests {
    use super::*;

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
}
