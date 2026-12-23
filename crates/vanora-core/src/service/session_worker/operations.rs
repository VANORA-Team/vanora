//! Direct Bash and manual compaction operations owned by the session worker.

use std::{collections::VecDeque, sync::Arc};

use crate::protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse, SessionBashSummary,
};
use crate::runtime::{
    AgentEvent, AgentQueueHandle, AgentSession, BashControlHandle, BashExecutionResult,
    MultiUserContext, RpcBashExecutionHandle, SessionNameHandle, SessionPermissionControl,
    SessionReadHandle, SubagentControl, pi_events::PiJsonEventMapper,
};
use anyhow::Result;
use serde_json::json;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use uuid::Uuid;

use crate::service::{
    active_bash,
    compaction_activity::CompactionEvents,
    sessions::{
        AbortResponses, ActivityUpdate, PendingInteractions, SessionEventHub, WorkerRequest,
        WorkerRpcRequest,
    },
};

use super::{
    RPC_ACTIVITY_ID_BYTES, RpcModelSnapshot, answer_subagent_control, compact_result_value,
    defer_request, defer_runtime_request, emit, emit_compaction_event, emit_session_info_changed,
    handle_host_coordination_reply, handle_live_permissions, interaction_reply_response,
    model_read_response, resolve_interaction, send_export_html_response, send_failure,
    send_response, session_read_response, sync_agent_state, wait_for_worker_shutdown,
};

const BASH_ACTIVITY_ERROR_BYTES: usize = 8 * 1024;

/// Direct bash the way `vanora --mode rpc` has always run it: beside the
/// session rather than as one of its operations. A turn or compaction keeps
/// running and prompts keep arriving while the command runs. Its output
/// streams as `bash_execution_update` events, and its result joins the
/// conversation at the session's next safe boundary: a turn boundary, or the
/// worker's next idle moment, which records it before the reply.
#[derive(Clone)]
pub(super) struct DetachedBash {
    executor: RpcBashExecutionHandle,
    events: SessionEventHub,
    /// The worker's own request queue, held weakly so it still closes when
    /// the session's last handle goes away.
    finished: mpsc::WeakSender<WorkerRequest>,
}

impl DetachedBash {
    pub(super) fn new(
        executor: RpcBashExecutionHandle,
        events: SessionEventHub,
        finished: mpsc::WeakSender<WorkerRequest>,
    ) -> Self {
        Self {
            executor,
            events,
            finished,
        }
    }

    /// Stop every direct bash command of the session.
    pub(super) fn abort(&self) {
        self.executor.control.abort_bash();
    }

    pub(super) fn spawn(
        &self,
        id: Option<String>,
        command: String,
        exclude_from_context: bool,
        response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    ) {
        // Registered before it is spawned, so an abort or shutdown sees it.
        let task = self.executor.start(command, exclude_from_context);
        let events = self.events.clone();
        let finished = self.finished.clone();
        tokio::spawn(async move {
            let result = {
                let mut on_output = |delta: &str| -> Result<()> {
                    let mut event = json!({
                        "type": "bash_execution_update",
                        "delta": delta,
                    });
                    if let Some(id) = &id {
                        event["id"] = json!(id);
                    }
                    events.publish(RpcOutputRecord::Event(event))
                };
                task.execute_and_record(&mut on_output).await
            };
            drop(task);
            let reply = bash_reply(id, result);
            let Some(worker) = finished.upgrade() else {
                send_response(response, reply);
                return;
            };
            if let Err(mpsc::error::SendError(WorkerRequest::BashFinished { reply, response })) =
                worker
                    .send(WorkerRequest::BashFinished { reply, response })
                    .await
            {
                send_response(response, reply);
            }
        });
    }
}

fn bash_reply(id: Option<String>, result: Result<BashExecutionResult>) -> RpcResponse {
    match result {
        Ok(result) => match serde_json::to_value(result) {
            Ok(data) => RpcResponse::success(id, "bash", Some(data)),
            Err(error) => RpcResponse::failure(id, "bash", format!("serialize result: {error}")),
        },
        Err(error) => RpcResponse::failure(id, "bash", format!("{error:#}")),
    }
}

