//! Authenticated WebSocket transport for one attached session.

#![allow(clippy::result_large_err)]

use crate::protocol::commands::{is_known_websocket_record_type, unknown_record_correlation};
use crate::protocol::{
    EVENT_SUBAGENT_RUNS, InteractionKind, MAX_RPC_REQUEST_ID_BYTES, MAX_WEBSOCKET_MESSAGE_BYTES,
    MAX_WEBSOCKET_WRITE_BUFFER_BYTES, RpcCommand, RpcInputRecord, RpcOutputRecord, RpcRequestType,
    RpcResponse, RpcWebSocketInput, SessionEventEnvelope, SessionEventType,
};
use crate::runtime::{
    BackgroundSubagentSnapshot, BackgroundSubagentStatus, EntryId, MAX_BACKGROUND_SUBAGENT_TASKS,
    MAX_SUBAGENT_TASKS, SessionForkPosition, SessionId, SubagentStepSnapshot,
};
use anyhow::{Result, bail};
use axum::{
    extract::Path, extract::Query, extract::State, extract::ws::Message, extract::ws::WebSocket,
    extract::ws::WebSocketUpgrade, http::HeaderMap, http::StatusCode, http::header,
    response::Response,
};
use futures_util::stream::FuturesUnordered;
use serde::Deserialize;
use std::{sync::Arc, sync::atomic::AtomicBool, sync::atomic::Ordering, time::Duration};
use tokio::{sync::broadcast, sync::mpsc, sync::oneshot, sync::watch, time::Instant};

use crate::server::access::{
    AuthenticatedPrincipal, RpcAccess, active_grant_for_connection, authorize_rpc_input,
    grant_recheck_delay,
};
use crate::server::diagnostics::WsQueueMetrics;
use crate::server::grants::{SessionGrantId, SessionGrantPermission, SessionGrantStore};
use crate::server::participants::{ParticipantLease, resolve_connection_author};
use crate::server::sessions::{
    HostCoordinationTicket, PublishedRecord, PublishedSessionEvent, SessionHandle,
    SessionSubscription, SharedEvent, WorkerRequestAuth, fork_rpc_response,
    fork_session_error_text,
};
use crate::server::{ServerState, SessionHttpError, SessionService, authenticate};

use crate::server::http::attach_http_session;
use crate::server::rpc_ledger::{enqueue_socket_request, resolve_socket_reply};
use crate::server::session_worker::{is_host_coordination_reply, wait_for_worker_shutdown};
use crate::server::side_questions::ConnectionSideQuestions;

use futures_util::{SinkExt, StreamExt};

pub(crate) const SOCKET_OUTBOUND_CAPACITY: usize = 128;
/// Soft byte budget for ordinary session event records waiting on a socket.
/// Control replies, approvals, and terminal records bypass this wait so they
/// can still use the reserved tail of the bounded channel.
pub(crate) const SOCKET_OUTBOUND_MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const SOCKET_OUTBOUND_CONTROL_RESERVE_RECORDS: usize = 16;
const SOCKET_INBOUND_CAPACITY: usize = 64;
const SUBAGENT_SNAPSHOT_INTERVAL: Duration = Duration::from_millis(100);
const SUBAGENT_METADATA_BYTES: usize = 256;
const SUBAGENT_DETAIL_BYTES: usize = 1_024;
/// What an agent wrote is what its detail view shows, so it keeps more.
const SUBAGENT_OUTPUT_BYTES: usize = 4_096;
const WEBSOCKET_SUBPROTOCOL: &str = crate::protocol::remote::CORE_WEBSOCKET_SUBPROTOCOL;
pub(crate) const WEBSOCKET_PING_AFTER: Duration = Duration::from_secs(15);
pub(crate) const WEBSOCKET_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

struct SocketRpcRequest {
    record: RpcInputRecord,
    request_id: Option<String>,
    isolated: bool,
}

/// One record a connection sends to its dispatcher, in arrival order.
enum SocketInput {
    Rpc(SocketRpcRequest),
    /// Answered by the connection itself; see [`ConnectionSideQuestions`].
    SideQuestion(crate::protocol::SideQuestionControlRequest),
}

struct SocketDispatchAccess {
    host_coordination: Option<HostCoordinationTicket>,
    grants: Arc<SessionGrantStore>,
    paired_input_store: Option<Arc<SessionGrantStore>>,
    auth: WorkerRequestAuth,
    participant_lease: ParticipantLease,
}

#[derive(Default, Deserialize)]
pub(crate) struct SessionWebSocketQuery {
    #[serde(default)]
    after: Option<u64>,
    #[serde(default)]
    subagents: bool,
    // Older frontends cannot render selection requests, and opting in with
    // the legacy copy-based flag must not offer the new protocol to them.
    #[serde(default, rename = "hostDispatchV1")]
    host_coordination: bool,
    #[serde(default, rename = "participantName")]
    participant_name: Option<String>,
    /// Also send Vanora's extensions to the Pi stream: runtime warnings and
    /// edit previews. A headless run asks for them to report what the agent
    /// reports when it runs in the run's own process.
    #[serde(default, rename = "vanoraExtensions")]
    vanora_extensions: bool,
    /// Encode messages and session entries in replies the way Pi's JSONL
    /// RPC does, for `vanora --mode rpc`, instead of Vanora's WebSocket form.
    #[serde(default, rename = "piHistory")]
    pi_history: bool,
}

struct HostCoordinationLease(HostCoordinationTicket);

impl Drop for HostCoordinationLease {
    fn drop(&mut self) {
        self.0.release();
    }
}

pub(crate) async fn session_websocket(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    Query(mut options): Query<SessionWebSocketQuery>,
    headers: HeaderMap,
    access: Option<axum::Extension<super::pairing::remote::SocketAccess>>,
    websocket: WebSocketUpgrade,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate(&headers, &state)?;
    let author = resolve_connection_author(&principal, options.participant_name.as_deref())?;
    let revocations = state.grant_revocations.subscribe();
    if headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let requested_protocols = headers
        .get("sec-websocket-protocol")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !requested_protocols
        .split(',')
        .map(str::trim)
        .any(|protocol| protocol == WEBSOCKET_SUBPROTOCOL)
    {
        return Err(StatusCode::BAD_REQUEST.into());
    }

    let session = attach_http_session(&state, &principal, &raw_session_id).await?;
    let sessions = state.sessions.clone();
    let grants = Arc::clone(&state.grants);
    let host_tasks = state.host_tasks.clone();
    let host_session = !matches!(principal, AuthenticatedPrincipal::Grant { .. });
    let task = if !host_session || options.host_coordination {
        host_tasks.for_session(session.session_id()).await?
    } else {
        None
    };
    if task.is_some() && !host_session {
        return Err(StatusCode::FORBIDDEN.into());
    }
    options.host_coordination &= host_session && task.is_none();
    Ok(websocket
        .max_message_size(MAX_WEBSOCKET_MESSAGE_BYTES)
        .max_frame_size(MAX_WEBSOCKET_MESSAGE_BYTES)
        .max_write_buffer_size(MAX_WEBSOCKET_WRITE_BUFFER_BYTES)
        .protocols([WEBSOCKET_SUBPROTOCOL])
        .on_upgrade(move |socket| {
            websocket_connection(
                socket,
                session,
                (sessions, host_tasks),
                grants,
                principal,
                author,
                revocations,
                options,
                access,
                state.ws_queues.clone(),
            )
        }))
}

pub(crate) fn parse_websocket_input(
    text: &str,
) -> std::result::Result<RpcWebSocketInput, Box<RpcResponse>> {
    // Parse the JSON value first so a well-formed request with an unknown
    // command type can receive a correlated failure instead of a generic
    // parse error. Malformed JSON keeps the uncorrelated "parse" response.
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| Box::new(RpcResponse::failure(None, "parse", error.to_string())))?;
    match serde_json::from_value::<RpcWebSocketInput>(value.clone()) {
        Ok(input) => Ok(input),
        Err(error) => {
            if let Some((id, command)) =
                unknown_record_correlation(&value, is_known_websocket_record_type)
            {
                return Err(Box::new(RpcResponse::failure(
                    id,
                    command.clone(),
                    format!("unknown command: {command}"),
                )));
            }
            Err(Box::new(RpcResponse::failure(
                None,
                "parse",
                error.to_string(),
            )))
        }
    }
}

