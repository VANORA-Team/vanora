//! The per-session command loop that owns one `AgentSession`.

use crate::protocol::{
    CompactResult, InteractionReplyStatus, MessageAuthor, MessageIntent, RpcCommand,
    RpcCycleDirection, RpcInputRecord, RpcOutputRecord, RpcQueueMode, RpcResponse,
    RpcThinkingLevel, SessionRunOutcome, SessionRunSummary, SessionSettingChange,
    StreamingBehavior,
};
use anyhow::Result;
use serde::Serialize;
use serde_json::json;
use std::{collections::VecDeque, sync::Arc};
use tokio::{sync::Semaphore, sync::mpsc, sync::oneshot, sync::watch};
use uuid::Uuid;

use crate::runtime::session_rpc::permissions::{
    apply_permission_settings, permission_preset_from_command, rpc_permission_preset,
    rpc_permission_settings, updated_permission_axes,
};
use crate::runtime::session_rpc::{
    is_session_preference_request, is_session_runtime_request, model_catalog_response,
    model_scope_changed_event, public_model_info, reload_workspace_response,
    replace_session_model_scope, session_preference_response, session_runtime_response,
    session_tree_change_event, session_tree_mutation_response,
};
use crate::runtime::{
    AgentEvent, AgentQueueHandle, AgentSession, CancellationToken, InteractionClient,
    InteractionIdAllocator, ManualCompactionResult, ModelCycleDirection, PromptBehavior, QueueMode,
    RawImageContent, RetryControlHandle, SessionNameHandle, SessionReadHandle, ThinkingLevel,
    ThinkingSelection, parse_image_contents, pi_events::PiJsonEventMapper,
};

use crate::service::compaction_activity::CompactionEvents;
use crate::service::sessions::{
    AbortResponses, ActivityUpdate, HostCoordinationTicket, PendingInteractionRouter,
    PendingInteractions, SESSION_WORKER_IDLE_CHECK, SessionEventHub, SessionWorkerRetirement,
    WorkerRequest, WorkerRequestAuth, WorkerRpcRequest,
};
use crate::service::sync::{mutex_lock, read_lock};
use crate::service::task_reports::{TaskCompletionReport, TaskReporter};

use anyhow::Context;

mod interaction;
mod operations;
mod snapshot;

pub(crate) use interaction::is_host_coordination_reply;
use interaction::{
    InputReporter, close_pending_interactions, forward_interactions,
    handle_host_coordination_reply, interaction_reply_response, resolve_interaction,
};
use operations::{
    DetachedBash, RunBashParams, RunCompactParams, ServeParams, record_finished_bash, run_bash,
    run_compact, serve_during,
};
pub(crate) use snapshot::{capture_session_snapshot, session_is_busy};
use snapshot::{queue_status_from_snapshot, session_read_response};

const RPC_ACTIVITY_ID_BYTES: usize = 1024;
const MAX_DEFERRED_RUNTIME_REQUESTS: usize = 32;

#[derive(Default)]
struct RpcModelSnapshot {
    catalog: crate::runtime::SessionModelCatalog,
    subagent_catalog: Option<serde_json::Value>,
    scoped_models: Vec<crate::protocol::RpcScopedModel>,
    model_scope_defaults: Option<Arc<crate::runtime::ScopedModelDefaults>>,
    /// The scoped models the session started with, which a conversation the
    /// session opens in its place starts with unless the user saved others.
    startup_scoped_models: Vec<crate::runtime::ScopedModel>,
}

impl RpcModelSnapshot {
    fn refresh(&mut self, agent: &AgentSession) {
        self.catalog = agent.model_catalog();
        self.subagent_catalog = agent
            .subagent_catalog()
            .ok()
            .and_then(|catalog| serde_json::to_value(catalog).ok());
        self.scoped_models = agent.scoped_models().iter().map(Into::into).collect();
    }

    fn default_scoped_models(&self) -> Vec<crate::runtime::ScopedModel> {
        self.model_scope_defaults
            .as_deref()
            .and_then(crate::runtime::ScopedModelDefaults::saved)
            .unwrap_or_else(|| self.startup_scoped_models.clone())
    }
}

pub(crate) fn emit<T: Serialize>(events: &SessionEventHub, value: T) -> Result<()> {
    let value = serde_json::to_value(value).context("serialize server event")?;
    events.publish(RpcOutputRecord::Event(value))
}

fn emit_session_info_changed(events: &SessionEventHub, name: Option<String>) {
    let _ = emit(events, AgentEvent::SessionInfoChanged { name });
}

/// How long an automatic title may take before the conversation stays unnamed.
const SESSION_TITLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Ask the model to title a conversation from its first message, then name it
/// unless a client named it meanwhile, and tell every client.
fn spawn_session_title(
    source: crate::runtime::SessionTitleSource,
    first_message: String,
    events: SessionEventHub,
) {
    tokio::spawn(async move {
        let cancellation = CancellationToken::new();
        let Ok(Ok(Some(title))) = tokio::time::timeout(
            SESSION_TITLE_TIMEOUT,
            source.generate(&first_message, &cancellation),
        )
        .await
        else {
            cancellation.cancel();
            return;
        };
        if source.apply(&title).unwrap_or(false) {
            emit_session_info_changed(&events, Some(title.title.clone()));
        }
        // The worker records the title's tokens beside the conversation once
        // the turn is over, so the spend counts like any other request.
        events
            .side_questions
            .push_title(source.pending_usage(title));
    });
}