/// Record direct bash results that finished beside the session.
pub(super) fn record_finished_bash(agent: &mut AgentSession, events: &SessionEventHub) {
    let mut sink = |event| emit(events, event);
    if let Err(error) = agent.flush_rpc_bash_results(&mut sink) {
        log::warn!("vanora: could not record a direct bash result: {error:#}");
    }
}

pub(super) struct RunBashParams<'a> {
    pub(super) agent: &'a mut AgentSession,
    pub(super) id: Option<String>,
    pub(super) command: String,
    pub(super) exclude_from_context: bool,
    pub(super) response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    pub(super) commands: &'a mut mpsc::Receiver<WorkerRequest>,
    pub(super) deferred_runtime: &'a mut VecDeque<WorkerRpcRequest>,
    pub(super) pending: &'a PendingInteractions,
    pub(super) events: &'a SessionEventHub,
    pub(super) session_reader: Option<&'a SessionReadHandle>,
    pub(super) queue: &'a AgentQueueHandle,
    pub(super) bash_control: &'a BashControlHandle,
    pub(super) session_name: &'a SessionNameHandle,
    pub(super) shutdown: &'a mut watch::Receiver<bool>,
    pub(super) operation_gate: &'a Arc<Semaphore>,
    pub(super) model_snapshot: &'a RpcModelSnapshot,
}