fn rpc_correlation(record: &RpcInputRecord) -> (Option<String>, String) {
    match record {
        RpcInputRecord::Command(command) => (
            command.id().map(str::to_owned),
            command.command_name().to_owned(),
        ),
        RpcInputRecord::InteractionResponse(_) => (None, "interaction_response".to_owned()),
    }
}

pub(crate) enum SocketOutput {
    Record(RpcOutputRecord),
    SessionEvent {
        session_id: SessionId,
        record: SessionOutput,
    },
    SetSession {
        session_id: SessionId,
        acknowledged: oneshot::Sender<()>,
    },
    Ping,
    Flush,
    Close,
}

impl SessionOutput {
    fn is_control(&self) -> bool {
        matches!(
            self,
            Self::Record(
                RpcOutputRecord::Response(_)
                    | RpcOutputRecord::InteractionRequest(_)
                    | RpcOutputRecord::InteractionResolved(_)
            )
        )
    }
}

impl SocketOutput {
    fn is_control(&self) -> bool {
        match self {
            Self::Record(record) => matches!(
                record,
                RpcOutputRecord::Response(_)
                    | RpcOutputRecord::InteractionRequest(_)
                    | RpcOutputRecord::InteractionResolved(_)
            ),
            Self::SessionEvent { record, .. } => record.is_control(),
            Self::SetSession { .. } | Self::Ping | Self::Flush | Self::Close => true,
        }
    }

    /// Estimated wire bytes for queue accounting before the writer encodes it.
    fn queued_bytes(&self) -> usize {
        match self {
            Self::Record(record) => serde_json::to_string(record).map_or(0, |json| json.len()),
            Self::SessionEvent {
                record: SessionOutput::Event { event, .. },
                ..
            } => event.json().len() + 96,
            Self::SessionEvent {
                record: SessionOutput::Record(record),
                ..
            } => serde_json::to_string(record).map_or(64, |json| json.len() + 64),
            Self::SetSession { .. } => 128,
            Self::Ping | Self::Flush | Self::Close => 64,
        }
    }
}

/// Bounded per-connection outbound queue with Core-wide queue diagnostics.
#[derive(Clone)]
pub(crate) struct SocketOutbound {
    sender: mpsc::Sender<SocketOutput>,
    metrics: Arc<WsQueueMetrics>,
}

impl SocketOutbound {
    pub(crate) fn new(sender: mpsc::Sender<SocketOutput>, metrics: Arc<WsQueueMetrics>) -> Self {
        Self { sender, metrics }
    }

    async fn wait_for_ordinary_capacity(&self, bytes: usize) {
        loop {
            let notified = self.metrics.notified();
            tokio::pin!(notified);
            // Register the waiter before checking the condition so a writer
            // dequeue between the check and `.await` cannot lose the wakeup.
            notified.as_mut().enable();
            let closed = self.sender.closed();
            tokio::pin!(closed);
            let records_available =
                self.sender.capacity() > SOCKET_OUTBOUND_CONTROL_RESERVE_RECORDS;
            let current_bytes = self.metrics.current_bytes();
            let bytes_available = current_bytes == 0
                || current_bytes.saturating_add(bytes) <= SOCKET_OUTBOUND_MAX_BYTES;
            if (records_available && bytes_available) || self.sender.is_closed() {
                return;
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = &mut closed => return,
            }
        }
    }

    async fn send(
        &self,
        output: SocketOutput,
    ) -> std::result::Result<(), mpsc::error::SendError<SocketOutput>> {
        let bytes = output.queued_bytes();
        if !output.is_control() {
            self.wait_for_ordinary_capacity(bytes).await;
        }
        let result = self.sender.send(output).await;
        if result.is_ok() {
            self.metrics.enqueued(bytes);
        }
        result
    }

    fn try_send(
        &self,
        output: SocketOutput,
    ) -> std::result::Result<(), mpsc::error::TrySendError<SocketOutput>> {
        let bytes = output.queued_bytes();
        let result = self.sender.try_send(output);
        if result.is_ok() {
            self.metrics.enqueued(bytes);
        }
        result
    }
}

/// One record from a session subscription on its way to the socket writer.
#[allow(clippy::large_enum_variant)]
pub(crate) enum SessionOutput {
    Record(RpcOutputRecord),
    /// A runtime event that was serialized once when it was published. The
    /// writer adds only this socket's envelope fields around its JSON.
    Event {
        cursor: u64,
        replayed: bool,
        event: Arc<SharedEvent>,
    },
}

enum SubscriptionSwitch {
    Prepare {
        // The handle is the largest payload of this switch; boxing keeps the enum small enough to
        // move through the channel without copying it every time.
        session: Box<SessionHandle>,
        acknowledged: oneshot::Sender<()>,
    },
    Activate {
        acknowledged: oneshot::Sender<()>,
    },
}

enum DrainSubscriptionResult {
    CaughtUp,
    Lagged,
    Closed,
}

async fn send_published_event(
    sender: &SocketOutbound,
    session_id: SessionId,
    event: PublishedSessionEvent,
    last_cursor: &mut Option<u64>,
) -> bool {
    let record = match (event.cursor, event.replayed, event.record) {
        (Some(cursor), replayed, PublishedRecord::Event(event)) => {
            *last_cursor = Some(cursor);
            SessionOutput::Event {
                cursor,
                replayed,
                event,
            }
        }
        (Some(cursor), replayed, PublishedRecord::Record(RpcOutputRecord::Event(event))) => {
            *last_cursor = Some(cursor);
            SessionOutput::Record(RpcOutputRecord::SessionEvent(SessionEventEnvelope {
                event_type: SessionEventType::Event,
                session_id: session_id.to_string(),
                cursor,
                replayed,
                event,
            }))
        }
        (cursor, _, record) => {
            if let Some(cursor) = cursor {
                *last_cursor = Some(cursor);
            }
            SessionOutput::Record(record.into_output())
        }
    };
    sender
        .send(SocketOutput::SessionEvent { session_id, record })
        .await
        .is_ok()
}