fn emit_goal_todo_state_changed(
    events: &SessionEventHub,
    goal: &crate::runtime::GoalState,
    todos: &crate::runtime::TodoState,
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
            ultracode_enabled,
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
            if let Some(enabled) = ultracode_enabled {
                records.push(json!({
                    "type": "session_settings_changed",
                    "setting": "ultracodeEnabled",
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

struct RunEventOrigin<'a> {
    prompt_id: Option<&'a str>,
    run_id: &'a str,
    submission_ref: Option<&'a str>,
}

fn emit_prompt_event(
    events: &SessionEventHub,
    origin: &RunEventOrigin<'_>,
    compaction: &mut CompactionEvents,
    mapper: &mut PiJsonEventMapper,
    event: AgentEvent,
) -> Result<()> {
    let RunEventOrigin {
        prompt_id,
        run_id,
        submission_ref,
    } = *origin;
    if emit_applied_switch_event(events, prompt_id, run_id, &event)? {
        return Ok(());
    }
    let records = mapper.map(event.clone())?;
    for mut value in records {
        add_run_metadata(&mut value, prompt_id, run_id);
        if matches!(event, AgentEvent::AgentStart)
            && let Some(reference) = submission_ref
        {
            value["submissionRef"] = json!(reference);
        }
        if publish_extension_record(events, &value) {
            continue;
        }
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
        if publish_extension_record(events, &value) {
            continue;
        }
        let update = compaction
            .observe(&event, &mut value, None, command_id)
            .map_or(ActivityUpdate::Unchanged, ActivityUpdate::Compaction);
        events.publish_with_activity(RpcOutputRecord::Event(value), update)?;
    }
    Ok(())
}

/// Publish a Vanora extension record (a warning or an edit preview) live
/// only, and say whether `value` was one. Only clients that ask for these
/// records receive them; keeping them out of the reconnect journal leaves the
/// cursors that other clients see without gaps.
fn publish_extension_record(events: &SessionEventHub, value: &serde_json::Value) -> bool {
    if !crate::runtime::pi_events::is_vanora_extension_record(value) {
        return false;
    }
    events.publish_ephemeral(value.clone());
    true
}

async fn model_read_response(
    command: &RpcCommand,
    snapshot: &RpcModelSnapshot,
    format: crate::runtime::session_rpc::SessionHistoryFormat,
) -> Option<RpcResponse> {
    model_catalog_response(command, &snapshot.scoped_models, &snapshot.catalog, format).await
}

fn model_selection_changed(previous: &serde_json::Value, current: &serde_json::Value) -> bool {
    ["provider", "id", "api", "modelSpeed"]
        .into_iter()
        .any(|field| previous.get(field) != current.get(field))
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
        WorkerRequest::SideQuestionSource { reply } => {
            let _ = reply.send(Err(anyhow::Error::msg(reason.to_owned())));
            return;
        }
        WorkerRequest::SideQuestionHistory { reply } => {
            let _ = reply.send(Err(anyhow::Error::msg(reason.to_owned())));
            return;
        }
        WorkerRequest::SideQuestionAnswered => return,
        // The command already ran: its client gets the result either way.
        WorkerRequest::BashFinished { reply, response } => {
            send_response(response, reply);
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
    control: &crate::runtime::SubagentControl,
) -> Option<WorkerRpcRequest> {
    let RpcInputRecord::Command(command) = &request.record else {
        return Some(request);
    };
    if !crate::runtime::session_rpc::is_subagent_control_request(command) {
        return Some(request);
    }
    let response = crate::runtime::session_rpc::subagent_control_response(command, control)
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
    // The quota comes from the session's provider, which the run holds until
    // it settles; the tools of a terminal join the session's next turn.
    if !request.isolated
        && !matches!(&request.record, RpcInputRecord::Command(command) if is_session_runtime_request(command) || matches!(command, RpcCommand::SetScopedModels { .. } | RpcCommand::GetPlanQuota { .. } | RpcCommand::EnableTerminalTools { .. }))
    {
        return Some(request);
    }
    defer_request(request, deferred);
    None
}

fn defer_request(request: WorkerRpcRequest, deferred: &mut VecDeque<WorkerRpcRequest>) {
    deferred.retain(|pending| !pending.response.is_closed());
    if deferred.len() == MAX_DEFERRED_RUNTIME_REQUESTS {
        reject_worker_request(
            WorkerRequest::Rpc(request),
            "too many queued session requests",
        );
    } else if !request.response.is_closed() {
        deferred.push_back(request);
    }
}

pub(crate) struct SessionWorkerOptions {
    pub(crate) operation_gate: Arc<Semaphore>,
    pub(crate) retirement: Option<SessionWorkerRetirement>,
    pub(crate) model_scope_defaults: Option<Arc<crate::runtime::ScopedModelDefaults>>,
    pub(crate) host_coordination: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) task_reports: Arc<TaskReporter>,
    /// Whether clients answer the session's approvals and questions. A
    /// session without an interactive frontend, such as a `vanora -p` run
    /// whose input is not a terminal, fails them closed: the model receives
    /// a tool error instead of waiting for an answer nobody can give.
    pub(crate) interactive: bool,
    /// Whether a client follows runs the session starts by itself, as for a
    /// finished background process; see [`crate::service::SessionFrontend`].
    pub(crate) background_input: bool,
    /// Whether the session's clients can review sandbox escalations.
    pub(crate) sandbox_review: bool,
    /// Whether `new_session`, `fork` and `clone` replace the conversation in
    /// this worker, keeping the session's model, settings and tools, as they
    /// do for `vanora --mode rpc`. Otherwise the client's connection moves to
    /// a separate session and this one stays open for its other clients.
    /// Such a session also runs direct bash beside its turns, as that client
    /// always has; see [`operations::DetachedBash`].
    pub(crate) in_place_sessions: bool,
    /// The worker's own request queue, which a direct bash command running
    /// beside the session reports its result through.
    pub(crate) requests: mpsc::WeakSender<WorkerRequest>,
}

/// Point the agent's approvals and questions at `client`, or fail them
/// closed when the session has no interactive frontend.
fn attach_interaction_client(
    agent: &mut AgentSession,
    interactive: bool,
    client: InteractionClient,
) {
    if interactive {
        agent.set_interaction_client(client);
    } else {
        agent.clear_interaction_client();
    }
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
        task_reports,
        interactive,
        background_input,
        sandbox_review,
        in_place_sessions,
        requests,
    } = options;
    // A conversation replaced in place keeps this worker, so each command
    // takes the session's current tools and permissions.
    let detached_bash = |agent: &AgentSession| {
        in_place_sessions.then(|| {
            DetachedBash::new(
                agent.rpc_bash_execution_handle(),
                events.clone(),
                requests.clone(),
            )
        })
    };
    let mut model_snapshot = RpcModelSnapshot {
        model_scope_defaults,
        catalog: agent.model_catalog(),
        subagent_catalog: agent
            .subagent_catalog()
            .ok()
            .and_then(|catalog| serde_json::to_value(catalog).ok()),
        scoped_models: agent.scoped_models().iter().map(Into::into).collect(),
        startup_scoped_models: agent.scoped_models().to_vec(),
    };
    let queue = agent.queue_handle();
    let initial_queue = queue.status();
    let retry_control = agent.retry_control_handle();
    let bash_control = agent.bash_control_handle();
    let session_name = agent.session_name_control_handle();
    let mut session_reader = agent.session_read_handle();
    let subagent_control = agent.subagent_control();
    if background_input && !agent.is_host_task() {
        queue.enable_background_input();
    }
    let pending = Arc::clone(&read_lock(&pending));
    let (interaction_client, interaction_receiver) = InteractionClient::channel_with_allocator(
        InteractionIdAllocator::for_remote(Uuid::new_v4().as_u128() as u64),
    );
    let interaction_client = interaction_client.with_sandbox_review(sandbox_review);
    let coordinated_interaction = interaction_client
        .clone()
        .with_host_coordination(host_coordination);
    attach_interaction_client(&mut agent, interactive, interaction_client.clone());
    let interaction_task = tokio::spawn(forward_interactions(
        interaction_receiver,
        events.clone(),
        Arc::clone(&pending),
        InputReporter::new(
            Arc::clone(&task_reports),
            session_name.clone(),
            agent.settings.as_deref(),
        ),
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
                // An automatic title finished after its turn: record its usage
                // now rather than at the next request.
                () = events.side_questions.arrived() => {
                    events.side_questions.record(&mut agent);
                    continue 'worker;
                }
                _ = tokio::time::sleep(SESSION_WORKER_IDLE_CHECK), if retirement.is_some() => {
                    let retirement = retirement.as_ref().expect("idle reclamation is enabled");
                    let status = queue.status();
                    let idle = !session_is_busy(status, events.is_bash_running(), events.is_compacting())
                        && mutex_lock(&pending).requests.is_empty();
                    let saved = session_reader
                        .as_ref()
                        .and_then(SessionReadHandle::session_file)
                        .is_some();
                    let can_restore = idle
                        && saved
                        && status.steering_mode == initial_queue.steering_mode
                        && status.follow_up_mode == initial_queue.follow_up_mode
                        && !agent.has_nonpersistent_runtime_state();
                    // A conversation its first message never saved has nothing
                    // to restore, and once its last client left (a terminal
                    // opened and closed without a prompt) nobody can come back
                    // to it: release it instead of keeping it until the Core
                    // stops. The state a returning session needs stays: a
                    // session in a team waits for its teammates' work, and its
                    // membership is kept by that team.
                    let unsaved = idle && !saved && !agent.has_nonpersistent_runtime_state();
                    if let Some(_attach) = retirement.begin(&mut commands, can_restore || unsaved) {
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
            // A direct bash command that ran beside the idle session joins
            // the conversation before its reply, as it did in an RPC run.
            let request = match request {
                WorkerRequest::BashFinished { reply, response } => {
                    record_finished_bash(&mut agent, &events);
                    send_response(response, reply);
                    continue 'worker;
                }
                request => request,
            };
            let request =
                request.handle_snapshot(session_reader.as_ref(), &queue, &events, Some(&agent));
            // Side questions answered while a turn ran, or just now, join the
            // conversation once it is idle, as do direct bash results.
            events.side_questions.record(&mut agent);
            record_finished_bash(&mut agent, &events);
            let Some(request) = request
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
                    if let Some(detached) = detached_bash(&agent) {
                        detached.spawn(id, command, exclude_from_context, request.response);
                        continue 'worker;
                    }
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
                // Steering and follow-ups that find no run to join start one, as
                // a client can send them while the run it saw is just ending.
                RpcInputRecord::Command(
                    command @ (RpcCommand::Prompt { .. }
                    | RpcCommand::Steer { .. }
                    | RpcCommand::FollowUp { .. }),
                ) => {
                    let command_name = command.command_name();
                    let (id, message, images, intent) = match command {
                        RpcCommand::Prompt {
                            id,
                            message,
                            images,
                            intent,
                            ..
                        }
                        | RpcCommand::FollowUp {
                            id,
                            message,
                            images,
                            intent,
                        } => (id, message, images, intent),
                        // Steering always addresses the agent, never the room.
                        RpcCommand::Steer {
                            id,
                            message,
                            images,
                        } => (id, message, images, Some(MessageIntent::Command)),
                        _ => unreachable!("matched a command that starts a run"),
                    };
                    let images = match parse_image_contents(&images) {
                        Ok(images) => images,
                        Err(error) => {
                            send_failure(request.response, id, command_name, format!("{error:#}"));
                            continue 'worker;
                        }
                    };
                    RunInput::Prompt {
                        command: command_name,
                        message,
                        images,
                        author: caller_auth.author,
                        intent,
                        id,
                        response: request.response,
                        submission_ref: request.submission_ref,
                        isolated: request.isolated,
                        coordinate_hosts: request
                            .host_coordination
                            .as_ref()
                            .is_some_and(HostCoordinationTicket::is_active),
                    }
                }
                RpcInputRecord::Command(RpcCommand::Compact {
                    id,
                    custom_instructions,
                }) => {
                    let detached_bash = detached_bash(&agent);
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
                        detached_bash,
                    })
                    .await;
                    record_finished_bash(&mut agent, &events);
                    continue 'worker;
                }
                // The provider's quota endpoint answers over the network, so the reply
                // waits on its own task instead of holding the session.
                RpcInputRecord::Command(RpcCommand::GetPlanQuota { id }) => {
                    let fetch = agent.plan_quota_fetch();
                    let response = request.response;
                    tokio::spawn(async move {
                        let quota = match fetch {
                            Some(fetch) => fetch.await,
                            None => None,
                        };
                        let _ = response.send(Ok(Some(success(
                            id,
                            crate::protocol::COMMAND_GET_PLAN_QUOTA,
                            Some(json!({ "quota": quota })),
                        ))));
                    });
                    continue 'worker;
                }
                RpcInputRecord::Command(command) => {
                    let operation_guard = operation_gate
                        .acquire()
                        .await
                        .expect("operation gate is never closed");
                    let starts_goal = matches!(&command, RpcCommand::SetGoal { input, .. }
                    if crate::runtime::goal_action_starts_run(input));
                    let replaces_conversation = in_place_sessions
                        && matches!(
                            &command,
                            RpcCommand::NewSession { .. }
                                | RpcCommand::Fork { .. }
                                | RpcCommand::Clone { .. }
                        );
                    let summarizes = matches!(&command, RpcCommand::NavigateTree { options, .. }
                    if options.summarize);
                    let mut abort_responses = AbortResponses::new();
                    let response = if summarizes {
                        let cancellation = CancellationToken::new();
                        let detached_bash = detached_bash(&agent);
                        let multi_user = agent.multi_user_context();
                        let (response, aborts) = serve_during(
                            Box::pin(session_tree_mutation_response(
                                &command,
                                &mut agent,
                                &cancellation,
                            )),
                            ServeParams {
                                abort: || cancellation.cancel(),
                                refusal: None,
                                queue: &queue,
                                commands: &mut commands,
                                deferred_runtime: &mut deferred_runtime,
                                pending: &pending,
                                events: &events,
                                session_reader: session_reader.as_ref(),
                                session_name: &session_name,
                                shutdown: &mut shutdown,
                                model_snapshot: &model_snapshot,
                                detached_bash,
                                subagent_control: &subagent_control,
                                permission_control: None,
                                multi_user: &multi_user,
                            },
                        )
                        .await;
                        abort_responses = aborts;
                        Ok(response.map(RpcOutputRecord::Response))
                    } else {
                        handle_idle_command(
                            command,
                            caller_auth.history_format,
                            in_place_sessions,
                            &mut agent,
                            &queue,
                            session_reader.as_ref(),
                            &events,
                            &mut model_snapshot,
                        )
                        .await
                    };
                    sync_agent_state(&agent, &events);
                    let goal_applied = matches!(&response, Ok(Some(RpcOutputRecord::Response(reply))) if reply.success);
                    if replaces_conversation && goal_applied {
                        // Questions and approvals belonged to the replaced
                        // conversation, and reads now follow the new one.
                        close_pending_interactions(&pending, &events, true);
                        session_reader = agent.session_read_handle();
                    }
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
                    for (id, response) in abort_responses {
                        send_response(response, RpcResponse::success(id, "abort", None));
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
        // A worker completion inherits only its own submission, never the latest prompt.
        let submission_ref = match &run {
            RunInput::Prompt { submission_ref, .. } => submission_ref.as_deref(),
            RunInput::Background(crate::runtime::BackgroundInput::SubagentCompleted {
                submission_ref,
                ..
            }) => Some(submission_ref.as_str()),
            RunInput::GoalContinuation { .. } | RunInput::Background(_) => None,
        };
        attach_interaction_client(
            &mut agent,
            interactive,
            interactive_client
                .clone()
                .with_submission_ref(submission_ref),
        );
        let run_detached_bash = detached_bash(&agent);
        let pending_compaction = Box::pin(run_session(RunSessionParams {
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
            task_reports: &task_reports,
            detached_bash: run_detached_bash,
        }))
        .await;
        events.side_questions.record(&mut agent);
        record_finished_bash(&mut agent, &events);
        // Idle commands and manual compactions must not inherit the previous run's origin.
        // Background work started by the run retains its own copy of the attributed client.
        attach_interaction_client(&mut agent, interactive, interactive_client.clone());
        if let Some(AfterRun::NewSession { command, response }) = pending_compaction {
            let id = command.id().map(str::to_owned);
            let record = if !in_place_sessions {
                failure(
                    id,
                    "new_session",
                    "new_session requires the server connection to switch workers",
                )
            } else if *shutdown.borrow() {
                failure(id, "new_session", "server is shutting down")
            } else {
                let record =
                    replace_conversation(command, &mut agent, &events, &mut model_snapshot).await;
                if matches!(&record, RpcOutputRecord::Response(reply) if reply.success) {
                    close_pending_interactions(&pending, &events, true);
                    session_reader = agent.session_read_handle();
                }
                record
            };
            let _ = response.send(Ok(Some(record)));
            events.publish_queue_state(queue.status());
        } else if let Some(AfterRun::Compaction(compaction)) = pending_compaction {
            if *shutdown.borrow() {
                send_failure(
                    compaction.response,
                    compaction.id,
                    "compact",
                    "server is shutting down",
                );
            } else {
                let detached_bash = detached_bash(&agent);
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
                    detached_bash,
                })
                .await;
                record_finished_bash(&mut agent, &events);
            }
        }
    }
    queue.abort();
    queue.wait_for_idle().await;
    mutex_lock(&pending).closed = true;
    close_pending_interactions(&pending, &events, true);
    // An agent that waits for an answer gets none any more.
    agent.shut_down_subagents().await;
    agent.clear_interaction_client();
    agent.shutdown_plugins().await;
    interaction_task.abort();
    // The forwarder holds the event hub and its database lock until it exits.
    let _ = interaction_task.await;
}

fn send_response(
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    value: RpcResponse,
) {
    let _ = response.send(Ok(Some(RpcOutputRecord::Response(value))));
}

pub(crate) fn compact_result_value(
    result: ManualCompactionResult,
) -> std::result::Result<serde_json::Value, String> {
    let usage = result
        .usage
        .as_ref()
        .map(crate::runtime::pi_events::pi_usage);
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

pub(crate) fn agent_model_speed(agent: &AgentSession) -> crate::runtime::ModelSpeed {
    agent
        .model_info()
        .ok()
        .and_then(|info| {
            info.get("modelSpeed")
                .and_then(serde_json::Value::as_str)
                .map(|speed| crate::runtime::ModelSpeed::from_fast(speed == "fast"))
        })
        .unwrap_or(crate::runtime::ModelSpeed::Standard)
}

fn sync_agent_state(agent: &AgentSession, events: &SessionEventHub) {
    events.set_permissions(
        rpc_permission_preset(agent.permission_preset()),
        rpc_permission_settings(agent.permission_axes()),
    );
    events.set_model_speed(agent_model_speed(agent));
}

fn handle_live_permissions(
    request: WorkerRpcRequest,
    control: &crate::runtime::SessionPermissionControl,
    events: &SessionEventHub,
    reader: Option<&SessionReadHandle>,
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
            network_access,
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
                        *network_access,
                    )
                })
                .map(|(preset, axes)| {
                    let rpc_preset = rpc_permission_preset(preset);
                    let rpc_settings = rpc_permission_settings(axes);
                    events.set_permissions(rpc_preset, rpc_settings);
                    json!({
                        "preset": rpc_preset,
                        "permission": rpc_settings,
                        "sandboxCapabilities": reader.and_then(SessionReadHandle::sandbox_capabilities),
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
        RpcThinkingLevel::Persistent => ThinkingSelection::Level(ThinkingLevel::Persistent),
    }
}

fn chosen_thinking_selection(choice: crate::protocol::RpcThinkingChoice) -> ThinkingSelection {
    match choice {
        crate::protocol::RpcThinkingChoice::Level(level) => core_thinking_selection(level),
        crate::protocol::RpcThinkingChoice::ModelDefault(_) => ThinkingSelection::Unspecified,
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
        ThinkingSelection::Level(ThinkingLevel::Persistent) => Some(RpcThinkingLevel::Persistent),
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
        RpcThinkingLevel::Persistent => "persistent",
    }
}

/// Replace the conversation in this worker, the way `vanora --mode rpc` does:
/// `new_session` starts an empty conversation, `fork` branches before an
/// entry and `clone` copies the active branch, each keeping the session's
/// model, settings and tools.
async fn replace_conversation(
    command: RpcCommand,
    agent: &mut AgentSession,
    events: &SessionEventHub,
    model_snapshot: &mut RpcModelSnapshot,
) -> RpcOutputRecord {
    let previous_thinking_selection = agent.thinking_selection();
    let (id, command_name, result) = match command {
        RpcCommand::NewSession { id, parent_session } => {
            let result = agent.new_session(parent_session.as_deref()).map(|_| {
                agent.set_scoped_models(model_snapshot.default_scoped_models());
                json!(crate::protocol::NewSessionResult {
                    cancelled: false,
                    session_id: agent.session_id().map(|session_id| session_id.to_string()),
                })
            });
            (id, "new_session", result)
        }
        RpcCommand::Fork { id, entry_id } => {
            let entry_id = match entry_id.parse::<crate::runtime::EntryId>() {
                Ok(entry_id) => entry_id,
                Err(error) => return failure(id, "fork", error.to_string()),
            };
            let result = agent
                .fork_session(Some(entry_id), crate::runtime::SessionForkPosition::Before)
                .await
                .map(|result| {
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
                    data
                });
            (id, "fork", result)
        }
        RpcCommand::Clone { id } => {
            let result = agent
                .fork_session(None, crate::runtime::SessionForkPosition::At)
                .await
                .map(|result| {
                    json!({
                        "cancelled": false,
                        "sessionId": result.session_id.to_string(),
                    })
                });
            (id, "clone", result)
        }
        other => unreachable!("{} does not replace the conversation", other.command_name()),
    };
    match result {
        Ok(data) => {
            model_snapshot.refresh(agent);
            let current_thinking_selection = agent.thinking_selection();
            if previous_thinking_selection != current_thinking_selection
                && let Some(level) = rpc_thinking_level(current_thinking_selection)
            {
                emit_session_thinking_level_changed(events, rpc_thinking_level_name(level));
            }
            success(id, command_name, Some(data))
        }
        Err(error) => failure(id, command_name, format!("{error:#}")),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_idle_command(
    command: RpcCommand,
    history_format: crate::runtime::session_rpc::SessionHistoryFormat,
    in_place_sessions: bool,
    agent: &mut AgentSession,
    queue: &AgentQueueHandle,
    session_reader: Option<&SessionReadHandle>,
    events: &SessionEventHub,
    model_snapshot: &mut RpcModelSnapshot,
) -> Result<Option<RpcOutputRecord>, String> {
    match command {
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
            match agent.set_thinking_selection(chosen_thinking_selection(level)) {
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
            let speed = crate::runtime::ModelSpeed::from_fast(fast.unwrap_or_default());
            match agent
                .set_model_with_speed(&provider, &model_id, speed)
                .await
            {
                Ok(model) => {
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
        | RpcCommand::GetScopedModels { .. }
        | RpcCommand::GetAvailableThinkingLevels { .. }) => Ok(Some(RpcOutputRecord::Response(
            model_read_response(&command, model_snapshot, history_format)
                .await
                .expect("matched model read command"),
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
        RpcCommand::SetUltracode { id, enabled } => {
            let changed = agent.ultracode_enabled() != enabled;
            match agent.set_ultracode_enabled(enabled) {
                Ok(()) => {
                    if changed {
                        events.publish_setting(SessionSettingChange::UltracodeEnabled(enabled));
                    }
                    Ok(Some(success(id, "set_ultracode", None)))
                }
                Err(error) => Ok(Some(failure(id, "set_ultracode", format!("{error:#}")))),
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
                Ok(()) => success(id, crate::protocol::COMMAND_SET_SCOPED_MODELS, None),
                Err(error) => failure(
                    id,
                    crate::protocol::COMMAND_SET_SCOPED_MODELS,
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
        RpcCommand::EnableAutomaticTitle { id } => {
            events
                .automatic_title
                .store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(Some(success(
                id,
                crate::protocol::COMMAND_ENABLE_AUTOMATIC_TITLE,
                None,
            )))
        }
        RpcCommand::EnableTerminalTools { id } => {
            // A conversation other people write in never searches the owner's
            // saved sessions, whatever the terminal asks.
            if !agent.multi_user_context().is_privacy_enforced() {
                agent.enable_session_search();
            }
            agent.computer_use_control().enable_local_target_selection();
            Ok(Some(success(
                id,
                crate::protocol::COMMAND_ENABLE_TERMINAL_TOOLS,
                None,
            )))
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
                    "type": crate::protocol::EVENT_WORKSPACE_RESOURCES_RELOADED,
                })));
            }
            Ok(Some(RpcOutputRecord::Response(response)))
        }
        RpcCommand::RegisterLocalPlugin { id, plugin_path } => {
            let path = std::path::PathBuf::from(&plugin_path);
            let response = match agent.register_local_plugin(path).await {
                Ok(()) => {
                    let _ = events.publish(RpcOutputRecord::Event(json!({
                        "type": crate::protocol::EVENT_WORKSPACE_RESOURCES_RELOADED,
                    })));
                    success(
                        id,
                        crate::protocol::COMMAND_REGISTER_LOCAL_PLUGIN,
                        Some(json!({"pluginPath": plugin_path, "registered": true})),
                    )
                }
                Err(error) => failure(
                    id,
                    crate::protocol::COMMAND_REGISTER_LOCAL_PLUGIN,
                    format!("{error:#}"),
                ),
            };
            Ok(Some(response))
        }
        RpcCommand::UnregisterLocalPlugin { id, plugin_path } => {
            let path = std::path::PathBuf::from(&plugin_path);
            let response = match agent.unregister_local_plugin(&path).await {
                Ok(()) => {
                    let _ = events.publish(RpcOutputRecord::Event(json!({
                        "type": crate::protocol::EVENT_WORKSPACE_RESOURCES_RELOADED,
                    })));
                    success(
                        id,
                        crate::protocol::COMMAND_UNREGISTER_LOCAL_PLUGIN,
                        Some(json!({"pluginPath": plugin_path, "registered": false})),
                    )
                }
                Err(error) => failure(
                    id,
                    crate::protocol::COMMAND_UNREGISTER_LOCAL_PLUGIN,
                    format!("{error:#}"),
                ),
            };
            Ok(Some(response))
        }
        command if is_session_preference_request(&command) => Ok(Some(RpcOutputRecord::Response(
            session_preference_response(&command, agent)
                .expect("matched session preference command"),
        ))),
        command if is_session_runtime_request(&command) => Ok(Some(RpcOutputRecord::Response(
            session_runtime_response(&command, agent).expect("matched session runtime command"),
        ))),
        command @ (RpcCommand::SetEntryLabel { .. }
        | RpcCommand::NavigateTree { .. }
        | RpcCommand::Checkpoint { .. }) => {
            let response =
                session_tree_mutation_response(&command, agent, &CancellationToken::new())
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
            network_access,
        } => match apply_permission_settings(
            agent,
            preset,
            sandbox_mode,
            approval_policy,
            auto_review,
            network_access,
        ) {
            Ok(()) => Ok(Some(success(
                id,
                "set_permissions",
                Some(json!({
                    "preset": rpc_permission_preset(agent.permission_preset()),
                    "permission": rpc_permission_settings(agent.permission_axes()),
                    "sandboxCapabilities": agent.sandbox_capabilities(),
                })),
            ))),
            Err(error) => Ok(Some(failure(id, "set_permissions", format!("{error:#}")))),
        },
        RpcCommand::ExportHtml { id, output_path } => {
            let read_only = agent.permission_preset()
                == crate::runtime::permissions::PermissionPreset::ReadOnly
                || agent.permission_axes().sandbox_mode
                    == crate::runtime::permissions::SandboxMode::ReadOnly;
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
        // Pi's JSONL RPC reports the state the way `vanora --mode rpc`
        // always has.
        command @ RpcCommand::GetState { .. }
            if history_format == crate::runtime::session_rpc::SessionHistoryFormat::PiJsonl =>
        {
            Ok(Some(RpcOutputRecord::Response(
                session_read_response(
                    &command,
                    session_reader,
                    queue,
                    events,
                    agent.context_usage(),
                    history_format,
                )
                .expect("matched session read command"),
            )))
        }
        RpcCommand::GetState { id } => {
            let queue = queue.snapshot();
            let queue_status = queue_status_from_snapshot(&queue);
            events.publish_queue_state(queue_status);
            let bash_running = events.is_bash_running();
            let compacting = events.is_compacting();
            let state = crate::protocol::RpcSessionState {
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
                ultracode_enabled: agent.ultracode_enabled(),
                auto_resize_images: Some(agent.auto_resize_images()),
                goal: serde_json::to_value(agent.goal_state())
                    .map_err(|error| format!("serialize session state: {error}"))?,
                todos: serde_json::to_value(agent.todo_state())
                    .map_err(|error| format!("serialize TODO state: {error}"))?,
                plan: serde_json::to_value(agent.plan_state())
                    .map_err(|error| format!("serialize plan state: {error}"))?,
                permission_preset: Some(rpc_permission_preset(agent.permission_preset())),
                permission: Some(rpc_permission_settings(agent.permission_axes())),
                sandbox_capabilities: agent.sandbox_capabilities(),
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
                history_format,
            )
            .expect("matched session read command"),
        ))),
        RpcCommand::Prompt { .. } | RpcCommand::Steer { .. } | RpcCommand::FollowUp { .. } => {
            unreachable!("a command that starts a run is dispatched separately")
        }
        command @ (RpcCommand::NewSession { .. }
        | RpcCommand::Fork { .. }
        | RpcCommand::Clone { .. })
            if in_place_sessions =>
        {
            Ok(Some(
                replace_conversation(command, agent, events, model_snapshot).await,
            ))
        }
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
        /// The command to answer: `prompt`, `steer` or `follow_up`.
        command: &'static str,
        message: String,
        images: Vec<RawImageContent>,
        author: Option<MessageAuthor>,
        intent: Option<MessageIntent>,
        id: Option<String>,
        response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
        submission_ref: Option<String>,
        isolated: bool,
        coordinate_hosts: bool,
    },
    GoalContinuation {
        coordinate_hosts: bool,
    },
    Background(crate::runtime::BackgroundInput),
}

enum SessionPrompt {
    User(
        String,
        Vec<RawImageContent>,
        Option<MessageAuthor>,
        Option<MessageIntent>,
    ),
    Goal,
    Background(crate::runtime::BackgroundInput),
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
    task_reports: &'a TaskReporter,
    /// Direct bash beside the run, for a session that runs it so.
    detached_bash: Option<DetachedBash>,
}

struct PendingManualCompaction {
    id: Option<String>,
    custom_instructions: Option<String>,
    response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
}

/// A request that waits for the run to settle before the worker handles it.
enum AfterRun {
    Compaction(PendingManualCompaction),
    /// `new_session` ends the run and starts once it settled, as it always
    /// has for `vanora --mode rpc`.
    NewSession {
        command: RpcCommand,
        response: oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
    },
}

async fn run_session(params: RunSessionParams<'_>) -> Option<AfterRun> {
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
        task_reports,
        detached_bash,
    } = params;
    let subagent_control = agent.subagent_control();
    let multi_user = agent.multi_user_context();
    let _operation_guard = operation_gate
        .acquire()
        .await
        .expect("operation gate is never closed");
    let isolated = matches!(
        &run,
        RunInput::Prompt { isolated: true, .. }
            | RunInput::Background(crate::runtime::BackgroundInput::SubagentCompleted { .. })
    );
    let retrying = matches!(
        &run,
        RunInput::Prompt {
            intent: Some(MessageIntent::Retry(_)),
            ..
        }
    );
    let _input_drain = isolated.then(|| queue.suspend_input_drain());
    // Another Core, such as a terminal that runs its own with `--no-daemon`,
    // may have written this conversation since this one last read it. The run
    // continues from what is saved, and clients read the history again.
    match agent.reload_if_changed_elsewhere() {
        Ok(true) => {
            let _ = events.publish(RpcOutputRecord::Event(json!({
                "type": crate::protocol::EVENT_SESSION_HISTORY_CHANGED,
            })));
        }
        Ok(false) => {}
        Err(error) => log::warn!("vanora: could not reread the saved session: {error:#}"),
    }
    let command = match &run {
        RunInput::Prompt { command, .. } => *command,
        RunInput::GoalContinuation { .. } | RunInput::Background(_) => "prompt",
    };
    let (prompt, id, mut response, submission_ref) = match run {
        RunInput::Prompt {
            message,
            images,
            author,
            intent,
            id,
            response,
            submission_ref,
            ..
        } => (
            SessionPrompt::User(message, images, author, intent),
            id,
            Some(response),
            submission_ref.filter(|_| isolated),
        ),
        RunInput::GoalContinuation { .. } => (SessionPrompt::Goal, None, None, None),
        RunInput::Background(crate::runtime::BackgroundInput::SubagentCompleted {
            text,
            submission_ref,
        }) => (
            SessionPrompt::Background(crate::runtime::BackgroundInput::Notification(text)),
            Some(Uuid::new_v4().to_string()),
            None,
            Some(submission_ref),
        ),
        RunInput::Background(text) => (SessionPrompt::Background(text), None, None, None),
    };
    let run_id = Uuid::new_v4().to_string();
    if let Err(error) = events
        .begin_run(&run_id, id.as_deref(), submission_ref.as_deref())
        .await
    {
        if let Some(response) = response {
            send_failure(
                response,
                id,
                command,
                format!("record prompt run start: {error:#}"),
            );
        }
        return None;
    }
    // Clients that steer or follow up know no other success than `queued`.
    let disposition = if command == "prompt" {
        "started"
    } else {
        "queued"
    };
    let accepted = json!({ "disposition": disposition, "runId": run_id });
    // The first message of an unnamed conversation names it, whichever client
    // sent it, once a client asked for titles. The title is asked for beside
    // the turn, so the turn waits for nothing.
    if let SessionPrompt::User(message, ..) = &prompt
        && events
            .automatic_title
            .load(std::sync::atomic::Ordering::Relaxed)
        && let Some(source) = agent.session_title_source()
    {
        spawn_session_title(source, message.clone(), events.clone());
    }
    // A side question asked during the run uses what the session holds as it
    // starts, the way a terminal running the session itself asked it.
    if let Ok(source) = agent.side_question_source() {
        events.side_questions.set_source(source);
    }
    let pending_switch = agent.pending_switch_handle();
    let permission_control = agent.begin_live_permissions();
    let goal_control = agent.begin_live_goals();

    let mut abort_responses = AbortResponses::new();
    let mut pending_compaction = None;
    let prompt_id = id.clone();
    let origin = RunEventOrigin {
        prompt_id: prompt_id.as_deref(),
        run_id: &run_id,
        submission_ref: submission_ref.as_deref(),
    };
    let mut outcome = SessionRunOutcome::Completed;
    let mut compaction = CompactionEvents::default();
    let mut mapper = PiJsonEventMapper::with_vanora_extensions();
    // Like the desktop notification, a report describes a prompt or a goal.
    // Background input (finished jobs, subagent results) stays quiet.
    let report = match &prompt {
        SessionPrompt::User(message, ..) => Some(Some(message.clone())),
        SessionPrompt::Goal => Some(None),
        SessionPrompt::Background(_) => None,
    };
    let mut tracker = crate::runtime::TaskCompletionTracker::default();
    let mut sink = |event: AgentEvent| -> Result<()> {
        if report.is_some() {
            tracker.observe(&event);
        }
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
            if retrying {
                let _ = events.publish(RpcOutputRecord::Event(json!({
                    "type": crate::protocol::EVENT_SESSION_HISTORY_CHANGED,
                })));
            }
            send_response(
                response.take().expect("response checked as present"),
                RpcResponse::success(prompt_id.clone(), command, Some(accepted.clone())),
            );
        }
        emit_prompt_event(events, &origin, &mut compaction, &mut mapper, event)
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
                    .map(|()| crate::runtime::PromptRunResult::default()),
                SessionPrompt::Goal => agent
                    .continue_goal(&prompt_cancellation, &mut sink)
                    .await
                    .map(|_| crate::runtime::PromptRunResult::default()),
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
                    let Some(request) = request.handle_snapshot(session_reader, queue, events, None)
                        .and_then(|request| handle_host_coordination_reply(request, pending, events))
                        .and_then(|request| answer_subagent_control(request, &subagent_control))
                        .and_then(|request| handle_live_permissions(request, &permission_control, events, session_reader))
                        .and_then(|request| defer_runtime_request(request, deferred_runtime)) else {
                            continue;
                        };
                    if isolated {
                        match &request.record {
                            RpcInputRecord::Command(RpcCommand::Prompt { .. }) => {
                                defer_request(request, deferred_runtime);
                                continue;
                            }
                            RpcInputRecord::Command(RpcCommand::Steer { .. } | RpcCommand::FollowUp { .. }) => {
                                reject_worker_request(WorkerRequest::Rpc(request), "this prompt has its own run; wait for it to settle before steering or following up");
                                continue;
                            }
                            _ => {}
                        }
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
                                detached_bash: detached_bash.as_ref(),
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
            Ok(_) => send_response(response, RpcResponse::success(id, command, Some(accepted))),
            Err(error) => {
                let mut failure_response = RpcResponse::failure(id, command, format!("{error:#}"));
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
    if let Some(prompt) = report.filter(|_| !silent) {
        report_settled_run(
            task_reports,
            agent,
            session_name,
            &run_id,
            outcome,
            prompt.as_deref(),
            &tracker,
            settled_error.as_deref(),
        );
    }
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

/// Queue a settled run for the account's other devices, unless the user has
/// turned task completion notifications off.
#[allow(clippy::too_many_arguments)]
fn report_settled_run(
    task_reports: &TaskReporter,
    agent: &AgentSession,
    session_name: &SessionNameHandle,
    run_id: &str,
    outcome: SessionRunOutcome,
    prompt: Option<&str>,
    tracker: &crate::runtime::TaskCompletionTracker,
    error: Option<&str>,
) {
    use crate::runtime::{TaskCompletionNotificationMode, TaskCompletionOutcome};

    let mode = agent
        .settings
        .as_ref()
        .map(|settings| settings.task_completion_notification_mode)
        .unwrap_or_default();
    if mode == TaskCompletionNotificationMode::Off {
        return;
    }
    let outcome = match outcome {
        SessionRunOutcome::Completed if tracker.stopped_at_output_limit() => {
            TaskCompletionOutcome::Incomplete
        }
        SessionRunOutcome::Completed => TaskCompletionOutcome::Completed,
        SessionRunOutcome::Aborted => TaskCompletionOutcome::Aborted,
        SessionRunOutcome::Failed | SessionRunOutcome::Interrupted => TaskCompletionOutcome::Failed,
    };
    task_reports.submit(TaskCompletionReport {
        session_id: session_name.session_id().to_string(),
        run_id: run_id.to_owned(),
        outcome,
        summary: crate::runtime::task_completion_summary(
            prompt,
            tracker.assistant_text(),
            error.or(tracker.error()),
            outcome,
        ),
        session_name: crate::runtime::notification::summarize(session_name.get().as_deref()),
    });
}

struct HandleRunningCommandParams<'a> {
    goal_control: &'a crate::runtime::SessionGoalControl,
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
    pending_compaction: &'a mut Option<AfterRun>,
    model_snapshot: &'a RpcModelSnapshot,
    pending_switch: &'a crate::runtime::PendingSwitchHandle,
    detached_bash: Option<&'a DetachedBash>,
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
        detached_bash,
    } = params;
    match command {
        RpcCommand::Prompt {
            id,
            message,
            images,
            streaming_behavior,
            intent,
        } => {
            if matches!(intent, Some(MessageIntent::Retry(_))) {
                send_failure(
                    response,
                    id,
                    "prompt",
                    "cannot retry while a run is active".to_owned(),
                );
                return;
            }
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
        RpcCommand::EnableAutomaticTitle { id } => {
            events
                .automatic_title
                .store(true, std::sync::atomic::Ordering::Relaxed);
            send_response(
                response,
                RpcResponse::success(id, crate::protocol::COMMAND_ENABLE_AUTOMATIC_TITLE, None),
            );
        }
        RpcCommand::AbortBash { id } => {
            if let Some(detached) = detached_bash {
                detached.abort();
            }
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
        | RpcCommand::Checkpoint { .. }) => send_failure(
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
            if let Err(error) = pending_switch.request_thinking(chosen_thinking_selection(level)) {
                return send_failure(response, id, "set_thinking_level", format!("{error:#}"));
            }
            if let crate::protocol::RpcThinkingChoice::Level(level) = level {
                emit_session_thinking_level_changed(events, rpc_thinking_level_name(level));
            }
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
        } => match pending_switch
            .request_configured_model(
                &provider,
                &model_id,
                crate::runtime::ModelSpeed::from_fast(fast.unwrap_or_default()),
            )
            .await
        {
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
            model_read_response(&command, model_snapshot, auth.history_format)
                .await
                .expect("matched model read command"),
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
        RpcCommand::SetUltracode { id, enabled } => {
            pending_switch.request_ultracode(enabled);
            events.publish_setting(SessionSettingChange::UltracodeEnabled(enabled));
            send_response(
                response,
                RpcResponse::success(
                    id,
                    "set_ultracode",
                    Some(json!({
                        "pending": true,
                        "setting": "ultracodeEnabled",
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
            crate::protocol::COMMAND_RELOAD_WORKSPACE_RESOURCES,
            "workspace resource reload requires an idle session",
        ),
        RpcCommand::RegisterLocalPlugin { id, .. } => send_failure(
            response,
            id,
            crate::protocol::COMMAND_REGISTER_LOCAL_PLUGIN,
            "local plugin registration requires an idle session",
        ),
        RpcCommand::UnregisterLocalPlugin { id, .. } => send_failure(
            response,
            id,
            crate::protocol::COMMAND_UNREGISTER_LOCAL_PLUGIN,
            "local plugin removal requires an idle session",
        ),
        RpcCommand::Bash {
            id,
            command,
            exclude_from_context,
        } => match detached_bash {
            Some(detached) => detached.spawn(id, command, exclude_from_context, response),
            None => send_failure(
                response,
                id,
                "bash",
                "cannot execute direct bash while the session is running; retry after it settles",
            ),
        },
        RpcCommand::Compact {
            id,
            custom_instructions,
        } => {
            if let Some(after_run) = pending_compaction {
                send_failure(
                    response,
                    id,
                    "compact",
                    match after_run {
                        AfterRun::Compaction(_) => "a manual compaction is already pending",
                        AfterRun::NewSession { .. } => {
                            "cannot compact while a new session is pending"
                        }
                    },
                );
                return;
            }
            close_pending_interactions(pending, events, false);
            prompt_cancellation.cancel();
            *pending_compaction = Some(AfterRun::Compaction(PendingManualCompaction {
                id,
                custom_instructions,
                response,
            }));
        }
        RpcCommand::GetSubagents { id } => {
            let data = model_snapshot.subagent_catalog.clone();
            send_response(
                response,
                match data {
                    Some(data) => RpcResponse::success(id, "get_subagents", Some(data)),
                    None => RpcResponse::failure(
                        id,
                        "get_subagents",
                        "subagent catalog is unavailable for this session",
                    ),
                },
            );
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
            session_read_response(
                &command,
                session_reader,
                queue,
                events,
                None,
                auth.history_format,
            )
            .expect("matched session read command"),
        ),
        // Only a session that replaces its conversation in place receives
        // `new_session` here. Like a manual compaction, it ends the run, and
        // the worker starts it once the run settles.
        command @ RpcCommand::NewSession { .. } => match pending_compaction {
            Some(after_run) => send_failure(
                response,
                command.id().map(str::to_owned),
                "new_session",
                match after_run {
                    AfterRun::Compaction(_) => {
                        "cannot start a new session while a manual compaction is pending"
                    }
                    AfterRun::NewSession { .. } => {
                        "a new session is already pending; retry after it starts"
                    }
                },
            ),
            None => {
                close_pending_interactions(pending, events, false);
                prompt_cancellation.cancel();
                *pending_compaction = Some(AfterRun::NewSession { command, response });
            }
        },
        unsupported => send_failure(
            response,
            unsupported.id().map(str::to_owned),
            unsupported.command_name(),
            "this command is not implemented by the current headless runtime",
        ),
    }
}

async fn replace_model_scope(
    agent: &mut AgentSession,
    snapshot: &mut RpcModelSnapshot,
    events: &SessionEventHub,
    models: Vec<crate::protocol::RpcScopedModel>,
    save_default: bool,
) -> Result<()> {
    if replace_session_model_scope(
        agent,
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
    control: Option<&crate::runtime::ImageAutoResizeHandle>,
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
    let command = crate::protocol::COMMAND_SET_IMAGE_AUTO_RESIZE;
    match result {
        Ok(()) => RpcResponse::success(id, command, None),
        Err(error) => RpcResponse::failure(id, command, format!("{error:#}")),
    }
}

#[cfg(test)]
mod permission_preset_tests {
    use super::*;
    use crate::protocol::{
        ApprovalPolicy, GranularApprovalPolicy, PermissionPreset, PermissionSettings, SandboxMode,
    };

    fn test_manager(directory: &std::path::Path) -> crate::service::SessionManager {
        crate::service::SessionManager::new(
            crate::runtime::SessionStore::project(directory),
            crate::service::sessions::test_config::test_config(
                directory,
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
        )
    }

    fn permission_settings(
        sandbox_mode: SandboxMode,
        approval_policy: ApprovalPolicy,
        auto_review: bool,
        network_access: bool,
    ) -> PermissionSettings {
        PermissionSettings {
            sandbox_mode,
            approval_policy,
            auto_review,
            network_access,
        }
    }

    async fn apply_permissions(
        session: &crate::service::SessionHandle,
        id: &str,
        preset: Option<PermissionPreset>,
        sandbox_mode: Option<SandboxMode>,
        approval_policy: Option<ApprovalPolicy>,
        auto_review: Option<bool>,
        network_access: Option<bool>,
    ) -> (PermissionPreset, PermissionSettings) {
        let record = session
            .request(RpcInputRecord::Command(RpcCommand::SetPermissions {
                id: Some(id.to_owned()),
                preset,
                sandbox_mode,
                approval_policy,
                auto_review,
                network_access,
            }))
            .await
            .expect("set_permissions request");
        let Some(RpcOutputRecord::Response(response)) = record else {
            panic!("expected set_permissions response for {id}");
        };
        assert!(response.success, "{id}: {response:?}");
        assert_eq!(response.id.as_deref(), Some(id));
        assert_eq!(response.command, "set_permissions");
        parse_permissions(&response)
    }

    fn parse_permissions(response: &RpcResponse) -> (PermissionPreset, PermissionSettings) {
        let data = response.data.as_ref().expect("set_permissions data");
        (
            serde_json::from_value(data["preset"].clone()).expect("permission preset"),
            serde_json::from_value(data["permission"].clone()).expect("permission settings"),
        )
    }

    async fn snapshot_permissions(
        session: &crate::service::SessionHandle,
    ) -> (Option<PermissionPreset>, Option<PermissionSettings>) {
        let snapshot = session.snapshot().await.expect("session snapshot");
        (snapshot.state.permission_preset, snapshot.state.permission)
    }

    #[test]
    fn running_worker_does_not_defer_permission_changes() {
        let commands = [
            RpcCommand::SetPermissionPreset {
                id: Some("preset".to_owned()),
                preset: crate::protocol::PermissionPreset::ReadOnly,
            },
            RpcCommand::SetPermissions {
                id: Some("axes".to_owned()),
                preset: None,
                sandbox_mode: None,
                approval_policy: None,
                auto_review: Some(false),
                network_access: None,
            },
        ];
        let mut deferred = VecDeque::new();
        for command in commands {
            let (response, _reply) = oneshot::channel();
            let request = WorkerRpcRequest {
                record: RpcInputRecord::Command(command),
                response,
                host_coordination: None,
                auth: WorkerRequestAuth::default(),
                submission_ref: None,
                isolated: false,
            };
            assert!(defer_runtime_request(request, &mut deferred).is_some());
        }
        assert!(deferred.is_empty());
    }

    #[test]
    fn preset_commands_reject_the_custom_label() {
        let error = permission_preset_from_command(crate::protocol::PermissionPreset::Custom)
            .expect_err("custom carries no permission bundle");
        let message = format!("{error:#}");
        assert!(message.contains("set_permissions"), "{message}");
    }

    #[test]
    fn custom_permission_preset_preserves_existing_axes() {
        let current = crate::runtime::permissions::PermissionAxes::new(
            crate::runtime::permissions::SandboxMode::ReadOnly,
            crate::runtime::permissions::ApprovalPolicy::Never,
        );
        let updated = updated_permission_axes(
            current,
            Some(crate::protocol::PermissionPreset::Custom),
            None,
            None,
            Some(true),
            Some(true),
        );
        assert_eq!(updated.sandbox_mode, current.sandbox_mode);
        assert_eq!(updated.approval, current.approval);
        assert!(updated.auto_review);
        assert!(updated.network_access);
    }

    #[tokio::test]
    async fn set_permissions_rpc_updates_only_the_target_session() {
        let directory = tempfile::tempdir().expect("test directory");
        let manager = test_manager(directory.path());
        let first = manager.create_session().expect("first session");
        let second = manager.create_session().expect("second session");

        let initial_first = snapshot_permissions(&first).await;
        let initial_second = snapshot_permissions(&second).await;
        assert_eq!(initial_first, initial_second);

        let expected_preset = PermissionPreset::ApproveForMeWithNetwork;
        let expected_permission = permission_settings(
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::OnRequest,
            true,
            true,
        );
        assert_eq!(
            apply_permissions(
                &first,
                "first-preset",
                Some(expected_preset),
                None,
                None,
                None,
                None,
            )
            .await,
            (expected_preset, expected_permission)
        );
        assert_eq!(
            snapshot_permissions(&first).await,
            (Some(expected_preset), Some(expected_permission))
        );
        assert_eq!(snapshot_permissions(&second).await, initial_second);

        let expected_second_permission =
            permission_settings(SandboxMode::ReadOnly, ApprovalPolicy::Never, true, true);
        assert_eq!(
            apply_permissions(
                &second,
                "second-axes",
                None,
                Some(SandboxMode::ReadOnly),
                Some(ApprovalPolicy::Never),
                Some(true),
                Some(true),
            )
            .await,
            (PermissionPreset::Custom, expected_second_permission)
        );
        assert_eq!(
            snapshot_permissions(&second).await,
            (
                Some(PermissionPreset::Custom),
                Some(expected_second_permission)
            )
        );
        assert_eq!(
            snapshot_permissions(&first).await,
            (Some(expected_preset), Some(expected_permission))
        );

        manager.shutdown_workers().await.expect("shutdown workers");
    }

    #[tokio::test]
    async fn set_permissions_rpc_accepts_supported_presets_and_axes() {
        let directory = tempfile::tempdir().expect("test directory");
        let manager = test_manager(directory.path());
        let session = manager.create_session().expect("session");

        let presets = [
            (
                PermissionPreset::AskForApproval,
                permission_settings(
                    SandboxMode::WorkspaceWrite,
                    ApprovalPolicy::OnRequest,
                    false,
                    false,
                ),
            ),
            (
                PermissionPreset::ApproveForMe,
                permission_settings(
                    SandboxMode::WorkspaceWrite,
                    ApprovalPolicy::OnRequest,
                    true,
                    false,
                ),
            ),
            (
                PermissionPreset::ApproveForMeWithNetwork,
                permission_settings(
                    SandboxMode::WorkspaceWrite,
                    ApprovalPolicy::OnRequest,
                    true,
                    true,
                ),
            ),
            (
                PermissionPreset::FullAccess,
                permission_settings(
                    SandboxMode::DangerFullAccess,
                    ApprovalPolicy::Never,
                    false,
                    false,
                ),
            ),
            (
                PermissionPreset::ReadOnly,
                permission_settings(
                    SandboxMode::ReadOnly,
                    ApprovalPolicy::OnRequest,
                    false,
                    false,
                ),
            ),
        ];
        for (index, (preset, expected)) in presets.into_iter().enumerate() {
            let id = format!("preset-{index}");
            assert_eq!(
                apply_permissions(&session, &id, Some(preset), None, None, None, None).await,
                (preset, expected),
                "{preset:?}"
            );
            assert_eq!(
                snapshot_permissions(&session).await,
                (Some(preset), Some(expected))
            );
        }

        let granular = GranularApprovalPolicy {
            sandbox_approval: false,
            rules: true,
            project_mcp: true,
            project_agents: false,
        };
        let explicit_axes = permission_settings(
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::Granular(granular),
            true,
            true,
        );
        assert_eq!(
            apply_permissions(
                &session,
                "explicit-axes",
                None,
                Some(SandboxMode::WorkspaceWrite),
                Some(ApprovalPolicy::Granular(granular)),
                Some(true),
                Some(true),
            )
            .await,
            (PermissionPreset::Custom, explicit_axes)
        );
        assert_eq!(
            snapshot_permissions(&session).await,
            (Some(PermissionPreset::Custom), Some(explicit_axes))
        );

        let overridden = permission_settings(
            SandboxMode::ReadOnly,
            ApprovalPolicy::UnlessTrusted,
            true,
            false,
        );
        assert_eq!(
            apply_permissions(
                &session,
                "preset-override",
                Some(PermissionPreset::ReadOnly),
                None,
                Some(ApprovalPolicy::UnlessTrusted),
                Some(true),
                None,
            )
            .await,
            (PermissionPreset::Custom, overridden)
        );
        assert_eq!(
            snapshot_permissions(&session).await,
            (Some(PermissionPreset::Custom), Some(overridden))
        );

        let custom_axes =
            permission_settings(SandboxMode::ReadOnly, ApprovalPolicy::Never, true, true);
        assert_eq!(
            apply_permissions(
                &session,
                "custom-label",
                Some(PermissionPreset::Custom),
                None,
                Some(ApprovalPolicy::Never),
                None,
                Some(true),
            )
            .await,
            (PermissionPreset::Custom, custom_axes)
        );
        assert_eq!(
            snapshot_permissions(&session).await,
            (Some(PermissionPreset::Custom), Some(custom_axes))
        );

        manager.shutdown_workers().await.expect("shutdown workers");
    }

    #[tokio::test]
    async fn live_set_permissions_rpc_updates_only_the_target_session() {
        let directory = tempfile::tempdir().expect("test directory");
        let config = crate::service::sessions::test_config::test_config(
            directory.path(),
            "gpt-4o-mini",
            ThinkingSelection::Unspecified,
        );
        let mut first = AgentSession::new(config.clone()).expect("first agent");
        let second = AgentSession::new(config).expect("second agent");
        let second_initial_preset = second.permission_preset();
        let second_initial_axes = second.permission_axes();

        let control = first.begin_live_permissions();
        let events = SessionEventHub::new(None, crate::runtime::ModelSpeed::Standard, None, None)
            .expect("event hub");
        let reader = first.session_read_handle();
        let granular = GranularApprovalPolicy {
            sandbox_approval: false,
            rules: true,
            project_mcp: true,
            project_agents: false,
        };
        let expected_permission = permission_settings(
            SandboxMode::ReadOnly,
            ApprovalPolicy::Granular(granular),
            true,
            true,
        );
        let (response, reply) = oneshot::channel();
        let request = WorkerRpcRequest {
            record: RpcInputRecord::Command(RpcCommand::SetPermissions {
                id: Some("live-set".to_owned()),
                preset: None,
                sandbox_mode: Some(SandboxMode::ReadOnly),
                approval_policy: Some(ApprovalPolicy::Granular(granular)),
                auto_review: Some(true),
                network_access: Some(true),
            }),
            response,
            host_coordination: None,
            auth: WorkerRequestAuth::default(),
            submission_ref: None,
            isolated: false,
        };
        assert!(
            handle_live_permissions(request, &control, &events, reader.as_ref()).is_none(),
            "live permission changes must answer immediately"
        );
        let record = reply
            .await
            .expect("live reply")
            .expect("live reply result")
            .expect("live record");
        let RpcOutputRecord::Response(reply) = record else {
            panic!("expected set_permissions response");
        };
        assert!(reply.success, "{reply:?}");
        assert_eq!(reply.id.as_deref(), Some("live-set"));
        assert_eq!(reply.command, "set_permissions");
        assert_eq!(
            parse_permissions(&reply),
            (PermissionPreset::Custom, expected_permission)
        );
        assert_eq!(
            events.permissions(),
            (Some(PermissionPreset::Custom), Some(expected_permission))
        );

        first.finish_live_permissions();
        assert_eq!(
            rpc_permission_preset(first.permission_preset()),
            PermissionPreset::Custom
        );
        assert_eq!(
            rpc_permission_settings(first.permission_axes()),
            expected_permission
        );
        assert_eq!(second.permission_preset(), second_initial_preset);
        assert_eq!(second.permission_axes(), second_initial_axes);
    }

    #[test]
    fn set_permissions_rpc_rejects_unknown_or_invalid_permission_policy() {
        let invalid_records = [
            r#"{"type":"set_permissions","id":"unknown-policy","approvalPolicy":"allow-all"}"#,
            r#"{"type":"set_permissions","id":"unknown-granular-field","approvalPolicy":{"granular":{"rules":true,"unknown":true}}}"#,
            r#"{"type":"set_permissions","id":"snake-granular-field","approvalPolicy":{"granular":{"rules":true,"project_mcp":true}}}"#,
            r#"{"type":"set_permissions","id":"cli-granular","approvalPolicy":"granular:rules"}"#,
            r#"{"type":"set_permissions","id":"unknown-preset","preset":"root"}"#,
            r#"{"type":"set_permissions","id":"unknown-sandbox","sandboxMode":"host"}"#,
        ];
        for record in invalid_records {
            assert!(
                crate::protocol::parse_input_record(record.as_bytes()).is_err(),
                "stdio accepted invalid set_permissions record: {record}"
            );
            let response = crate::protocol::commands::parse_websocket_input(record)
                .expect_err("websocket must reject invalid set_permissions record");
            assert!(!response.success, "{record}: {response:?}");
            assert_eq!(response.command, "parse", "{record}");
        }

        let valid = crate::protocol::parse_input_record(
            br#"{"type":"set_permissions","id":"granular","approvalPolicy":{"granular":{"rules":true,"projectMcp":true}}}"#,
        )
        .expect("supported granular policy parses");
        let RpcInputRecord::Command(RpcCommand::SetPermissions {
            id,
            approval_policy: Some(ApprovalPolicy::Granular(policy)),
            ..
        }) = valid
        else {
            panic!("expected set_permissions command");
        };
        assert_eq!(id.as_deref(), Some("granular"));
        assert!(
            policy.rules
                && policy.project_mcp
                && !policy.sandbox_approval
                && !policy.project_agents
        );
    }
}