pub(super) async fn run_bash(params: RunBashParams<'_>) {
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
                    let Some(request) = request.handle_snapshot(session_reader, queue, events, None)
                        .and_then(|request| handle_host_coordination_reply(request, pending, events))
                        .and_then(|request| answer_subagent_control(request, &subagent_control))
                        .and_then(|request| handle_live_permissions(request, &permission_control, events, session_reader))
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
                            model_read_response(
                                &command,
                                model_snapshot,
                                caller_auth.history_format,
                            )
                            .await
                                .or_else(|| {
                                    session_read_response(
                                        &command,
                                        session_reader,
                                        queue,
                                        events,
                                        None,
                                        caller_auth.history_format,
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
    let reply = bash_reply(id, result);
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

pub(super) struct RunCompactParams<'a> {
    pub(super) agent: &'a mut AgentSession,
    pub(super) queue: &'a AgentQueueHandle,
    pub(super) id: Option<String>,
    pub(super) custom_instructions: Option<String>,
    pub(super) response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    pub(super) commands: &'a mut mpsc::Receiver<WorkerRequest>,
    pub(super) deferred_runtime: &'a mut VecDeque<WorkerRpcRequest>,
    pub(super) pending: &'a PendingInteractions,
    pub(super) events: &'a SessionEventHub,
    pub(super) session_reader: Option<&'a SessionReadHandle>,
    pub(super) session_name: &'a SessionNameHandle,
    pub(super) shutdown: &'a mut watch::Receiver<bool>,
    pub(super) operation_gate: &'a Arc<Semaphore>,
    pub(super) model_snapshot: &'a RpcModelSnapshot,
    /// Direct bash beside the compaction, for a session that runs it so.
    pub(super) detached_bash: Option<DetachedBash>,
}

pub(super) async fn run_compact(params: RunCompactParams<'_>) {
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
        detached_bash,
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
    let mut mapper = PiJsonEventMapper::with_vanora_extensions();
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
    let (result, abort_responses) = serve_during(
        Box::pin(agent.compact_with_events(custom_instructions.as_deref(), &mut sink)),
        ServeParams {
            abort: || queue.abort(),
            refusal: Some(
                "cannot modify the session while compaction is running; retry after it settles",
            ),
            queue,
            commands,
            deferred_runtime,
            pending,
            events,
            session_reader,
            session_name,
            shutdown,
            model_snapshot,
            detached_bash,
            subagent_control: &subagent_control,
            permission_control: Some(&permission_control),
            multi_user: &multi_user,
        },
    )
    .await;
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

pub(super) struct ServeParams<'a, A> {
    /// Cancel the operation.
    pub(super) abort: A,
    /// How to refuse a command that changes the session. Without one, the
    /// command waits until the operation ended.
    pub(super) refusal: Option<&'static str>,
    pub(super) queue: &'a AgentQueueHandle,
    pub(super) commands: &'a mut mpsc::Receiver<WorkerRequest>,
    pub(super) deferred_runtime: &'a mut VecDeque<WorkerRpcRequest>,
    pub(super) pending: &'a PendingInteractions,
    pub(super) events: &'a SessionEventHub,
    pub(super) session_reader: Option<&'a SessionReadHandle>,
    pub(super) session_name: &'a SessionNameHandle,
    pub(super) shutdown: &'a mut watch::Receiver<bool>,
    pub(super) model_snapshot: &'a RpcModelSnapshot,
    /// Direct bash beside the operation, for a session that runs it so.
    pub(super) detached_bash: Option<DetachedBash>,
    pub(super) subagent_control: &'a SubagentControl,
    pub(super) permission_control: Option<&'a SessionPermissionControl>,
    pub(super) multi_user: &'a MultiUserContext,
}

/// Run an operation that asks the model on behalf of the idle session, and
/// serve the session's clients meanwhile. An abort or a shutdown cancels it.
/// Returns its result with the aborts to confirm once the client has it.
pub(super) async fn serve_during<T>(
    operation: impl Future<Output = T>,
    params: ServeParams<'_, impl Fn()>,
) -> (T, AbortResponses) {
    let ServeParams {
        abort,
        refusal,
        queue,
        commands,
        deferred_runtime,
        pending,
        events,
        session_reader,
        session_name,
        shutdown,
        model_snapshot,
        detached_bash,
        subagent_control,
        permission_control,
        multi_user,
    } = params;
    tokio::pin!(operation);
    let mut abort_responses = AbortResponses::new();
    let mut commands_open = true;
    let mut shutdown_open = true;
    let result = loop {
        tokio::select! {
            biased;
            result = &mut operation => break result,
            _ = wait_for_worker_shutdown(shutdown), if shutdown_open => {
                shutdown_open = false;
                commands_open = false;
                queue.clear_queue();
                abort();
            }
            request = commands.recv(), if commands_open => {
                let Some(request) = request else {
                    commands_open = false;
                    abort();
                    continue;
                };
                let Some(request) = request.handle_snapshot(session_reader, queue, events, None)
                        .and_then(|request| handle_host_coordination_reply(request, pending, events))
                        .and_then(|request| answer_subagent_control(request, subagent_control))
                        .and_then(|request| match permission_control {
                            Some(control) => handle_live_permissions(request, control, events, session_reader),
                            None => Some(request),
                        })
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
                    RpcInputRecord::Command(RpcCommand::Compact { id, .. })
                        if refusal.is_some() =>
                    {
                        send_failure(
                            request.response,
                            id,
                            "compact",
                            "cannot compact while the session is running; retry after it settles",
                        );
                    }
                    RpcInputRecord::Command(RpcCommand::Abort { id }) => {
                        abort();
                        abort_responses.push((id, request.response));
                    }
                    RpcInputRecord::Command(RpcCommand::AbortRetry { id }) => send_response(
                        request.response,
                        RpcResponse::success(id, "abort_retry", None),
                    ),
                    RpcInputRecord::Command(RpcCommand::AbortBash { id }) => {
                        if let Some(detached) = &detached_bash {
                            detached.abort();
                        }
                        send_response(
                            request.response,
                            RpcResponse::success(id, "abort_bash", None),
                        );
                    }
                    RpcInputRecord::Command(RpcCommand::Bash { id, command, exclude_from_context })
                        if let Some(detached) = &detached_bash =>
                    {
                        detached.spawn(id, command, exclude_from_context, request.response);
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
                        model_read_response(&command, model_snapshot, caller_auth.history_format)
                            .await
                            .or_else(|| {
                                session_read_response(
                                    &command,
                                    session_reader,
                                    queue,
                                    events,
                                    None,
                                    caller_auth.history_format,
                                )
                            })
                            .expect("matched session read command"),
                    ),
                    RpcInputRecord::Command(command) => match refusal {
                        Some(refusal) => send_failure(
                            request.response,
                            command.id().map(str::to_owned),
                            command.command_name(),
                            refusal,
                        ),
                        None => defer_request(
                            WorkerRpcRequest {
                                record: RpcInputRecord::Command(command),
                                auth: caller_auth,
                                ..request
                            },
                            deferred_runtime,
                        ),
                    },
                }
            }
        }
    };
    (result, abort_responses)
}