async fn drain_subscription_pending(
    sender: &SocketOutbound,
    session_id: SessionId,
    subscription: &mut SessionSubscription,
    last_cursor: &mut Option<u64>,
) -> DrainSubscriptionResult {
    loop {
        match subscription.try_recv_published() {
            Ok(event) => {
                if !send_published_event(sender, session_id, event, last_cursor).await {
                    return DrainSubscriptionResult::Closed;
                }
            }
            Err(broadcast::error::TryRecvError::Empty) => {
                return DrainSubscriptionResult::CaughtUp;
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => {
                return DrainSubscriptionResult::Lagged;
            }
            Err(broadcast::error::TryRecvError::Closed) => {
                return DrainSubscriptionResult::Closed;
            }
        }
    }
}

async fn recover_event_subscription(
    sender: &SocketOutbound,
    session: &SessionHandle,
    subscription: &mut SessionSubscription,
    last_cursor: &mut Option<u64>,
) -> bool {
    loop {
        *subscription = session.subscribe_after_lag(*last_cursor);
        match drain_subscription_pending(sender, session.session_id(), subscription, last_cursor)
            .await
        {
            DrainSubscriptionResult::CaughtUp => return true,
            DrainSubscriptionResult::Lagged => continue,
            DrainSubscriptionResult::Closed => return false,
        }
    }
}

fn websocket_output_message(record: &RpcOutputRecord) -> Option<Message> {
    // Serialize once and check the length of the text that is sent.
    let json = serde_json::to_string(record).ok()?;
    let size = json.len();
    let json = if size > MAX_WEBSOCKET_MESSAGE_BYTES {
        drop(json);
        let RpcOutputRecord::Response(response) = record else {
            return None;
        };
        let id = response.id.as_ref().filter(|id| id.len() <= 1024).cloned();
        let replacement = RpcResponse::failure(
            id,
            response.command.clone(),
            format!(
                "response is {size} bytes; the WebSocket limit is {MAX_WEBSOCKET_MESSAGE_BYTES} bytes"
            ),
        );
        let replacement = serde_json::to_string(&replacement).ok()?;
        if replacement.len() > MAX_WEBSOCKET_MESSAGE_BYTES {
            return None;
        }
        replacement
    } else {
        json
    };
    Some(Message::Text(json.into()))
}

/// The WebSocket text for a session event that was serialized when it was
/// published. Only the envelope fields are written for this socket; the bytes
/// match serializing the equivalent [`SessionEventEnvelope`].
fn session_event_message(
    session_id: SessionId,
    cursor: u64,
    replayed: bool,
    event: &SharedEvent,
) -> Option<Message> {
    let json = session_event_json(session_id, cursor, replayed, event.json());
    (json.len() <= MAX_WEBSOCKET_MESSAGE_BYTES).then(|| Message::Text(json.into()))
}

fn session_event_json(session_id: SessionId, cursor: u64, replayed: bool, event: &str) -> String {
    // A session ID is a hyphenated UUID, which needs no JSON escaping.
    let session_id = session_id.to_string();
    let cursor = cursor.to_string();
    let mut json = String::with_capacity(event.len() + session_id.len() + cursor.len() + 80);
    json.push_str(r#"{"type":"session_event","sessionId":""#);
    json.push_str(&session_id);
    json.push_str(r#"","cursor":"#);
    json.push_str(&cursor);
    if replayed {
        json.push_str(r#","replayed":true"#);
    }
    json.push_str(r#","event":"#);
    json.push_str(event);
    json.push('}');
    json
}

pub(crate) async fn wait_for_websocket_idle(
    mut activity: watch::Receiver<tokio::time::Instant>,
    outbound: &mpsc::Sender<SocketOutput>,
) {
    let mut last_frame = *activity.borrow_and_update();
    let mut ping_sent = false;
    loop {
        tokio::select! {
            biased;
            changed = activity.changed() => {
                if changed.is_err() {
                    return;
                }
                last_frame = *activity.borrow_and_update();
                ping_sent = false;
            }
            () = tokio::time::sleep_until(last_frame + WEBSOCKET_IDLE_TIMEOUT) => return,
            sent = async {
                tokio::time::sleep_until(last_frame + WEBSOCKET_PING_AFTER).await;
                outbound.send(SocketOutput::Ping).await
            }, if !ping_sent => {
                if sent.is_err() {
                    return;
                }
                ping_sent = true;
            }
        }
    }
}

fn bounded_subagent_runs(
    runs: &[BackgroundSubagentSnapshot],
    session_id: SessionId,
) -> Vec<BackgroundSubagentSnapshot> {
    fn prefix(value: &str, limit: usize) -> String {
        value[..value.floor_char_boundary(limit)].to_owned()
    }

    // Every active run must keep its steering ID, even when completed history fills the list.
    // The workspace's persisted task file can contain runs from several sessions.
    let session_id = session_id.to_string();
    let mut ordered = runs
        .iter()
        .filter(|run| run.parent_session_id.as_deref() == Some(session_id.as_str()))
        .collect::<Vec<_>>();
    ordered.sort_unstable_by_key(|run| {
        (
            !matches!(
                run.status,
                BackgroundSubagentStatus::Running | BackgroundSubagentStatus::Cancelling
            ),
            std::cmp::Reverse(run.started_at_ms),
            run.task_id.as_str(),
        )
    });
    ordered
        .into_iter()
        .filter(|run| run.task_id.len() <= SUBAGENT_METADATA_BYTES)
        .take(MAX_BACKGROUND_SUBAGENT_TASKS)
        .map(|run| BackgroundSubagentSnapshot {
            task_id: run.task_id.clone(),
            parent_session_id: None,
            kind: run.kind,
            status: run.status,
            steps: run
                .steps
                .iter()
                .take(MAX_SUBAGENT_TASKS)
                .map(|step| SubagentStepSnapshot {
                    id: prefix(&step.id, SUBAGENT_METADATA_BYTES),
                    agent: prefix(&step.agent, SUBAGENT_METADATA_BYTES),
                    prompt: prefix(&step.prompt, SUBAGENT_DETAIL_BYTES),
                    cwd: step
                        .cwd
                        .as_deref()
                        .and_then(std::path::Path::to_str)
                        .filter(|cwd| cwd.len() <= SUBAGENT_METADATA_BYTES)
                        .map(Into::into),
                    owns: step
                        .owns
                        .iter()
                        .take(64)
                        .map(|entry| prefix(entry, SUBAGENT_METADATA_BYTES))
                        .collect(),
                    status: step.status,
                    model: step
                        .model
                        .as_deref()
                        .map(|value| prefix(value, SUBAGENT_METADATA_BYTES)),
                    model_source: step
                        .model_source
                        .as_deref()
                        .map(|value| prefix(value, SUBAGENT_METADATA_BYTES)),
                    branch: step
                        .branch
                        .as_deref()
                        .map(|value| prefix(value, SUBAGENT_METADATA_BYTES)),
                    output: step
                        .output
                        .as_deref()
                        .map(|value| prefix(value, SUBAGENT_OUTPUT_BYTES)),
                    error: step
                        .error
                        .as_deref()
                        .map(|value| prefix(value, SUBAGENT_OUTPUT_BYTES)),
                    started_at_ms: step.started_at_ms,
                    ended_at_ms: step.ended_at_ms,
                    activity: step
                        .activity
                        .as_deref()
                        .map(|value| prefix(value, SUBAGENT_METADATA_BYTES)),
                    log: step
                        .log
                        .iter()
                        .map(|entry| prefix(entry, SUBAGENT_METADATA_BYTES))
                        .collect(),
                    turns: step.turns,
                    tool_calls: step.tool_calls,
                    tokens: step.tokens,
                    value: None,
                    last_progress_at_ms: step.last_progress_at_ms,
                    history_revision: step.history_revision,
                })
                .collect(),
            output: run
                .output
                .as_deref()
                .map(|value| prefix(value, SUBAGENT_OUTPUT_BYTES)),
            error: run
                .error
                .as_deref()
                .map(|value| prefix(value, SUBAGENT_OUTPUT_BYTES)),
            started_at_ms: run.started_at_ms,
            ended_at_ms: run.ended_at_ms,
            origin: run
                .origin
                .as_deref()
                .map(|origin| prefix(origin, SUBAGENT_METADATA_BYTES)),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn websocket_connection(
    socket: WebSocket,
    session: SessionHandle,
    (sessions, host_tasks): (SessionService, crate::server::host_tasks::HostTasks),
    grants: Arc<SessionGrantStore>,
    principal: AuthenticatedPrincipal,
    author: crate::protocol::MessageAuthor,
    mut revocations: broadcast::Receiver<SessionGrantId>,
    options: SessionWebSocketQuery,
    access: Option<axum::Extension<super::pairing::remote::SocketAccess>>,
    ws_queues: Arc<WsQueueMetrics>,
) {
    let is_owner = matches!(principal, AuthenticatedPrincipal::Owner);
    let resume_after = options.after;
    // Register presence before subscribing so peers see the join and snapshots
    // include this connection immediately.
    let participant_lease = session.participants.attach(author.clone());
    // Install the new owner before subscribing so its initial snapshot
    // includes interactions left pending on the previous connection.
    let lease = options
        .host_coordination
        .then(|| HostCoordinationLease(session.host_coordination.attach()));
    let host_coordination = lease.as_ref().map(|lease| &lease.0);
    let stream_subagents = options.subagents
        && !matches!(
            &principal,
            AuthenticatedPrincipal::Grant { grant, .. }
                if matches!(
                    grant.permission,
                    SessionGrantPermission::View | SessionGrantPermission::Message
                )
        );
    let attached_session_id = session.session_id();
    let grant_id = match &principal {
        AuthenticatedPrincipal::Grant { grant, .. } => Some(grant.id),
        AuthenticatedPrincipal::Owner | AuthenticatedPrincipal::Paired(_) => None,
    };
    let connection_revoked = Arc::new(AtomicBool::new(false));
    let (session_shutdown_updates, mut session_shutdown) = watch::channel(session.shutdown.clone());
    let mut subscription = session.subscribe_from(resume_after);
    let initial_cursor = subscription.base_cursor;
    let (outbound_sender, mut outbound_receiver) = mpsc::channel(SOCKET_OUTBOUND_CAPACITY);
    let outbound = SocketOutbound::new(outbound_sender, ws_queues);
    let (subscription_switches, mut subscription_switch_receiver) = mpsc::channel(1);
    let event_sender = outbound.clone();
    let mut event_session_id = session.session_id();
    let mut event_session = session.clone();
    let event_task = tokio::spawn(async move {
        let mut prepared_session = None;
        let mut paused = false;
        let mut last_event_cursor = Some(resume_after.unwrap_or(initial_cursor));
        let mut subagent_runs = stream_subagents.then(|| event_session.subagent_runs.clone());
        let mut send_subagent_snapshot = true;
        let mut next_subagent_update = Instant::now();
        loop {
            tokio::select! {
                biased;
                switch = subscription_switch_receiver.recv() => {
                    let Some(switch) = switch else {
                        break;
                    };
                    match switch {
                        SubscriptionSwitch::Prepare { session, acknowledged } => {
                            loop {
                                match drain_subscription_pending(
                                    &event_sender,
                                    event_session_id,
                                    &mut subscription,
                                    &mut last_event_cursor,
                                ).await {
                                    DrainSubscriptionResult::CaughtUp => break,
                                    DrainSubscriptionResult::Lagged => {
                                        if !recover_event_subscription(
                                            &event_sender,
                                            &event_session,
                                            &mut subscription,
                                            &mut last_event_cursor,
                                        ).await {
                                            return;
                                        }
                                    }
                                    DrainSubscriptionResult::Closed => return,
                                }
                            }
                            prepared_session = Some(*session);
                            paused = true;
                            let _ = acknowledged.send(());
                        }
                        SubscriptionSwitch::Activate { acknowledged } => {
                            if let Some(session) = prepared_session.take() {
                                event_session_id = session.session_id();
                                event_session = session;
                                session_shutdown_updates.send_replace(event_session.shutdown.clone());
                                subscription = event_session.subscribe_from(None);
                                last_event_cursor = Some(subscription.base_cursor);
                                subagent_runs = stream_subagents.then(|| event_session.subagent_runs.clone());
                                send_subagent_snapshot = true;
                            }
                            paused = false;
                            let _ = acknowledged.send(());
                        }
                    }
                }
                runs = async {
                    let runs = subagent_runs.as_mut()?;
                    if !send_subagent_snapshot {
                        tokio::time::sleep_until(next_subagent_update).await;
                        runs.changed().await.ok()?;
                    }
                    Some(bounded_subagent_runs(&runs.borrow_and_update(), event_session_id))
                }, if !paused && subagent_runs.is_some() => {
                    let Some(runs) = runs else {
                        subagent_runs = None;
                        continue;
                    };
                    send_subagent_snapshot = false;
                    next_subagent_update = Instant::now() + SUBAGENT_SNAPSHOT_INTERVAL;
                    // This is a live view, independent of the durable session event cursor.
                    let record = RpcOutputRecord::Event(serde_json::json!({
                        "type": EVENT_SUBAGENT_RUNS,
                        "sessionId": event_session_id,
                        "runs": runs,
                    }));
                    if event_sender.send(SocketOutput::SessionEvent {
                        session_id: event_session_id,
                        record: SessionOutput::Record(record),
                    }).await.is_err() {
                        break;
                    }
                }
                event = subscription.recv_published(), if !paused => {
                    match event {
                        Ok(event) => {
                            if !send_published_event(
                                &event_sender,
                                event_session_id,
                                event,
                                &mut last_event_cursor,
                            ).await {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            if !recover_event_subscription(
                                &event_sender,
                                &event_session,
                                &mut subscription,
                                &mut last_event_cursor,
                            ).await {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    let (mut socket_sender, mut socket_receiver) = socket.split();
    let writer_revoked = Arc::clone(&connection_revoked);
    let writer_coordinator = host_coordination.cloned();
    let writer_extensions = options.vanora_extensions;
    let history_format = if options.pi_history {
        crate::runtime::session_rpc::SessionHistoryFormat::PiJsonl
    } else {
        crate::runtime::session_rpc::SessionHistoryFormat::VanoraWebSocket
    };
    let mut writer_session_id = session.session_id();
    let writer_metrics = Arc::clone(&outbound.metrics);
    let mut writer_task = tokio::spawn(async move {
        loop {
            let Some(output) = outbound_receiver.recv().await else {
                break;
            };
            writer_metrics.dequeued(output.queued_bytes());
            if writer_revoked.load(Ordering::SeqCst) {
                let _ = socket_sender.send(Message::Close(None)).await;
                break;
            }
            let message = match output {
                SocketOutput::Record(record) => {
                    let Some(message) = websocket_output_message(&record) else {
                        break;
                    };
                    message
                }
                SocketOutput::SessionEvent { session_id, record } => {
                    if session_id != writer_session_id {
                        continue;
                    }
                    let message = match record {
                        SessionOutput::Record(RpcOutputRecord::InteractionRequest(request))
                            if matches!(request.kind, InteractionKind::HostCoordination { .. })
                                && !writer_coordinator
                                    .as_ref()
                                    .is_some_and(HostCoordinationTicket::is_active) =>
                        {
                            continue;
                        }
                        // Warnings and edit previews reach only clients that
                        // asked for Vanora's extensions to the Pi stream.
                        SessionOutput::Record(RpcOutputRecord::Event(event))
                            if !writer_extensions
                                && crate::runtime::pi_events::is_vanora_extension_record(
                                    &event,
                                ) =>
                        {
                            continue;
                        }
                        SessionOutput::Record(record) => websocket_output_message(&record),
                        SessionOutput::Event {
                            cursor,
                            replayed,
                            event,
                        } => session_event_message(session_id, cursor, replayed, &event),
                    };
                    let Some(message) = message else {
                        break;
                    };
                    message
                }
                SocketOutput::SetSession {
                    session_id,
                    acknowledged,
                } => {
                    writer_session_id = session_id;
                    let _ = acknowledged.send(());
                    continue;
                }
                SocketOutput::Ping => Message::Ping(Default::default()),
                SocketOutput::Flush => {
                    if socket_sender.flush().await.is_err() {
                        break;
                    }
                    continue;
                }
                SocketOutput::Close => {
                    let _ = socket_sender.send(Message::Close(None)).await;
                    break;
                }
            };
            if socket_sender.send(message).await.is_err() {
                break;
            }
        }
    });

    let (requests, request_receiver) = mpsc::channel::<SocketInput>(SOCKET_INBOUND_CAPACITY);
    let paired_input_store =
        matches!(principal, AuthenticatedPrincipal::Paired(_)).then(|| Arc::clone(&grants));
    let dispatch_task = tokio::spawn(dispatch_requests(
        request_receiver,
        session,
        outbound.clone(),
        sessions,
        host_tasks,
        subscription_switches,
        SocketDispatchAccess {
            host_coordination: host_coordination.cloned(),
            grants: Arc::clone(&grants),
            paired_input_store,
            auth: WorkerRequestAuth {
                author: Some(author),
                is_owner,
                history_format,
            },
            participant_lease,
        },
    ));
    let grant_recheck_at = tokio::time::Instant::now() + grant_recheck_delay(&principal);
    let mut grant_recheck =
        tokio::time::interval_at(grant_recheck_at, std::time::Duration::from_secs(1));
    grant_recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let (received_frame, frame_activity) = watch::channel(tokio::time::Instant::now());
    let read_socket = async {
        loop {
            tokio::select! {
                revocation = revocations.recv(), if grant_id.is_some() => {
                    match revocation {
                        Ok(revoked_id) if Some(revoked_id) == grant_id => {
                            connection_revoked.store(true, Ordering::SeqCst);
                            let _ = outbound.try_send(SocketOutput::Close);
                            break;
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            match active_grant_for_connection(&principal, attached_session_id, &grants) {
                                Ok(Some(_)) => {}
                                Ok(None) | Err(_) => {
                                    connection_revoked.store(true, Ordering::SeqCst);
                                    let _ = outbound.try_send(SocketOutput::Close);
                                    break;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            connection_revoked.store(true, Ordering::SeqCst);
                            let _ = outbound.try_send(SocketOutput::Close);
                            break;
                        }
                    }
                }
                _ = grant_recheck.tick() => {
                    if let AuthenticatedPrincipal::Paired(id) = &principal
                        && !matches!(grants.lan_device_active(id), Ok(true))
                    {
                        connection_revoked.store(true, Ordering::SeqCst);
                        let _ = outbound.try_send(SocketOutput::Close);
                        break;
                    }
                    if matches!(&principal, AuthenticatedPrincipal::Grant { .. }) {
                        match active_grant_for_connection(&principal, attached_session_id, &grants) {
                            Ok(Some(_)) => {}
                            Ok(None) | Err(_) => {
                                connection_revoked.store(true, Ordering::SeqCst);
                                let _ = outbound.try_send(SocketOutput::Close);
                                break;
                            }
                        }
                    }
                }
                result = socket_receiver.next() => {
                    let Some(Ok(message)) = result else {
                        break;
                    };
                    received_frame.send_replace(tokio::time::Instant::now());
                    match message {
                        Message::Text(text) => match parse_websocket_input(text.as_str()) {
                            Ok(input) => {
                                let (record, request_id, isolated) = match input {
                                    RpcWebSocketInput::Request(envelope) => (
                                        RpcInputRecord::Command(envelope.command),
                                        Some(envelope.request_id),
                                        envelope.request_type == RpcRequestType::IsolatedPrompt,
                                    ),
                                    RpcWebSocketInput::Record(record) => (record, None, false),
                                    RpcWebSocketInput::SideQuestion(request) => {
                                        // A side question asks the model with the whole
                                        // conversation, like a prompt that writes nothing,
                                        // so guests who cannot prompt cannot ask one.
                                        let allowed = match &principal {
                                            AuthenticatedPrincipal::Owner
                                            | AuthenticatedPrincipal::Paired(_) => true,
                                            AuthenticatedPrincipal::Grant { grant, .. } => {
                                                grant.permission == SessionGrantPermission::Full
                                            }
                                        };
                                        if !allowed {
                                            let response = RpcOutputRecord::Response(RpcResponse::failure(
                                                request.id().map(str::to_owned),
                                                request.command_name(),
                                                "permission denied: grant does not allow side questions",
                                            ));
                                            if outbound.send(SocketOutput::Record(response)).await.is_err() {
                                                break;
                                            }
                                            continue;
                                        }
                                        if requests.send(SocketInput::SideQuestion(request)).await.is_err() {
                                            break;
                                        }
                                        continue;
                                    }
                                };
                                if isolated && !matches!(&record, RpcInputRecord::Command(RpcCommand::Prompt { .. })) {
                                    let (id, command) = rpc_correlation(&record);
                                    let response = RpcOutputRecord::Response(RpcResponse::failure(
                                        id, command, "an isolated prompt envelope accepts only a prompt command",
                                    ));
                                    if outbound.send(SocketOutput::Record(response)).await.is_err() {
                                        break;
                                    }
                                    continue;
                                }
                                if is_host_coordination_reply(&record)
                                    && !host_coordination.is_some_and(HostCoordinationTicket::is_active)
                                {
                                    let (id, command) = rpc_correlation(&record);
                                    if outbound.send(SocketOutput::Record(RpcOutputRecord::Response(
                                        RpcResponse::failure(id, command, "This connection does not coordinate Host tasks"),
                                    ))).await.is_err() {
                                        break;
                                    }
                                    continue;
                                }
                                if request_id.as_deref().is_some_and(|request_id| {
                                    request_id.trim().is_empty()
                                        || request_id.len() > MAX_RPC_REQUEST_ID_BYTES
                                }) {
                                    let (id, command) = rpc_correlation(&record);
                                    let response = RpcOutputRecord::Response(RpcResponse::failure(
                                        id,
                                        command,
                                        format!(
                                            "requestId must contain 1 to {MAX_RPC_REQUEST_ID_BYTES} UTF-8 bytes"
                                        ),
                                    ));
                                    if outbound.send(SocketOutput::Record(response)).await.is_err() {
                                        break;
                                    }
                                    continue;
                                }
                                match authorize_rpc_input(&principal, &record, attached_session_id, &grants) {
                                    Ok(RpcAccess::Allowed) => {
                                        // View grants are restricted to read-only RPCs, which are
                                        // naturally idempotent. Skipping the shared mutating ledger
                                        // prevents a view-only peer from starving owner/full
                                        // requests across the 1,024-entry retention window.
                                        let request_id = if matches!(
                                            &principal,
                                            AuthenticatedPrincipal::Grant { grant, .. }
                                                if grant.permission == SessionGrantPermission::View
                                        ) {
                                            None
                                        } else {
                                            request_id
                                        };
                                        if requests.send(SocketInput::Rpc(SocketRpcRequest { record, request_id, isolated })).await.is_err() {
                                            break;
                                        }
                                    }
                                    Ok(RpcAccess::Forbidden) => {
                                        let (id, command) = rpc_correlation(&record);
                                        let response = RpcOutputRecord::Response(RpcResponse::failure(
                                            id,
                                            command,
                                            "permission denied: grant does not allow this RPC",
                                        ));
                                        if outbound.send(SocketOutput::Record(response)).await.is_err() {
                                            break;
                                        }
                                    }
                                    Ok(RpcAccess::Revoked) | Err(_) => {
                                        connection_revoked.store(true, Ordering::SeqCst);
                                        let _ = outbound.try_send(SocketOutput::Close);
                                        break;
                                    }
                                }
                            }
                            Err(response) => {
                                let record = RpcOutputRecord::Response(*response);
                                if outbound.send(SocketOutput::Record(record)).await.is_err() {
                                    break;
                                }
                            }
                        },
                        Message::Binary(_) => {
                            let record = RpcOutputRecord::Response(RpcResponse::failure(
                                None,
                                "parse",
                                "binary WebSocket messages are not accepted; send a JSON text record",
                            ));
                            if outbound.send(SocketOutput::Record(record)).await.is_err() {
                                break;
                            }
                        }
                        Message::Ping(_) => {
                            if outbound.send(SocketOutput::Flush).await.is_err() {
                                break;
                            }
                        }
                        Message::Pong(_) => {}
                        Message::Close(_) => break,
                    }
                }
                _ = &mut writer_task => break,
            }
        }
    };
    tokio::select! {
        biased;
        _ = super::pairing::remote::revoked(access) => {
            connection_revoked.store(true, Ordering::SeqCst);
            let _ = outbound.try_send(SocketOutput::Close);
        }
        _ = wait_for_attached_worker_stop(&mut session_shutdown) => {
            connection_revoked.store(true, Ordering::SeqCst);
            let _ = outbound.try_send(SocketOutput::Close);
        }
        () = read_socket => {}
        // This deadline also cancels reads stalled on an output or command queue.
        () = wait_for_websocket_idle(frame_activity, &outbound.sender) => {}
    }

    let revoked = connection_revoked.load(Ordering::SeqCst);
    drop(requests);
    dispatch_task.abort();
    event_task.abort();
    if revoked {
        if tokio::time::timeout(std::time::Duration::from_secs(1), &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
        }
    } else {
        writer_task.abort();
    }
}

/// Wait for the currently attached worker, following owner session switches.
async fn wait_for_attached_worker_stop(
    shutdown_updates: &mut watch::Receiver<watch::Receiver<bool>>,
) {
    loop {
        let mut worker_shutdown = shutdown_updates.borrow_and_update().clone();
        tokio::select! {
            biased;
            changed = shutdown_updates.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = wait_for_worker_shutdown(&mut worker_shutdown) => return,
        }
    }
}

async fn switch_websocket_session(
    current_session: &mut SessionHandle,
    new_session: SessionHandle,
    outbound: &SocketOutbound,
    subscription_switches: &mpsc::Sender<SubscriptionSwitch>,
) -> bool {
    let (prepare_acknowledged, prepare_response) = oneshot::channel();
    if subscription_switches
        .send(SubscriptionSwitch::Prepare {
            session: Box::new(new_session.clone()),
            acknowledged: prepare_acknowledged,
        })
        .await
        .is_err()
        || prepare_response.await.is_err()
    {
        return false;
    }

    let (session_acknowledged, session_response) = oneshot::channel();
    if outbound
        .send(SocketOutput::SetSession {
            session_id: new_session.session_id(),
            acknowledged: session_acknowledged,
        })
        .await
        .is_err()
        || session_response.await.is_err()
    {
        return false;
    }

    let (activate_acknowledged, activate_response) = oneshot::channel();
    if subscription_switches
        .send(SubscriptionSwitch::Activate {
            acknowledged: activate_acknowledged,
        })
        .await
        .is_err()
        || activate_response.await.is_err()
    {
        return false;
    }

    *current_session = new_session;
    true
}

async fn dispatch_requests(
    mut requests: mpsc::Receiver<SocketInput>,
    mut session: SessionHandle,
    outbound: SocketOutbound,
    sessions: SessionService,
    host_tasks: crate::server::host_tasks::HostTasks,
    subscription_switches: mpsc::Sender<SubscriptionSwitch>,
    access: SocketDispatchAccess,
) {
    let SocketDispatchAccess {
        host_coordination,
        grants,
        paired_input_store,
        auth,
        mut participant_lease,
    } = access;
    let mut replies = FuturesUnordered::new();
    let mut side_questions = ConnectionSideQuestions::default();
    loop {
        let input = tokio::select! {
            biased;
            Some(reply) = replies.next() => {
                if !send_socket_reply(&outbound, reply).await {
                    return;
                }
                continue;
            }
            input = requests.recv(), if replies.len() < SOCKET_INBOUND_CAPACITY => input,
        };
        let Some(input) = input else {
            return;
        };
        let input = match input {
            SocketInput::Rpc(input) => input,
            SocketInput::SideQuestion(request) => {
                if !side_questions
                    .handle(request, &session, &outbound.sender)
                    .await
                {
                    return;
                }
                continue;
            }
        };
        let SocketRpcRequest {
            record,
            request_id,
            isolated,
        } = input;
        if !host_task_rpc_allowed(&record)
            && !matches!(host_tasks.for_session(session.session_id()).await, Ok(None))
        {
            let (id, command) = rpc_correlation(&record);
            let response = RpcOutputRecord::Response(RpcResponse::failure(
                id,
                command,
                "This session belongs to a Host task. Use its task controls to act on the run.",
            ));
            if outbound.send(SocketOutput::Record(response)).await.is_err() {
                break;
            }
            continue;
        }
        // A session its embedder registered replaces the conversation in its
        // worker instead, the way `vanora --mode rpc` does.
        let switches_session = !session.in_place_sessions
            && matches!(
                &record,
                RpcInputRecord::Command(
                    RpcCommand::NewSession { .. }
                        | RpcCommand::Fork { .. }
                        | RpcCommand::Clone { .. }
                )
            );
        if switches_session && host_coordination.is_some() {
            let (id, command) = rpc_correlation(&record);
            let response = RpcOutputRecord::Response(RpcResponse::failure(
                id,
                command,
                if host_coordination.is_some() {
                    "Open a new session connection to switch the Host-coordinating frontend."
                } else {
                    "Open a new session connection to switch the Computer Use frontend."
                },
            ));
            if outbound.send(SocketOutput::Record(response)).await.is_err() {
                break;
            }
            continue;
        }
        if switches_session && request_id.is_some() {
            let (id, command) = rpc_correlation(&record);
            let response = RpcOutputRecord::Response(RpcResponse::failure(
                id,
                command,
                "requestId is not supported for new_session, fork, or clone; use the raw command form",
            ));
            if outbound.send(SocketOutput::Record(response)).await.is_err() {
                break;
            }
            continue;
        }
        if switches_session {
            // These commands change what subsequent frames refer to. Send
            // replies from the old session before rebinding the connection.
            while let Some(reply) = replies.next().await {
                if !send_socket_reply(&outbound, reply).await {
                    return;
                }
            }
        }
        if !session.in_place_sessions
            && let RpcInputRecord::Command(RpcCommand::NewSession { id, parent_session }) = &record
        {
            let id = id.clone();
            let parent_session = parent_session.clone();
            let prepare_result =
                request_session_command(&session, RpcCommand::Abort { id: None }).await;
            if let Err(error) = prepare_result {
                let response = RpcOutputRecord::Response(RpcResponse::failure(
                    id,
                    "new_session",
                    format!("could not settle the current session: {error:#}"),
                ));
                if outbound.send(SocketOutput::Record(response)).await.is_err() {
                    break;
                }
                continue;
            }

            let clear_result =
                request_session_command(&session, RpcCommand::ClearQueue { id: None }).await;
            if let Err(error) = clear_result {
                let response = RpcOutputRecord::Response(RpcResponse::failure(
                    id,
                    "new_session",
                    format!("could not clear the current session queue: {error:#}"),
                ));
                if outbound.send(SocketOutput::Record(response)).await.is_err() {
                    break;
                }
                continue;
            }

            let new_session = match sessions
                .create_workspace_session_with_parent(
                    SessionId::new(),
                    session.session_reader.working_directory(),
                    parent_session.as_deref(),
                )
                .await
            {
                Ok(session) => session,
                Err(error) => {
                    let response = RpcOutputRecord::Response(RpcResponse::failure(
                        id,
                        "new_session",
                        format!("could not create a new session: {error:#}"),
                    ));
                    if outbound.send(SocketOutput::Record(response)).await.is_err() {
                        break;
                    }
                    continue;
                }
            };

            if !switch_websocket_session(
                &mut session,
                new_session,
                &outbound,
                &subscription_switches,
            )
            .await
            {
                break;
            }
            if let Some(author) = auth.author.clone() {
                drop(participant_lease);
                participant_lease = session.participants.attach(author);
            }
            let response = RpcOutputRecord::Response(RpcResponse::success(
                id.clone(),
                "new_session",
                Some(
                    serde_json::to_value(crate::protocol::NewSessionResult {
                        cancelled: false,
                        session_id: Some(session.session_id().to_string()),
                    })
                    .expect("new session result is serializable"),
                ),
            ));
            if outbound.send(SocketOutput::Record(response)).await.is_err() {
                break;
            }
            continue;
        }

        let (id, command) = match &record {
            RpcInputRecord::Command(command) => (
                command.id().map(str::to_owned),
                command.command_name().to_owned(),
            ),
            RpcInputRecord::InteractionResponse(_) => (None, "interaction_response".to_owned()),
        };
        if let Some(grants) = paired_input_store.as_ref()
            && can_influence_prompt(&record)
        {
            session.computer_use.disable_for_shared_session();
            let grants = Arc::clone(grants);
            let session_id = session.session_id();
            if !matches!(
                tokio::task::spawn_blocking(
                    move || grants.record_desktop_shared_session(session_id)
                )
                .await,
                Ok(Ok(()))
            ) {
                let response = RpcOutputRecord::Response(RpcResponse::failure(
                    id,
                    command,
                    "Could not record the shared session's desktop restrictions",
                ));
                if outbound.send(SocketOutput::Record(response)).await.is_err() {
                    break;
                }
                continue;
            }
        }
        if let RpcInputRecord::Command(RpcCommand::SendTeamMessage {
            session: target, ..
        }) = &record
        {
            let source_id = session.session_id();
            let source_restricted =
                paired_input_store.is_some() || !session.computer_use.is_available() || {
                    let grants = Arc::clone(&grants);
                    matches!(
                        tokio::task::spawn_blocking(move || {
                            grants.desktop_access_restricted(source_id)
                        })
                        .await,
                        Ok(Ok(true))
                    )
                };
            if source_restricted
                && let Some(target_id) = session
                    .team
                    .resolve_target_session_id(&source_id.to_string(), target)
            {
                if let Some(target_handle) = sessions.supervisor.get(target_id) {
                    target_handle.computer_use.disable_for_shared_session();
                }
                let grants = Arc::clone(&grants);
                if !matches!(
                    tokio::task::spawn_blocking(move || {
                        grants.record_desktop_shared_session(target_id)
                    })
                    .await,
                    Ok(Ok(()))
                ) {
                    let response = RpcOutputRecord::Response(RpcResponse::failure(
                        id,
                        command,
                        "Could not record the team target session's desktop restrictions",
                    ));
                    if outbound.send(SocketOutput::Record(response)).await.is_err() {
                        break;
                    }
                    continue;
                }
            }
        }
        if session.is_busy()
            && matches!(
                &record,
                RpcInputRecord::Command(RpcCommand::Fork { .. } | RpcCommand::Clone { .. })
            )
        {
            let response = RpcOutputRecord::Response(RpcResponse::failure(
                id,
                command.clone(),
                format!("{command} requires an idle agent session"),
            ));
            if outbound.send(SocketOutput::Record(response)).await.is_err() {
                break;
            }
            continue;
        }
        let fork_result = match &record {
            _ if session.in_place_sessions => None,
            RpcInputRecord::Command(RpcCommand::Fork { entry_id, .. }) => {
                let result = match entry_id.parse::<EntryId>() {
                    Ok(entry_id) => sessions
                        .fork_session_restricted(
                            session.session_id(),
                            Some(entry_id),
                            Some(SessionForkPosition::Before),
                            &grants,
                            paired_input_store.is_some(),
                        )
                        .await
                        .map_err(fork_session_error_text),
                    Err(error) => Err(error.to_string()),
                };
                Some((result, true))
            }
            RpcInputRecord::Command(RpcCommand::Clone { .. }) => {
                let result = sessions
                    .fork_session_restricted(
                        session.session_id(),
                        None,
                        Some(SessionForkPosition::At),
                        &grants,
                        paired_input_store.is_some(),
                    )
                    .await
                    .map_err(fork_session_error_text);
                Some((result, false))
            }
            _ => None,
        };
        if let Some((result, include_text)) = fork_result {
            match result {
                Ok((new_session, selected_text, selected_images)) => {
                    let response = RpcOutputRecord::Response(fork_rpc_response(
                        id,
                        command,
                        new_session.session_id(),
                        selected_text,
                        selected_images,
                        include_text,
                    ));
                    if !switch_websocket_session(
                        &mut session,
                        new_session,
                        &outbound,
                        &subscription_switches,
                    )
                    .await
                    {
                        break;
                    }
                    if let Some(author) = auth.author.clone() {
                        drop(participant_lease);
                        participant_lease = session.participants.attach(author);
                    }
                    if outbound.send(SocketOutput::Record(response)).await.is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let response =
                        RpcOutputRecord::Response(RpcResponse::failure(id, command, error));
                    if outbound.send(SocketOutput::Record(response)).await.is_err() {
                        break;
                    }
                }
            }
            continue;
        }
        // Enqueue in socket order so an immediate abort cannot overtake the
        // work it cancels. Await replies independently so a long request
        // cannot prevent the worker from receiving that abort or a read.
        let reply = enqueue_socket_request(
            &session,
            request_id,
            record,
            host_coordination.clone(),
            auth.clone(),
            isolated,
        )
        .await;
        replies.push(resolve_socket_reply(reply, id, command));
    }
}

fn host_task_rpc_allowed(record: &RpcInputRecord) -> bool {
    matches!(
        record,
        RpcInputRecord::InteractionResponse(_)
            | RpcInputRecord::Command(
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
                    | RpcCommand::ReplyInteraction { .. }
                    | RpcCommand::GetTeam { .. }
                    | RpcCommand::GetWorkflows { .. }
                    | RpcCommand::GetProcesses { .. }
            )
    )
}

fn can_influence_prompt(record: &RpcInputRecord) -> bool {
    if matches!(record, RpcInputRecord::Command(RpcCommand::SetGoal { input, .. })
        if input["action"] == "read_objective")
    {
        return false;
    }
    matches!(
        record,
        RpcInputRecord::InteractionResponse(_)
            | RpcInputRecord::Command(
                RpcCommand::Prompt { .. }
                    | RpcCommand::Steer { .. }
                    | RpcCommand::FollowUp { .. }
                    | RpcCommand::ReplyInteraction { .. }
                    | RpcCommand::SetGoal { .. }
                    | RpcCommand::SetPlan { .. }
                    | RpcCommand::Bash { .. }
                    | RpcCommand::NavigateTree { .. }
                    | RpcCommand::Checkpoint { .. }
                    | RpcCommand::Compact { .. }
                    | RpcCommand::SendSubagentMessage { .. }
                    | RpcCommand::JoinTeam { .. }
                    | RpcCommand::SendTeamMessage { .. }
                    | RpcCommand::ReloadWorkspaceResources { .. }
                    | RpcCommand::SetPermissionPreset { .. }
                    | RpcCommand::SetPermissions { .. }
            )
    )
}

async fn send_socket_reply(outbound: &SocketOutbound, reply: Option<RpcOutputRecord>) -> bool {
    match reply {
        Some(reply) => outbound.send(SocketOutput::Record(reply)).await.is_ok(),
        None => true,
    }
}

async fn request_session_command(session: &SessionHandle, command: RpcCommand) -> Result<()> {
    if let Some(RpcOutputRecord::Response(response)) =
        session.request(RpcInputRecord::Command(command)).await?
        && !response.success
    {
        bail!(
            "{}",
            response
                .error
                .unwrap_or_else(|| "the session rejected the command".to_owned())
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn host_dispatch_requires_the_matching_frontend_capability() {
        let legacy: super::SessionWebSocketQuery =
            serde_json::from_value(serde_json::json!({"hostCoordination": true})).unwrap();
        assert!(!legacy.host_coordination);
        let current: super::SessionWebSocketQuery =
            serde_json::from_value(serde_json::json!({"hostDispatchV1": true})).unwrap();
        assert!(current.host_coordination);
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn control_outputs_are_classified_separately_from_session_events() {
        let response = SocketOutput::Record(RpcOutputRecord::Response(RpcResponse::success(
            None, "abort", None,
        )));
        assert!(response.is_control());
        let event = SocketOutput::SessionEvent {
            session_id: SessionId::new(),
            record: SessionOutput::Event {
                cursor: 1,
                replayed: false,
                event: Arc::new(SharedEvent::new(json!({"type": "message_update"})).unwrap()),
            },
        };
        assert!(!event.is_control());
        let interaction = SocketOutput::SessionEvent {
            session_id: SessionId::new(),
            record: SessionOutput::Record(RpcOutputRecord::InteractionRequest(
                crate::protocol::InteractionRequestMessage {
                    tool_call_id: None,
                    message_type: crate::protocol::InteractionRequestType::Request,
                    id: 7,
                    kind: crate::protocol::InteractionKind::Question {
                        question: "q".into(),
                        choices: Vec::new(),
                        questions: Vec::new(),
                        target: None,
                    },
                    deferred: false,
                    submission_ref: None,
                },
            )),
        };
        assert!(interaction.is_control());
    }

    #[tokio::test]
    async fn ordinary_outbound_waits_for_control_reserve_and_control_bypasses() {
        let metrics = Arc::new(WsQueueMetrics::default());
        let (sender, mut receiver) = mpsc::channel(18);
        let outbound = SocketOutbound::new(sender, metrics.clone());
        outbound.send(SocketOutput::Ping).await.unwrap();
        outbound.send(SocketOutput::Ping).await.unwrap();
        let (done_tx, mut done_rx) = oneshot::channel();
        let ordinary = outbound.clone();
        tokio::spawn(async move {
            ordinary
                .send(SocketOutput::Record(RpcOutputRecord::Event(
                    json!({"type": "message_update"}),
                )))
                .await
                .unwrap();
            let _ = done_tx.send(());
        });
        tokio::task::yield_now().await;
        assert!(
            done_rx.try_recv().is_err(),
            "ordinary event must wait while only control reserve slots remain"
        );
        assert!(outbound.send(SocketOutput::Close).await.is_ok());
        assert!(receiver.recv().await.is_some());
        metrics.dequeued(64);
        assert!(receiver.recv().await.is_some());
        metrics.dequeued(64);
        done_rx
            .await
            .expect("ordinary event wakes after capacity frees");
        assert!(receiver.recv().await.is_some());
    }

    #[tokio::test]
    async fn dropped_outbound_receiver_unblocks_waiting_ordinary_producer() {
        let metrics = Arc::new(WsQueueMetrics::default());
        let (sender, receiver) = mpsc::channel(18);
        let outbound = SocketOutbound::new(sender, metrics);
        outbound.send(SocketOutput::Ping).await.unwrap();
        outbound.send(SocketOutput::Ping).await.unwrap();
        let (done_tx, mut done_rx) = oneshot::channel();
        let ordinary = outbound.clone();
        tokio::spawn(async move {
            let failed = ordinary
                .send(SocketOutput::Record(RpcOutputRecord::Event(
                    json!({"type": "message_update"}),
                )))
                .await
                .is_err();
            let _ = done_tx.send(failed);
        });
        tokio::task::yield_now().await;
        assert!(
            done_rx.try_recv().is_err(),
            "ordinary event must wait while only control reserve slots remain"
        );
        drop(receiver);
        let failed = done_rx
            .await
            .expect("ordinary producer must be woken when the socket closes");
        assert!(failed, "ordinary send must fail after the socket closes");
    }

    #[test]
    fn remote_subagent_snapshot_preserves_live_steering_ids_and_bounds_details() {
        use crate::runtime::{BackgroundSubagentKind, SubagentStepStatus};

        let session_id = SessionId::new();
        let long = "界".repeat(SUBAGENT_OUTPUT_BYTES);
        let step = SubagentStepSnapshot {
            id: "1".into(),
            agent: "worker".into(),
            prompt: long.clone(),
            cwd: None,
            owns: vec![long.clone()],
            status: SubagentStepStatus::Running,
            model: None,
            model_source: None,
            branch: None,
            output: Some(long.clone()),
            error: None,
            started_at_ms: Some(1),
            ended_at_ms: None,
            activity: Some(long.clone()),
            log: vec![long.clone()],
            turns: 2,
            tool_calls: 3,
            tokens: 400,
            value: None,
            last_progress_at_ms: None,
            history_revision: 9,
        };
        let mut runs = (0..MAX_BACKGROUND_SUBAGENT_TASKS)
            .map(|index| BackgroundSubagentSnapshot {
                task_id: format!("finished-{index}"),
                parent_session_id: Some(session_id.to_string()),
                kind: BackgroundSubagentKind::Single,
                status: BackgroundSubagentStatus::Completed,
                steps: Vec::new(),
                output: None,
                error: None,
                started_at_ms: 2,
                ended_at_ms: Some(3),
                origin: None,
            })
            .collect::<Vec<_>>();
        runs.push(BackgroundSubagentSnapshot {
            task_id: "subagent-host-00000001".into(),
            parent_session_id: Some(session_id.to_string()),
            kind: BackgroundSubagentKind::Parallel,
            status: BackgroundSubagentStatus::Running,
            steps: vec![step; MAX_SUBAGENT_TASKS + 1],
            output: Some(long.clone()),
            error: None,
            started_at_ms: 1,
            ended_at_ms: None,
            origin: Some(long),
        });

        let bounded = bounded_subagent_runs(&runs, session_id);
        assert_eq!(bounded.len(), MAX_BACKGROUND_SUBAGENT_TASKS);
        let current = &bounded[0];
        assert_eq!(current.task_id, "subagent-host-00000001");
        assert_eq!(current.steps.len(), MAX_SUBAGENT_TASKS);
        assert_eq!(current.steps[0].prompt.len(), SUBAGENT_DETAIL_BYTES - 1);
        // What the agents wrote keeps more, for the detail view.
        assert_eq!(
            current.output.as_deref().map(str::len),
            Some(SUBAGENT_OUTPUT_BYTES - 1)
        );
        assert_eq!(
            current.steps[0].output.as_deref(),
            current.output.as_deref()
        );
        // Progress fields are bounded like the other metadata.
        assert_eq!(
            current.steps[0].activity.as_deref().map(str::len),
            Some(SUBAGENT_METADATA_BYTES - 1)
        );
        assert_eq!(current.steps[0].log[0].len(), SUBAGENT_METADATA_BYTES - 1);
        assert_eq!(current.steps[0].owns[0].len(), SUBAGENT_METADATA_BYTES - 1);
        assert_eq!(
            (
                current.steps[0].turns,
                current.steps[0].tool_calls,
                current.steps[0].tokens,
                current.steps[0].history_revision
            ),
            (2, 3, 400, 9)
        );
        assert_eq!(
            current.origin.as_deref().map(str::len),
            Some(SUBAGENT_METADATA_BYTES - 1)
        );
    }

    #[test]
    fn oversized_responses_are_replaced_with_a_correlated_failure() {
        let response = RpcOutputRecord::Response(RpcResponse::success(
            Some("big".to_owned()),
            "get_messages",
            Some(json!("x".repeat(MAX_WEBSOCKET_MESSAGE_BYTES))),
        ));
        let Some(Message::Text(text)) = websocket_output_message(&response) else {
            panic!("an oversized response is replaced, not dropped");
        };
        let replacement: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
        assert_eq!(replacement["id"], "big");
        assert_eq!(replacement["success"], false);
        assert!(
            replacement["error"]
                .as_str()
                .unwrap()
                .contains("the WebSocket limit")
        );
    }

    #[tokio::test]
    async fn paired_device_websocket_rejects_export_html_while_owner_succeeds() {
        use crate::runtime::{SessionMetadata, SessionStore, ThinkingSelection};
        use axum::{Router, routing::get};

        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let store = SessionStore::project(workspace);
        let session_id = store
            .create(SessionMetadata::new(json!({
                "provider": "openai",
                "model": "gpt-4o-mini",
            })))
            .unwrap()
            .id;
        store
            .append(
                session_id,
                "message",
                json!({"type": "user", "payload": "export test"}),
            )
            .unwrap();
        let sessions = SessionService::new(
            store,
            crate::server::sessions::test_config::test_config(
                workspace,
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
        );
        let grants_path = workspace.join("grants.sqlite");
        let state =
            crate::server::http::lan_state_for_test(sessions.clone(), &grants_path).unwrap();
        let paired = crate::server::pairing::pair_device_for_test(&state.grants).unwrap();
        let owner_token = state.owner_token.to_string();

        let app = Router::new()
            .route(
                "/v2/health",
                get(|| async {
                    axum::Json(json!({
                        "status": "ok",
                        "protocolVersion": crate::protocol::PROTOCOL_VERSION,
                    }))
                }),
            )
            .route("/v2/sessions/{session_id}/ws", get(session_websocket))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let session_text = session_id.to_string();
        let paired_peer = crate::remote::RemotePeer::new(&url, &paired.bearer_token).unwrap();
        let (mut paired_writer, mut paired_reader) = paired_peer
            .connect_session(&session_text)
            .await
            .unwrap()
            .into_parts();
        let paired_out = workspace.join("paired.html");
        paired_writer
            .send_record(RpcInputRecord::Command(RpcCommand::ExportHtml {
                id: Some("paired-export".to_owned()),
                output_path: Some(paired_out.to_string_lossy().into_owned()),
            }))
            .await
            .unwrap();
        let paired_reply = loop {
            if let Some(RpcOutputRecord::Response(reply)) =
                paired_reader.receive_record().await.unwrap()
                && reply.id.as_deref() == Some("paired-export")
            {
                break reply;
            }
        };
        assert!(!paired_reply.success, "{paired_reply:?}");
        assert!(
            paired_reply
                .error
                .as_deref()
                .is_some_and(|err| err.contains("permission denied")),
            "{paired_reply:?}"
        );
        assert!(!paired_out.exists());
        paired_writer.close().await.unwrap();

        let owner_peer = crate::remote::RemotePeer::new(&url, &owner_token).unwrap();
        let (mut owner_writer, mut owner_reader) = owner_peer
            .connect_session(&session_text)
            .await
            .unwrap()
            .into_parts();
        let owner_out = workspace.join("owner.html");
        owner_writer
            .send_record(RpcInputRecord::Command(RpcCommand::ExportHtml {
                id: Some("owner-export".to_owned()),
                output_path: Some(owner_out.to_string_lossy().into_owned()),
            }))
            .await
            .unwrap();
        let owner_reply = loop {
            if let Some(RpcOutputRecord::Response(reply)) =
                owner_reader.receive_record().await.unwrap()
                && reply.id.as_deref() == Some("owner-export")
            {
                break reply;
            }
        };
        assert!(owner_reply.success, "{owner_reply:?}");
        assert!(owner_out.exists());
        owner_writer.close().await.unwrap();

        server.abort();
        let _ = server.await;
        sessions.shutdown_workers().await.unwrap();
    }

    #[test]
    fn can_influence_prompt_covers_mutating_and_permission_commands() {
        for command in [
            RpcCommand::Compact {
                id: None,
                custom_instructions: Some("summarize".to_owned()),
            },
            RpcCommand::SendSubagentMessage {
                id: None,
                task_id: "sub-1".to_owned(),
                message: "hello".to_owned(),
                mode: None,
            },
            RpcCommand::JoinTeam {
                id: None,
                team: Some("team".to_owned()),
            },
            RpcCommand::SendTeamMessage {
                id: None,
                session: "lead".to_owned(),
                message: "hello".to_owned(),
                mode: "steer".to_owned(),
            },
            RpcCommand::ReloadWorkspaceResources { id: None },
            RpcCommand::SetPermissionPreset {
                id: None,
                preset: crate::protocol::PermissionPreset::FullAccess,
            },
            RpcCommand::SetPermissions {
                id: None,
                preset: None,
                sandbox_mode: None,
                approval_policy: None,
                auto_review: Some(true),
                network_access: None,
            },
        ] {
            assert!(
                can_influence_prompt(&RpcInputRecord::Command(command.clone())),
                "{command:?} must mark paired session as shared"
            );
        }
        assert!(!can_influence_prompt(&RpcInputRecord::Command(
            RpcCommand::GetState { id: None }
        )));
        assert!(!can_influence_prompt(&RpcInputRecord::Command(
            RpcCommand::SetGoal {
                id: None,
                input: serde_json::json!({"action": "read_objective", "expected_goal_id": 1}),
            }
        )));
    }
}
