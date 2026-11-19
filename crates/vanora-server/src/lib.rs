//! Long-lived, transport-independent session workers for Vanora server mode.
//!
//! A worker owns exactly one [`AgentSession`]. Requests for that session are
//! serialized through its command queue, while runtime events are broadcast to
//! all connected clients. Network transports authenticate clients and enforce
//! session grants before calling [`SessionHandle::request`].

mod active_bash;
mod active_run;
mod compaction_activity;
mod durable;
mod grants;
mod rpc_request_store;
mod session_export;
mod session_history;
mod session_requests;

use active_run::ActiveRun;
use compaction_activity::{CompactionEvents, CompactionUpdate};
pub use durable::{
    AGENT_TASK_KIND, DurableManager, DurableSubmission, DurableTaskKind, WAIT_FOR_SIGNAL_TASK_KIND,
};
use rpc_request_store::{
    ExistingRequestState, PersistentClaim, RPC_REQUEST_LEDGER_CAPACITY, RPC_REQUEST_LEDGER_TTL,
    RpcRequestStore, RpcRequestStoreFactory,
};

use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
    future::Future,
    num::NonZeroUsize,
    path::PathBuf,
    pin::Pin,
    str::FromStr,
    sync::{
        Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::{
        Path, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use axum_server::tls_rustls::RustlsConfig;
use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use grants::{
    CreatedSessionGrant, InvalidGrantExpiry, SessionGrant, SessionGrantId, SessionGrantPermission,
    SessionGrantStore,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::{
    net::TcpListener,
    sync::{Mutex as AsyncMutex, broadcast, mpsc, oneshot, watch},
};
use uuid::Uuid;
use vanora_core::{
    AgentEvent, AgentQueueHandle, AgentQueueSnapshot, AgentQueueStatus, AgentSession,
    BashControlHandle, CancellationToken, EntryId, ImageContent, InteractionClient,
    InteractionEvent, InteractionIdAllocator, InteractionKind, InteractionReceiver,
    InteractionRequest, InteractionResponse as CoreInteractionResponse, ManualCompactionResult,
    ModelConfig, ModelCycleDirection, ModelRecord, PromptBehavior, PromptTemplates, QueueMode,
    RawImageContent, RetryControlHandle, RunConfig, SessionDefaults, SessionError,
    SessionForkPosition, SessionId, SessionNameHandle, SessionReadHandle, SessionReadSnapshot,
    SessionSnapshot, SessionStartConfig, SessionStore, SessionTreeOrder, SkillCatalog,
    ThinkingLevel, ThinkingSelection, VanoraSettings, configured_chat_models_with_config,
    parse_image_contents, pi_events::PiJsonEventMapper, pi_iso_timestamp,
};
use vanora_durable::{
    ConversationId, DurableTaskId, EntryRecord, SignalDelivery, SubmissionId, TaskRequestConflict,
};
use vanora_protocol::{
    COMMAND_ABORT, COMMAND_ABORT_BASH, COMMAND_ABORT_RETRY, COMMAND_BASH, COMMAND_CLEAR_QUEUE,
    COMMAND_CLONE, COMMAND_COMPACT, COMMAND_CYCLE_MODEL, COMMAND_CYCLE_THINKING_LEVEL,
    COMMAND_EXPORT_HTML, COMMAND_FOLLOW_UP, COMMAND_FORK, COMMAND_GET_AVAILABLE_MODELS,
    COMMAND_GET_AVAILABLE_THINKING_LEVELS, COMMAND_GET_COMMANDS, COMMAND_GET_ENTRIES,
    COMMAND_GET_FORK_MESSAGES, COMMAND_GET_LAST_ASSISTANT_TEXT, COMMAND_GET_MESSAGES,
    COMMAND_GET_SESSION_STATS, COMMAND_GET_STATE, COMMAND_GET_TREE, COMMAND_NEW_SESSION,
    COMMAND_PROMPT, COMMAND_REPLY_INTERACTION, COMMAND_SET_AUTO_COMPACTION, COMMAND_SET_AUTO_RETRY,
    COMMAND_SET_FOLLOW_UP_MODE, COMMAND_SET_MODEL, COMMAND_SET_SESSION_NAME,
    COMMAND_SET_STEERING_MODE, COMMAND_SET_THINKING_LEVEL, COMMAND_STEER, COMMAND_SWITCH_SESSION,
    CompactResult, ForkMessage, GetEntriesResult, GetForkMessagesResult,
    GetLastAssistantTextResult, GetMessagesResult, GetSessionStatsResult, GetTreeResult,
    InteractionKind as ProtocolInteractionKind, InteractionReplyStatus, InteractionRequestMessage,
    InteractionRequestType, InteractionResolvedMessage, InteractionResolvedType,
    InteractionResponse as ProtocolInteractionResponse, MAX_RPC_REQUEST_ID_BYTES,
    MAX_RPC_TREE_JSON_DEPTH, MAX_WEBSOCKET_MESSAGE_BYTES, MAX_WEBSOCKET_WRITE_BUFFER_BYTES,
    PROTOCOL_VERSION, RpcCommand, RpcCycleDirection, RpcInputRecord, RpcOutputRecord, RpcQueueMode,
    RpcResponse, RpcSessionState, RpcThinkingLevel, RpcWebSocketInput, SessionActiveBash,
    SessionActiveCompaction, SessionActiveRun, SessionArchiveResponse, SessionBashSummary,
    SessionCompactionSummary, SessionEventEnvelope, SessionEventType, SessionListItem,
    SessionRecentHistory, SessionRunOutcome, SessionRunSummary, SessionSettingChange,
    SessionSnapshotResponse, SessionStateChange, SessionStatsTokens, StreamingBehavior,
    serialized_json_size,
};

const EVENT_CAPACITY: usize = 256;
const EVENT_JOURNAL_CAPACITY: usize = 256;
const EVENT_JOURNAL_MAX_BYTES: usize = 8 * 1024 * 1024;
const EVENT_JOURNAL_MAX_RECORD_BYTES: usize = 256 * 1024;
const COMMAND_CAPACITY: usize = 128;
const SOCKET_OUTBOUND_CAPACITY: usize = 128;
const SOCKET_INBOUND_CAPACITY: usize = 64;
const WEBSOCKET_SUBPROTOCOL: &str = "vanora.v4";
const WEBSOCKET_PING_AFTER: Duration = Duration::from_secs(15);
const WEBSOCKET_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_ERROR_CODE_HEADER: &str = "x-vanora-error-code";
const MIN_OWNER_TOKEN_LENGTH: usize = 32;
const SERVER_SHUTDOWN_GRACE: Duration = Duration::from_secs(30);
const SESSION_WORKER_SHUTDOWN_GRACE: Duration = Duration::from_secs(30);
const RPC_REQUEST_RESPONSE_MAX_BYTES: usize = 64 * 1024;
const RPC_REQUEST_LEDGER_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const RPC_ACTIVITY_ID_BYTES: usize = 1024;
const BASH_ACTIVITY_ERROR_BYTES: usize = 8 * 1024;
const DEFAULT_DURABLE_ENTRIES_PAGE_LIMIT: usize = 50;
const MAX_DURABLE_ENTRIES_PAGE_LIMIT: usize = 200;

type PendingInteractions = Arc<Mutex<PendingInteractionState>>;
type PendingInteractionRouter = Arc<RwLock<PendingInteractions>>;
type AbortResponses = Vec<(
    Option<String>,
    oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
)>;

#[derive(Default)]
struct PendingInteractionState {
    closed: bool,
    requests: HashMap<u64, PendingInteraction>,
}

struct PendingInteraction {
    request: InteractionRequest,
    record: InteractionRequestMessage,
}

fn ordered_pending_interaction_records(
    pending: &PendingInteractionState,
) -> Vec<InteractionRequestMessage> {
    let mut requests = pending
        .requests
        .values()
        .map(|pending| pending.record.clone())
        .collect::<Vec<_>>();
    requests.sort_by_key(|request| request.id);
    requests
}

struct SessionWorker {
    commands: mpsc::Sender<WorkerRequest>,
    events: SessionEventHub,
    pending: PendingInteractionRouter,
    rpc_requests: RpcRequestLedger,
    queue: AgentQueueHandle,
    session_reader: SessionReadHandle,
    bash_control: BashControlHandle,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl SessionWorker {
    fn request_shutdown(&self) {
        self.shutdown.send_replace(true);
        self.queue.clear_queue();
        self.queue.abort();
        self.bash_control.abort_bash();
    }
}

#[derive(Clone)]
struct SessionEventHub {
    events: broadcast::Sender<PublishedSessionEvent>,
    journal: Arc<Mutex<EventJournal>>,
    persistence: Option<SessionRuntimeStore>,
}

/// One session event with an optional replay cursor.
#[derive(Clone)]
struct PublishedSessionEvent {
    /// Session-local cursor for replayable agent events. Interaction records
    /// use `None` because their active state is replayed from the pending set.
    cursor: Option<u64>,
    replayed: bool,
    /// The protocol record delivered to the subscriber.
    record: RpcOutputRecord,
}

#[derive(Default)]
struct EventJournal {
    cursor: u64,
    bytes: usize,
    events: VecDeque<JournaledEvent>,
    active_run: Option<ActiveRun>,
    last_run: Option<SessionRunSummary>,
    active_bash: Option<SessionActiveBash>,
    last_bash: Option<SessionBashSummary>,
    active_compaction: Option<SessionActiveCompaction>,
    last_compaction: Option<SessionCompactionSummary>,
    pending_counts: (usize, usize),
}

enum ActivityUpdate<'a> {
    Unchanged,
    PromptEvent(&'a AgentEvent),
    PromptSettled(SessionRunSummary),
    BashStarted(SessionActiveBash),
    BashOutput(&'a str),
    BashSettled(SessionBashSummary),
    Compaction(CompactionUpdate),
    QueueChanged(usize, usize),
}

struct SessionActivitySnapshot {
    cursor: u64,
    active_run: Option<SessionActiveRun>,
    last_run: Option<SessionRunSummary>,
    active_bash: Option<SessionActiveBash>,
    last_bash: Option<SessionBashSummary>,
    active_compaction: Option<SessionActiveCompaction>,
    last_compaction: Option<SessionCompactionSummary>,
}

struct JournaledEvent {
    cursor: u64,
    bytes: usize,
    record: RpcOutputRecord,
}

struct EventJournalSnapshot {
    receiver: broadcast::Receiver<PublishedSessionEvent>,
    events: VecDeque<PublishedSessionEvent>,
    cursor: u64,
    gap: bool,
}

enum WorkerRequest {
    Rpc(WorkerRpcRequest),
    Snapshot {
        recent_limit: Option<NonZeroUsize>,
        reply: oneshot::Sender<Result<SessionSnapshotResponse>>,
    },
}

struct WorkerRpcRequest {
    record: RpcInputRecord,
    response: oneshot::Sender<WorkerReply>,
}

impl WorkerRequest {
    /// Handle a snapshot in the worker's command order, or return the RPC
    /// for the current operation to dispatch.
    fn handle_snapshot(
        self,
        reader: Option<&SessionReadHandle>,
        queue: &AgentQueueHandle,
        events: &SessionEventHub,
    ) -> Option<WorkerRpcRequest> {
        match self {
            Self::Rpc(request) => Some(request),
            Self::Snapshot {
                recent_limit,
                reply,
            } => {
                if !reply.is_closed() {
                    let _ = reply.send(capture_session_snapshot(
                        reader,
                        queue,
                        events,
                        recent_limit,
                    ));
                }
                None
            }
        }
    }
}

type WorkerReply = Result<Option<RpcOutputRecord>, String>;

fn enqueue_worker_request(
    permit: mpsc::Permit<'_, WorkerRequest>,
    record: RpcInputRecord,
) -> oneshot::Receiver<WorkerReply> {
    let (response, reply) = oneshot::channel();
    permit.send(WorkerRequest::Rpc(WorkerRpcRequest { record, response }));
    reply
}

async fn receive_worker_reply(reply: oneshot::Receiver<WorkerReply>) -> WorkerReply {
    reply
        .await
        .unwrap_or_else(|_| Err("session worker dropped a request response".to_owned()))
}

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

struct SocketRpcRequest {
    record: RpcInputRecord,
    request_id: Option<String>,
}

#[derive(Clone, Default)]
struct RpcRequestLedger {
    state: Arc<Mutex<RpcRequestLedgerState>>,
    persistent: Option<SessionRuntimeStore>,
}

#[derive(Clone)]
struct SessionRuntimeStore {
    session_id: SessionId,
    store: Arc<RpcRequestStore>,
}

#[derive(Default)]
struct RpcRequestLedgerState {
    entries: HashMap<String, RpcRequestEntry>,
    cached_response_bytes: usize,
}

struct RpcRequestEntry {
    fingerprint: [u8; 32],
    completed_at: Option<Instant>,
    response_bytes: usize,
    completion: watch::Sender<Option<CachedRpcOutcome>>,
}

#[derive(Clone, Debug)]
enum CachedRpcOutcome {
    Response(Option<RpcOutputRecord>),
    Failure(String),
}

enum RpcRequestClaim {
    New,
    Existing(watch::Receiver<Option<CachedRpcOutcome>>),
    Conflict,
    Full,
}

impl RpcRequestLedger {
    fn claim(
        &self,
        request_id: &str,
        fingerprint: [u8; 32],
    ) -> std::result::Result<RpcRequestClaim, String> {
        let now = Instant::now();
        let mut state = mutex_lock(&self.state);
        let expired = state
            .entries
            .iter()
            .filter_map(|(request_id, entry)| {
                entry
                    .completed_at
                    .is_some_and(|completed| {
                        now.duration_since(completed) >= RPC_REQUEST_LEDGER_TTL
                    })
                    .then_some(request_id.clone())
            })
            .collect::<Vec<_>>();
        for expired_id in expired {
            remove_rpc_request_entry(&mut state, &expired_id);
        }

        if let Some(entry) = state.entries.get(request_id) {
            return Ok(if entry.fingerprint == fingerprint {
                RpcRequestClaim::Existing(entry.completion.subscribe())
            } else {
                RpcRequestClaim::Conflict
            });
        }

        match &self.persistent {
            Some(persistent) => match persistent
                .store
                .claim(persistent.session_id, request_id, fingerprint)
                .map_err(|error| format!("{error:#}"))?
            {
                PersistentClaim::New => {}
                PersistentClaim::Conflict => return Ok(RpcRequestClaim::Conflict),
                PersistentClaim::Full => return Ok(RpcRequestClaim::Full),
                PersistentClaim::Existing {
                    fingerprint: stored_fingerprint,
                    state: existing_state,
                } => {
                    if stored_fingerprint != fingerprint {
                        return Ok(RpcRequestClaim::Conflict);
                    }
                    let reason = match existing_state {
                        ExistingRequestState::CompletedWithoutCachedResponse => {
                            "this request already completed; its response is no longer cached, and it was not re-executed; inspect session history or issue a read-only query with a new requestId"
                        }
                        ExistingRequestState::OutcomeUnknownAfterRestart => {
                            "this request was in flight before a server restart; its outcome is unknown and it was not re-executed; inspect session history before submitting new work"
                        }
                    };
                    let (completion, receiver) =
                        watch::channel(Some(CachedRpcOutcome::Failure(reason.to_owned())));
                    drop(completion);
                    return Ok(RpcRequestClaim::Existing(receiver));
                }
            },
            None if state.entries.len() >= RPC_REQUEST_LEDGER_CAPACITY => {
                return Ok(RpcRequestClaim::Full);
            }
            None => {}
        }

        let (completion, _) = watch::channel(None);
        state.entries.insert(
            request_id.to_owned(),
            RpcRequestEntry {
                fingerprint,
                completed_at: None,
                response_bytes: 0,
                completion,
            },
        );
        Ok(RpcRequestClaim::New)
    }

    fn complete(
        &self,
        request_id: &str,
        result: std::result::Result<Option<RpcOutputRecord>, String>,
    ) -> std::result::Result<Option<RpcOutputRecord>, String> {
        let mut state = mutex_lock(&self.state);
        let Some(entry) = state.entries.get(request_id) else {
            return Err(
                "the server dropped the idempotent request record before completion".to_owned(),
            );
        };
        if entry.completed_at.is_some() {
            return Err(
                "the server completed the idempotent request record more than once".to_owned(),
            );
        }

        let result = match &self.persistent {
            Some(persistent) => {
                match persistent.store.complete(persistent.session_id, request_id) {
                    Ok(()) => result,
                    Err(error) => Err(format!(
                        "the RPC may have completed, but the server could not persist its idempotency outcome ({error:#}); inspect session history before retrying"
                    )),
                }
            }
            None => result,
        };
        let (mut cached, mut response_bytes) = match result.clone() {
            Ok(response) => {
                let response_bytes = match response.as_ref() {
                    Some(response) => serialized_json_size(response).unwrap_or(usize::MAX),
                    None => 0,
                };
                if response_bytes > RPC_REQUEST_RESPONSE_MAX_BYTES {
                    (
                        CachedRpcOutcome::Failure(format!(
                            "request already completed and was not re-executed, but its response exceeds the {} byte replay-cache limit; reconnect and recover the result from session events/history, or issue a read-only query with a new requestId",
                            RPC_REQUEST_RESPONSE_MAX_BYTES
                        )),
                        0,
                    )
                } else {
                    (CachedRpcOutcome::Response(response), response_bytes)
                }
            }
            Err(error)
                if error.len().saturating_add(256) > RPC_REQUEST_RESPONSE_MAX_BYTES =>
            {
                (
                    CachedRpcOutcome::Failure(
                        "request completed with an error too large to replay; inspect session state and logs"
                            .to_owned(),
                    ),
                    0,
                )
            }
            Err(error) => {
                let response_bytes = error.len().saturating_add(256);
                (CachedRpcOutcome::Failure(error), response_bytes)
            }
        };

        if state.cached_response_bytes.saturating_add(response_bytes)
            > RPC_REQUEST_LEDGER_MAX_RESPONSE_BYTES
        {
            cached = CachedRpcOutcome::Failure(
                "request already completed and was not re-executed, but the response replay cache is full; reconnect and recover the result from session events/history, or issue a read-only query with a new requestId"
                    .to_owned(),
            );
            response_bytes = 0;
        }

        let entry = state
            .entries
            .get_mut(request_id)
            .expect("pending RPC request remains in ledger");
        entry.completed_at = Some(Instant::now());
        entry.response_bytes = response_bytes;
        entry.completion.send_replace(Some(cached));
        state.cached_response_bytes = state.cached_response_bytes.saturating_add(response_bytes);
        result
    }
}

fn remove_rpc_request_entry(state: &mut RpcRequestLedgerState, request_id: &str) {
    if let Some(entry) = state.entries.remove(request_id) {
        state.cached_response_bytes = state
            .cached_response_bytes
            .saturating_sub(entry.response_bytes);
    }
}

async fn wait_for_rpc_request(
    mut completion: watch::Receiver<Option<CachedRpcOutcome>>,
) -> CachedRpcOutcome {
    loop {
        if let Some(outcome) = completion.borrow_and_update().clone() {
            return outcome;
        }
        if completion.changed().await.is_err() {
            return CachedRpcOutcome::Failure(
                "the server dropped the idempotent request record before it completed".to_owned(),
            );
        }
    }
}

fn rpc_request_fingerprint(record: &RpcInputRecord) -> Result<[u8; 32], String> {
    let mut value = serde_json::to_value(record)
        .map_err(|error| format!("serialize RPC request for deduplication: {error}"))?;
    if let Some(object) = value.as_object_mut() {
        object.remove("id");
    }
    let payload = serde_json::to_vec(&value)
        .map_err(|error| format!("encode RPC request for deduplication: {error}"))?;
    Ok(Sha256::digest(payload).into())
}

enum PendingSocketReply {
    Worker(oneshot::Receiver<WorkerReply>),
    Replay(watch::Receiver<Option<CachedRpcOutcome>>),
}

async fn enqueue_socket_request(
    session: &SessionHandle,
    request_id: Option<String>,
    record: RpcInputRecord,
) -> Result<PendingSocketReply, String> {
    // Reserve capacity before recording the claim. Then enqueue without an
    // await so losing the connection cannot strand a claim between the
    // durable write and the worker queue.
    let permit = session
        .commands
        .reserve()
        .await
        .map_err(|_| "session worker is no longer available".to_owned())?;
    let Some(request_id) = request_id else {
        return Ok(PendingSocketReply::Worker(enqueue_worker_request(
            permit, record,
        )));
    };
    let fingerprint = rpc_request_fingerprint(&record)?;
    match session.rpc_requests.claim(&request_id, fingerprint)? {
        RpcRequestClaim::Conflict => Err(format!(
            "requestId {request_id:?} was already used for a different RPC payload"
        )),
        RpcRequestClaim::Full => Err(format!(
            "the session retains {RPC_REQUEST_LEDGER_CAPACITY} idempotent RPC requests; retry after a retained request expires"
        )),
        RpcRequestClaim::Existing(completion) => Ok(PendingSocketReply::Replay(completion)),
        RpcRequestClaim::New => {
            let worker_reply = enqueue_worker_request(permit, record);
            let (response, reply) = oneshot::channel();
            let ledger = session.rpc_requests.clone();
            // Finish the claim even if the socket drops its reply receiver.
            tokio::spawn(async move {
                let result = receive_worker_reply(worker_reply).await;
                let result = ledger.complete(&request_id, result);
                let _ = response.send(result);
            });
            Ok(PendingSocketReply::Worker(reply))
        }
    }
}

async fn resolve_socket_reply(
    reply: Result<PendingSocketReply, String>,
    id: Option<String>,
    command: String,
) -> Option<RpcOutputRecord> {
    let result = match reply {
        Ok(PendingSocketReply::Worker(reply)) => receive_worker_reply(reply).await,
        Ok(PendingSocketReply::Replay(completion)) => {
            match wait_for_rpc_request(completion).await {
                CachedRpcOutcome::Response(response) => Ok(response),
                CachedRpcOutcome::Failure(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    };
    match result {
        Ok(Some(RpcOutputRecord::Response(mut response))) => {
            response.id = id;
            Some(RpcOutputRecord::Response(response))
        }
        Ok(response) => response,
        Err(error) => Some(RpcOutputRecord::Response(RpcResponse::failure(
            id, command, error,
        ))),
    }
}

/// Registry of independent per-session workers.
///
/// The supervisor does not construct sessions or decide who may access them.
/// The application supplies a persisted [`AgentSession`], and its authenticated
/// transport must authorize a principal before forwarding any request.
#[derive(Clone, Default)]
pub struct SessionSupervisor {
    sessions: Arc<RwLock<HashMap<SessionId, SessionWorker>>>,
    operation_gates: Arc<Mutex<HashMap<SessionId, Arc<AsyncMutex<()>>>>>,
    attach_gates: Arc<Mutex<HashMap<SessionId, Arc<AsyncMutex<()>>>>>,
    finished_tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    shutting_down: Arc<AtomicBool>,
    rpc_request_store: Option<RpcRequestStoreFactory>,
}

impl SessionSupervisor {
    fn with_rpc_request_store(database_path: PathBuf) -> Self {
        Self {
            rpc_request_store: Some(RpcRequestStoreFactory::new(database_path)),
            ..Self::default()
        }
    }

    fn ensure_rpc_request_store(&self) -> Result<()> {
        if let Some(factory) = &self.rpc_request_store {
            factory.open()?;
        }
        Ok(())
    }

    fn operation_gate(&self, session_id: SessionId) -> Arc<AsyncMutex<()>> {
        let mut operation_gates = mutex_lock(&self.operation_gates);
        Arc::clone(
            operation_gates
                .entry(session_id)
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    /// Serialize opening a persisted session so concurrent clients cannot
    /// construct competing workers for it. This is separate from the
    /// operation gate, which a running worker may hold for a whole turn.
    fn attach_gate(&self, session_id: SessionId) -> Arc<AsyncMutex<()>> {
        let mut attach_gates = mutex_lock(&self.attach_gates);
        Arc::clone(
            attach_gates
                .entry(session_id)
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn retire_finished_worker(
        &self,
        sessions: &mut HashMap<SessionId, SessionWorker>,
        session_id: SessionId,
    ) {
        // A shutdown notification is not enough to retire a worker: it may
        // still be persisting the cancellation boundary. Only reap after the
        // JoinHandle confirms that the task has actually terminated.
        let finished = sessions
            .get(&session_id)
            .is_some_and(|worker| worker.task.is_finished());
        if !finished {
            return;
        }
        if let Some(worker) = sessions.remove(&session_id) {
            // Keep the completed task handle so shutdown can still observe a
            // worker panic after the session has been reopened.
            mutex_lock(&self.finished_tasks).push(worker.task);
        }
    }

    /// Register a persisted session and start its dedicated worker task.
    pub fn register(&self, agent: AgentSession) -> Result<SessionHandle> {
        let session_id = agent
            .session_id()
            .context("server sessions must be persisted")?;
        let (command_tx, command_rx) = mpsc::channel(COMMAND_CAPACITY);
        let persistence = self
            .rpc_request_store
            .as_ref()
            .map(|factory| {
                Ok::<_, anyhow::Error>(SessionRuntimeStore {
                    session_id,
                    store: factory.open()?,
                })
            })
            .transpose()?;
        let pending = Arc::new(RwLock::new(Arc::new(Mutex::new(
            PendingInteractionState::default(),
        ))));
        let rpc_requests = RpcRequestLedger {
            persistent: persistence.clone(),
            ..RpcRequestLedger::default()
        };
        let queue = agent.queue_handle();
        let session_reader = agent
            .session_read_handle()
            .context("server sessions must be persisted")?;
        let operation_gate = self.operation_gate(session_id);
        let runtime = tokio::runtime::Handle::try_current()
            .context("session workers must be registered inside a Tokio runtime")?;
        let mut sessions = write_lock(&self.sessions);
        if self.shutting_down.load(Ordering::SeqCst) {
            bail!("server session supervisor is shutting down");
        }
        self.retire_finished_worker(&mut sessions, session_id);
        if sessions.contains_key(&session_id) {
            bail!("session {session_id} already has a server worker");
        }
        // Recover only after excluding an existing live worker. Reopening
        // must never settle an active marker owned by another caller.
        let event_tx = SessionEventHub::new(persistence)?;
        let (shutdown, shutdown_receiver) = watch::channel(false);
        let handle = SessionHandle {
            session_id,
            commands: command_tx.clone(),
            events: event_tx.clone(),
            pending: Arc::clone(&pending),
            rpc_requests: rpc_requests.clone(),
            queue: queue.clone(),
            session_reader: session_reader.clone(),
            shutdown: shutdown_receiver.clone(),
        };
        let bash_control = agent.bash_control_handle();
        let task = runtime.spawn(run_worker(
            agent,
            command_rx,
            event_tx,
            pending.clone(),
            shutdown_receiver,
            Arc::clone(&operation_gate),
        ));
        sessions.insert(
            session_id,
            SessionWorker {
                commands: command_tx,
                events: handle.events.clone(),
                pending,
                rpc_requests,
                queue,
                session_reader,
                bash_control,
                shutdown,
                task,
            },
        );
        Ok(handle)
    }

    /// Attach to a session already managed by this server process.
    pub fn get(&self, session_id: SessionId) -> Option<SessionHandle> {
        let mut sessions = write_lock(&self.sessions);
        self.retire_finished_worker(&mut sessions, session_id);
        sessions.get(&session_id).map(|worker| SessionHandle {
            session_id,
            commands: worker.commands.clone(),
            events: worker.events.clone(),
            pending: Arc::clone(&worker.pending),
            rpc_requests: worker.rpc_requests.clone(),
            queue: worker.queue.clone(),
            session_reader: worker.session_reader.clone(),
            shutdown: worker.shutdown.subscribe(),
        })
    }

    /// Return IDs of sessions that currently have an in-process worker.
    pub fn session_ids(&self) -> Vec<SessionId> {
        let mut sessions = write_lock(&self.sessions);
        let finished = sessions
            .iter()
            .filter_map(|(session_id, worker)| worker.task.is_finished().then_some(*session_id))
            .collect::<Vec<_>>();
        for session_id in finished {
            self.retire_finished_worker(&mut sessions, session_id);
        }
        sessions.keys().copied().collect()
    }

    /// Stop one worker while its caller holds the session's attachment gate.
    async fn stop_session(&self, session_id: SessionId) {
        let worker = write_lock(&self.sessions).remove(&session_id);
        let Some(mut worker) = worker else {
            return;
        };
        worker.request_shutdown();
        match tokio::time::timeout(SESSION_WORKER_SHUTDOWN_GRACE, &mut worker.task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("vanora: join archived session {session_id}: {error}"),
            Err(_) => {
                worker.task.abort();
                let _ = worker.task.await;
                eprintln!("vanora: archived session {session_id} exceeded its shutdown deadline");
            }
        }
    }

    /// Cancel session work and wait for each worker to persist its cancellation
    /// boundary before the server process exits.
    pub async fn shutdown(&self) -> Result<()> {
        let workers = {
            let mut sessions = write_lock(&self.sessions);
            self.shutting_down.store(true, Ordering::SeqCst);
            sessions
                .drain()
                .map(|(_, worker)| worker)
                .collect::<Vec<_>>()
        };

        for worker in &workers {
            worker.request_shutdown();
        }

        let mut tasks = workers
            .into_iter()
            .map(|worker| {
                drop(worker.commands);
                worker.task
            })
            .collect::<Vec<_>>();
        tasks.extend(std::mem::take(&mut *mutex_lock(&self.finished_tasks)));
        let deadline = tokio::time::Instant::now() + SESSION_WORKER_SHUTDOWN_GRACE;
        let mut timed_out = false;
        let mut join_error = None;
        for mut task in tasks {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                task.abort();
                let _ = task.await;
                timed_out = true;
                continue;
            }
            match tokio::time::timeout(remaining, &mut task).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    join_error.get_or_insert(error);
                }
                Err(_) => {
                    task.abort();
                    let _ = task.await;
                    timed_out = true;
                }
            }
        }
        if let Some(error) = join_error {
            return Err(error).context("join Vanora session worker during shutdown");
        }
        if timed_out {
            bail!("Vanora session workers did not stop within {SESSION_WORKER_SHUTDOWN_GRACE:?}");
        }
        Ok(())
    }
}

impl SessionEventHub {
    fn new(persistence: Option<SessionRuntimeStore>) -> Result<Self> {
        let last_run = match &persistence {
            Some(persistence) => persistence
                .store
                .recover_session_run(persistence.session_id)?,
            None => None,
        };
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        Ok(Self {
            events,
            journal: Arc::new(Mutex::new(EventJournal {
                cursor: Uuid::new_v4().as_u128() as u64 & ((1_u64 << 52) - 1),
                last_run,
                ..EventJournal::default()
            })),
            persistence,
        })
    }

    fn publish(&self, record: RpcOutputRecord) -> Result<()> {
        self.publish_with_activity(record, ActivityUpdate::Unchanged)
    }

    fn publish_with_activity(
        &self,
        record: RpcOutputRecord,
        update: ActivityUpdate<'_>,
    ) -> Result<()> {
        if let RpcOutputRecord::Event(event) = &record {
            let record_bytes = serde_json::to_vec(event).context("serialize server event")?;
            let mut journal = mutex_lock(&self.journal);
            journal.cursor = journal
                .cursor
                .checked_add(1)
                .context("server event cursor exhausted")?;
            let cursor = journal.cursor;
            match update {
                ActivityUpdate::Unchanged => {}
                ActivityUpdate::PromptEvent(runtime_event) => {
                    if let Some(run) = journal.active_run.as_mut() {
                        run.observe(runtime_event, event, record_bytes.len());
                    }
                }
                ActivityUpdate::PromptSettled(run) => {
                    journal.active_run = None;
                    journal.active_compaction = None;
                    journal.last_run = Some(run);
                }
                ActivityUpdate::BashStarted(active) => journal.active_bash = Some(active),
                ActivityUpdate::BashOutput(delta) => {
                    if let Some(active) = journal.active_bash.as_mut() {
                        active_bash::append_output(active, delta);
                    }
                }
                ActivityUpdate::BashSettled(summary) => {
                    journal.active_bash = None;
                    journal.last_bash = Some(summary);
                }
                ActivityUpdate::Compaction(CompactionUpdate::Started(active)) => {
                    journal.active_compaction = Some(active);
                }
                ActivityUpdate::Compaction(CompactionUpdate::Finished(summary)) => {
                    journal.active_compaction = None;
                    journal.last_compaction = Some(summary);
                }
                ActivityUpdate::QueueChanged(steering, follow_up) => {
                    journal.pending_counts = (steering, follow_up);
                }
            }
            if record_bytes.len() <= EVENT_JOURNAL_MAX_RECORD_BYTES {
                while journal.events.len() >= EVENT_JOURNAL_CAPACITY
                    || journal.bytes + record_bytes.len() > EVENT_JOURNAL_MAX_BYTES
                {
                    let Some(expired) = journal.events.pop_front() else {
                        break;
                    };
                    journal.bytes = journal.bytes.saturating_sub(expired.bytes);
                }
                journal.bytes += record_bytes.len();
                journal.events.push_back(JournaledEvent {
                    cursor,
                    bytes: record_bytes.len(),
                    record: record.clone(),
                });
            }
            let published_record = if record_bytes.len() <= EVENT_JOURNAL_MAX_RECORD_BYTES {
                record
            } else {
                RpcOutputRecord::Event(json!({ "type": "server_resync_required" }))
            };
            let _ = self.events.send(PublishedSessionEvent {
                cursor: Some(cursor),
                replayed: false,
                record: published_record,
            });
            return Ok(());
        }

        let _ = self.events.send(PublishedSessionEvent {
            cursor: None,
            replayed: false,
            record,
        });
        Ok(())
    }

    fn begin_run(&self, run_id: &str, prompt_id: Option<&str>) -> Result<()> {
        if let Some(persistence) = &self.persistence {
            persistence
                .store
                .begin_session_run(persistence.session_id, run_id)?;
        }
        mutex_lock(&self.journal).active_run = Some(ActiveRun::new(run_id, prompt_id));
        Ok(())
    }

    fn settle_run(
        &self,
        summary: SessionRunSummary,
        prompt_id: Option<String>,
        success: bool,
        error: Option<String>,
    ) -> Result<()> {
        if let Some(persistence) = &self.persistence
            && let Err(error) = persistence.store.complete_session_run(
                persistence.session_id,
                &summary.run_id,
                summary.outcome,
            )
        {
            // The live worker still knows its outcome. A later recovery
            // sees the unfinished marker if this write did not commit.
            eprintln!(
                "vanora: save outcome of prompt run {}: {error:#}",
                summary.run_id
            );
        }
        self.publish_with_activity(
            RpcOutputRecord::Event(json!({
                "type": "session_settled",
                "promptId": prompt_id,
                "runId": summary.run_id,
                "outcome": summary.outcome,
                "success": success,
                "error": error,
            })),
            ActivityUpdate::PromptSettled(summary),
        )
    }

    fn begin_bash(&self, active: SessionActiveBash) -> Result<()> {
        let mut event = serde_json::to_value(&active).context("serialize Bash start")?;
        event["type"] = json!("bash_execution_start");
        self.publish_with_activity(
            RpcOutputRecord::Event(event),
            ActivityUpdate::BashStarted(active),
        )
    }

    fn settle_bash(&self, summary: SessionBashSummary) -> Result<()> {
        let mut event = serde_json::to_value(&summary).context("serialize Bash summary")?;
        event["type"] = json!("bash_execution_end");
        self.publish_with_activity(
            RpcOutputRecord::Event(event),
            ActivityUpdate::BashSettled(summary),
        )
    }

    fn is_bash_running(&self) -> bool {
        mutex_lock(&self.journal).active_bash.is_some()
    }

    fn is_compacting(&self) -> bool {
        mutex_lock(&self.journal).active_compaction.is_some()
    }

    fn publish_setting(&self, change: SessionSettingChange) {
        self.publish_state_change(
            SessionStateChange::Settings { change },
            ActivityUpdate::Unchanged,
        );
    }

    fn publish_queue_state(&self, queue: AgentQueueStatus) {
        let (steering, follow_up) = (queue.steering_count, queue.follow_up_count);
        let is_busy = {
            let journal = mutex_lock(&self.journal);
            if journal.pending_counts == (steering, follow_up) {
                return;
            }
            session_is_busy(
                queue,
                journal.active_bash.is_some(),
                journal.active_compaction.is_some(),
            )
        };
        // The worker serializes queue observations. Record the counts beside
        // the event cursor so each subsequent snapshot can fence the update.
        self.publish_state_change(
            SessionStateChange::Queue {
                steering_count: steering,
                follow_up_count: follow_up,
                is_busy,
            },
            ActivityUpdate::QueueChanged(steering, follow_up),
        );
    }

    fn publish_state_change(&self, change: SessionStateChange, activity: ActivityUpdate<'_>) {
        let result = serde_json::to_value(change)
            .context("serialize session state change")
            .and_then(|event| self.publish_with_activity(RpcOutputRecord::Event(event), activity));
        if let Err(error) = result {
            eprintln!("vanora: publish session state change: {error:#}");
        }
    }

    fn snapshot_activity(&self) -> SessionActivitySnapshot {
        let journal = mutex_lock(&self.journal);
        SessionActivitySnapshot {
            cursor: journal.cursor,
            active_run: journal.active_run.as_ref().map(ActiveRun::snapshot),
            last_run: journal.last_run.clone(),
            active_bash: journal.active_bash.clone(),
            last_bash: journal.last_bash.clone(),
            active_compaction: journal.active_compaction.clone(),
            last_compaction: journal.last_compaction.clone(),
        }
    }

    fn snapshot(&self, after: Option<u64>) -> EventJournalSnapshot {
        let journal = mutex_lock(&self.journal);
        // The sender serializes journal append and broadcast while holding the
        // same lock. Subscribing before releasing it makes the replay/live
        // boundary gap-free.
        let receiver = self.events.subscribe();
        let cursor = journal.cursor;
        let after = after.unwrap_or(cursor);
        let mut gap = after > cursor;
        let mut expected = after.checked_add(1);
        let mut events = VecDeque::new();
        if !gap && after < cursor {
            for event in journal.events.iter().filter(|event| event.cursor > after) {
                if expected != Some(event.cursor) {
                    gap = true;
                    break;
                }
                events.push_back(PublishedSessionEvent {
                    cursor: Some(event.cursor),
                    replayed: true,
                    record: event.record.clone(),
                });
                expected = event.cursor.checked_add(1);
            }
            if expected != cursor.checked_add(1) {
                gap = true;
            }
        }
        if gap {
            events.clear();
        }
        EventJournalSnapshot {
            receiver,
            events,
            cursor,
            gap,
        }
    }
}

fn cursor_control_event(cursor: u64, event_type: &'static str) -> PublishedSessionEvent {
    PublishedSessionEvent {
        cursor: Some(cursor),
        replayed: false,
        record: RpcOutputRecord::Event(json!({ "type": event_type })),
    }
}

/// Persistence-aware manager for all sessions available to one server.
///
/// Workers are opened lazily when a client attaches. Every worker resumes the
/// selected branch from the same project store; newly created sessions inherit
/// the server's startup provider and tool configuration.
#[derive(Clone)]
pub struct SessionManager {
    supervisor: SessionSupervisor,
    store: SessionStore,
    config: Arc<RunConfig>,
    prompt_templates: Arc<PromptTemplates>,
    skills: Arc<SkillCatalog>,
    session_defaults: SessionDefaults,
    settings: Arc<VanoraSettings>,
}

fn user_data_directory() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".vanora")
}

impl SessionManager {
    /// Create a manager over one persistent session store and runtime config.
    pub fn new(store: SessionStore, config: RunConfig) -> Self {
        let prompt_templates = Arc::new(PromptTemplates::discover(
            Some(config.tool_dir.as_path()),
            None,
            &[],
        ));
        Self::with_prompt_templates(store, config, prompt_templates)
    }

    /// Start workers with the same server-selected template catalog.
    pub fn with_prompt_templates(
        store: SessionStore,
        config: RunConfig,
        prompt_templates: Arc<PromptTemplates>,
    ) -> Self {
        let skills = Arc::new(SkillCatalog::discover(
            Some(config.tool_dir.as_path()),
            &[],
            &[],
        ));
        Self::with_prompt_resources(store, config, prompt_templates, skills)
    }

    /// Start workers with the same server-selected templates and skills.
    pub fn with_prompt_resources(
        store: SessionStore,
        config: RunConfig,
        prompt_templates: Arc<PromptTemplates>,
        skills: Arc<SkillCatalog>,
    ) -> Self {
        let database_directory = store
            .sessions_dir()
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(user_data_directory);
        Self::with_prompt_resources_at(store, database_directory, config, prompt_templates, skills)
    }

    /// Start workers with the same resources and an explicit runtime database directory.
    pub fn with_prompt_resources_at(
        store: SessionStore,
        database_directory: PathBuf,
        config: RunConfig,
        prompt_templates: Arc<PromptTemplates>,
        skills: Arc<SkillCatalog>,
    ) -> Self {
        let settings = Arc::new(VanoraSettings::load(
            &config.tool_dir,
            &user_data_directory(),
        ));
        Self {
            supervisor: SessionSupervisor::with_rpc_request_store(
                database_directory.join("rpc-requests.sqlite"),
            ),
            store,
            config: Arc::new(config),
            prompt_templates,
            skills,
            session_defaults: SessionDefaults::default(),
            settings,
        }
    }

    /// Set the initial runtime options captured when this server creates a session.
    pub fn with_session_defaults(mut self, defaults: SessionDefaults) -> Self {
        self.session_defaults = defaults;
        self
    }

    fn start_config(&self) -> SessionStartConfig {
        self.config
            .as_ref()
            .clone()
            .with_session_defaults(self.session_defaults)
    }

    fn register(&self, mut agent: AgentSession) -> Result<SessionHandle> {
        agent.set_settings(Arc::clone(&self.settings));
        agent.set_prompt_templates(Arc::clone(&self.prompt_templates));
        agent.set_skill_catalog(Arc::clone(&self.skills));
        self.supervisor.register(agent)
    }

    /// Stop all in-process session workers before shutting down the server.
    pub async fn shutdown_workers(&self) -> Result<()> {
        self.supervisor.shutdown().await
    }

    /// Create a new persistent session and start its worker.
    pub fn create_session(&self) -> Result<SessionHandle> {
        self.supervisor.ensure_rpc_request_store()?;
        let agent = AgentSession::create(self.start_config(), self.store.clone())?;
        self.register(agent)
    }

    /// Create a new persistent session, optionally recording its parent.
    fn create_session_with_parent(&self, parent_session: Option<&str>) -> Result<SessionHandle> {
        self.supervisor.ensure_rpc_request_store()?;
        let agent = AgentSession::create_with_parent(
            self.start_config(),
            self.store.clone(),
            parent_session,
        )?;
        self.register(agent)
    }

    /// Create a new session containing a branch from an existing session.
    /// `position` defaults to `before` when an entry is supplied. With no
    /// entry, the active leaf is cloned at `at` position.
    pub async fn fork_session(
        &self,
        source_id: SessionId,
        entry_id: Option<EntryId>,
        position: Option<SessionForkPosition>,
    ) -> std::result::Result<(SessionHandle, Option<String>, Vec<ImageContent>), ForkSessionError>
    {
        self.fork_session_with_target(source_id, entry_id, position, None)
            .await
    }

    async fn fork_session_with_target(
        &self,
        source_id: SessionId,
        entry_id: Option<EntryId>,
        position: Option<SessionForkPosition>,
        target_session_id: Option<SessionId>,
    ) -> std::result::Result<(SessionHandle, Option<String>, Vec<ImageContent>), ForkSessionError>
    {
        let attach_gate = self.supervisor.attach_gate(source_id);
        let _attach = attach_gate.lock().await;
        if self
            .archived_at(source_id)
            .map_err(ForkSessionError::Failed)?
            .is_some()
        {
            return Err(ForkSessionError::Archived);
        }
        let source_operation_gate = self.supervisor.operation_gate(source_id);
        let _source_operation = Arc::clone(&source_operation_gate)
            .try_lock_owned()
            .map_err(|_| ForkSessionError::Busy)?;
        let source_worker = self.supervisor.get(source_id);
        if source_worker
            .as_ref()
            .is_some_and(|session| session.is_busy())
        {
            return Err(ForkSessionError::Busy);
        }
        let source = self.store.load(source_id).map_err(|error| match error {
            SessionError::SessionNotFound(_) => ForkSessionError::NotFound,
            error => ForkSessionError::Failed(error.into()),
        })?;
        let SessionForkTarget {
            entry: fork_at,
            selected_text,
            selected_images,
        } = select_fork_target(&source, entry_id, position)?;
        // Validate the model selected at the requested fork point before
        // writing a new session file. Otherwise a missing provider credential
        // could leave a persisted branch with no attached worker.
        let (config, branch) = match target_session_id {
            Some(id) => {
                let (config, initial_entry) =
                    vanora_core::prepare_session_fork(self.config.as_ref(), &source, fork_at)
                        .await
                        .map_err(ForkSessionError::Failed)?;
                let branch =
                    self.store
                        .create_branch_with_id(source_id, fork_at, id, initial_entry);
                (config, branch)
            }
            None => {
                let config =
                    vanora_core::restore_fork_run_config(self.config.as_ref(), &source, fork_at)
                        .await
                        .map_err(ForkSessionError::Failed)?;
                (config, self.store.create_branch(source_id, fork_at))
            }
        };
        let branch = branch.map_err(|error| ForkSessionError::Failed(error.into()))?;
        let agent = AgentSession::resume(config, self.store.clone(), branch.id)
            .map_err(ForkSessionError::Failed)?;
        let session = self.register(agent).map_err(ForkSessionError::Failed)?;
        Ok((session, selected_text, selected_images))
    }

    /// Resume a known persistent session and start its worker if it is not
    /// already attached to this server process.
    pub async fn resume_session(&self, session_id: SessionId) -> Result<SessionHandle> {
        self.attach_session(session_id)
            .await
            .map_err(anyhow::Error::new)
    }

    /// Resume a known session using the caller's explicit run configuration.
    /// This is used when a CLI invocation explicitly selects a provider/model;
    /// ordinary server attachments continue restoring the branch selection.
    pub async fn resume_session_with_config(
        &self,
        session_id: SessionId,
        config: RunConfig,
    ) -> Result<SessionHandle> {
        self.attach_session_with_config(session_id, Some(config))
            .await
            .map_err(anyhow::Error::new)
    }

    /// Return persisted session IDs, including sessions whose workers have not
    /// been opened in this process yet.
    pub fn session_ids(&self) -> Result<Vec<SessionId>> {
        Ok(self.store.list_session_ids()?)
    }

    /// Return active session metadata in newest-first order.
    pub fn session_summaries(&self) -> Result<Vec<SessionListItem>> {
        self.session_summaries_for(false)
    }

    fn session_summaries_for(&self, archived_only: bool) -> Result<Vec<SessionListItem>> {
        let archived = self.runtime_store()?.archived_sessions()?;
        let mut summaries = Vec::new();
        for session_id in self.store.list_session_ids()? {
            let snapshot = match self.store.load(session_id) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    eprintln!(
                        "vanora: skip unreadable session {session_id} in session list: {error:#}"
                    );
                    continue;
                }
            };
            let archived_at_ms = archived.get(&session_id).copied();
            if archived_only != archived_at_ms.is_some() {
                continue;
            }
            summaries.push(SessionListItem {
                session_id: session_id.to_string(),
                created_at_ms: snapshot.created_at_ms,
                session_name: snapshot.display_name().map(str::to_owned),
                entry_count: snapshot.entries.len(),
                active_leaf: snapshot.active_leaf.map(|entry_id| entry_id.to_string()),
                archived_at_ms,
            });
        }
        summaries.sort_by(|left, right| {
            right
                .created_at_ms
                .cmp(&left.created_at_ms)
                .then_with(|| left.session_id.cmp(&right.session_id))
        });
        Ok(summaries)
    }

    /// Return metadata for one persisted session without listing other sessions.
    pub fn session_summary(&self, session_id: SessionId) -> Result<SessionListItem> {
        let session = self.store.load(session_id)?;
        Ok(SessionListItem {
            session_id: session.id.to_string(),
            created_at_ms: session.created_at_ms,
            session_name: session.display_name().map(str::to_owned),
            entry_count: session.entries.len(),
            active_leaf: session.active_leaf.map(|entry_id| entry_id.to_string()),
            archived_at_ms: self.archived_at(session_id)?,
        })
    }

    fn runtime_store(&self) -> Result<Arc<RpcRequestStore>> {
        self.supervisor
            .rpc_request_store
            .as_ref()
            .context("server session manager requires a runtime database")?
            .open()
    }

    fn archived_at(&self, session_id: SessionId) -> Result<Option<u64>> {
        self.runtime_store()?.archived_at(session_id)
    }

    async fn set_archived(
        &self,
        session_id: SessionId,
        archived: bool,
    ) -> std::result::Result<Option<u64>, SessionAccessError> {
        let sessions = self.clone();
        // Keep the transition under the attachment gate through worker exit,
        // even if the HTTP request that started it is cancelled.
        tokio::spawn(async move {
            let attach_gate = sessions.supervisor.attach_gate(session_id);
            let _attach = attach_gate.lock().await;
            sessions.store.load(session_id)?;
            let store = sessions
                .runtime_store()
                .map_err(SessionAccessError::Failed)?;
            if archived {
                let archived_at = store
                    .archive_session(session_id)
                    .map_err(SessionAccessError::Failed)?;
                sessions.supervisor.stop_session(session_id).await;
                Ok(Some(archived_at))
            } else {
                store
                    .restore_session(session_id)
                    .map_err(SessionAccessError::Failed)?;
                Ok(None)
            }
        })
        .await
        .context("join session archive transition")
        .map_err(SessionAccessError::Failed)?
    }

    /// Return the models this server can select using its current provider
    /// credentials and model configuration.
    async fn available_models(&self) -> Result<Vec<ServerModelInfo>> {
        let model_config = ModelConfig::load_default()?;
        let mut providers =
            configured_chat_models_with_config(None, None, None, None, Some(&model_config)).await?;

        // A server may have received a provider key or endpoint explicitly on
        // its command line. Global discovery intentionally does not treat the
        // generic VANORA_API_KEY as belonging to every provider, so include
        // the server's selected provider with its explicit runtime overrides.
        if self.config.api_key_override.is_some()
            || self.config.base_url_override.is_some()
            || std::env::var_os("VANORA_API_KEY").is_some()
        {
            providers.extend(
                configured_chat_models_with_config(
                    Some(self.config.provider.clone()),
                    None,
                    self.config.api_key_override.clone(),
                    self.config.base_url_override.as_deref(),
                    Some(&model_config),
                )
                .await?,
            );
        }

        let mut seen = HashSet::new();
        Ok(providers
            .into_iter()
            .flat_map(|provider| provider.models)
            .filter(|model| {
                seen.insert((model.provider.clone(), model.id.clone(), model.api.clone()))
            })
            .map(ServerModelInfo::from)
            .collect())
    }

    async fn attach_session(
        &self,
        session_id: SessionId,
    ) -> std::result::Result<SessionHandle, SessionAccessError> {
        self.attach_session_with_config(session_id, None).await
    }

    async fn attach_session_with_config(
        &self,
        session_id: SessionId,
        config_override: Option<RunConfig>,
    ) -> std::result::Result<SessionHandle, SessionAccessError> {
        // Archive, restore, and opening an existing worker share this gate.
        let attach_gate = self.supervisor.attach_gate(session_id);
        let _attach = attach_gate.lock().await;
        if self
            .archived_at(session_id)
            .map_err(SessionAccessError::Failed)?
            .is_some()
        {
            return Err(SessionAccessError::Archived(session_id));
        }
        if let Some(session) = self.supervisor.get(session_id) {
            return Ok(session);
        }

        let snapshot = self.store.load(session_id)?;

        let config = match config_override {
            Some(config) => config,
            None => {
                // Startup thinking selection configures new sessions. An
                // existing branch restores its persisted selection instead of
                // appending an override entry when a client reopens it.
                let mut base = self.config.as_ref().clone();
                base.thinking_selection = ThinkingSelection::Unspecified;
                vanora_core::restore_session_run_config(&base, &snapshot)
                    .await
                    .map_err(SessionAccessError::Failed)?
            }
        };
        let agent = AgentSession::resume(config, self.store.clone(), session_id)
            .map_err(SessionAccessError::Failed)?;
        match self.register(agent) {
            Ok(session) => Ok(session),
            Err(error) => self
                .supervisor
                .get(session_id)
                .ok_or(SessionAccessError::Failed(error)),
        }
    }
}

/// The public, credential-free subset of a Pi-compatible model record.
///
/// Server clients need these fields to display and select models. Endpoint
/// configuration, headers, compatibility hooks, and provider credentials stay
/// on the server.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerModelInfo {
    provider: String,
    id: String,
    name: String,
    api: String,
    reasoning: bool,
    input: Vec<String>,
    context_window: u64,
    #[serde(rename = "maxTokens")]
    max_tokens: u64,
}

impl From<ModelRecord> for ServerModelInfo {
    fn from(model: ModelRecord) -> Self {
        Self {
            provider: model.provider,
            id: model.id,
            name: model.name,
            api: model.api,
            reasoning: model.capabilities.reasoning,
            input: model.capabilities.input_modalities,
            context_window: model.context_window,
            max_tokens: model.max_output_tokens,
        }
    }
}

#[derive(Debug)]
enum SessionAccessError {
    NotFound(SessionId),
    Archived(SessionId),
    Failed(anyhow::Error),
}

impl From<SessionError> for SessionAccessError {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::SessionNotFound(session_id) => Self::NotFound(session_id),
            other => Self::Failed(other.into()),
        }
    }
}

#[derive(Debug)]
pub enum ForkSessionError {
    NotFound,
    Archived,
    InvalidTarget,
    Busy,
    Failed(anyhow::Error),
}

impl std::fmt::Display for ForkSessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => formatter.write_str("session or entry was not found"),
            Self::Archived => formatter.write_str("the source session is archived"),
            Self::InvalidTarget => formatter.write_str("fork position is invalid for this entry"),
            Self::Busy => formatter.write_str("fork requires an idle agent session"),
            Self::Failed(error) => write!(formatter, "could not create forked session: {error:#}"),
        }
    }
}

impl std::error::Error for ForkSessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Failed(error) => Some(error.as_ref()),
            Self::NotFound | Self::Archived | Self::InvalidTarget | Self::Busy => None,
        }
    }
}

struct SessionForkTarget {
    entry: Option<EntryId>,
    selected_text: Option<String>,
    selected_images: Vec<ImageContent>,
}

fn select_fork_target(
    source: &SessionSnapshot,
    entry_id: Option<EntryId>,
    position: Option<SessionForkPosition>,
) -> std::result::Result<SessionForkTarget, ForkSessionError> {
    let (entry, selected_text, selected_images) = match entry_id {
        Some(entry_id) => {
            let entry = source.entry(entry_id).ok_or(ForkSessionError::NotFound)?;
            match position.unwrap_or(SessionForkPosition::Before) {
                SessionForkPosition::At => (Some(entry_id), None, Vec::new()),
                SessionForkPosition::Before => {
                    if entry.kind != "message" {
                        return Err(ForkSessionError::InvalidTarget);
                    }
                    let message_type = entry.data.get("type").and_then(serde_json::Value::as_str);
                    let payload = entry.data.get("payload");
                    match message_type {
                        Some("user") => (
                            entry.parent_id,
                            payload
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned),
                            Vec::new(),
                        ),
                        Some("user_with_images") => {
                            let payload = payload.ok_or(ForkSessionError::InvalidTarget)?;
                            let text = payload
                                .get("text")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned);
                            let images = payload
                                .get("images")
                                .and_then(serde_json::Value::as_array)
                                .map_or(&[][..], Vec::as_slice);
                            let images = images
                                .iter()
                                .cloned()
                                .map(serde_json::from_value::<ImageContent>)
                                .collect::<std::result::Result<Vec<_>, _>>()
                                .map_err(|error| ForkSessionError::Failed(error.into()))?;
                            (entry.parent_id, text, images)
                        }
                        _ => return Err(ForkSessionError::InvalidTarget),
                    }
                }
            }
        }
        None => {
            if position == Some(SessionForkPosition::Before) {
                return Err(ForkSessionError::InvalidTarget);
            }
            (
                Some(source.active_leaf.ok_or(ForkSessionError::InvalidTarget)?),
                None,
                Vec::new(),
            )
        }
    };
    Ok(SessionForkTarget {
        entry,
        selected_text,
        selected_images,
    })
}

fn fork_session_error_text(error: ForkSessionError) -> String {
    match error {
        ForkSessionError::NotFound => "session or entry was not found".into(),
        ForkSessionError::Archived => "the source session is archived".into(),
        ForkSessionError::InvalidTarget => "fork position is invalid for this entry".into(),
        ForkSessionError::Busy => "fork requires an idle agent session".into(),
        ForkSessionError::Failed(error) => format!("{error:#}"),
    }
}

fn fork_rpc_response(
    id: Option<String>,
    command: impl Into<String>,
    session_id: SessionId,
    selected_text: Option<String>,
    selected_images: Vec<ImageContent>,
    include_text: bool,
) -> RpcResponse {
    let mut data = json!({
        "cancelled": false,
        "sessionId": session_id.to_string(),
    });
    if include_text {
        if let Some(selected_text) = selected_text {
            data["text"] = json!(selected_text);
        }
        if !selected_images.is_empty() {
            data["selectedImages"] = json!(selected_images);
        }
    }
    RpcResponse::success(id, command, Some(data))
}

impl std::fmt::Display for SessionAccessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(session_id) => write!(formatter, "session {session_id} does not exist"),
            Self::Archived(session_id) => write!(formatter, "session {session_id} is archived"),
            Self::Failed(error) => write!(formatter, "could not attach to session: {error:#}"),
        }
    }
}

impl std::error::Error for SessionAccessError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotFound(_) | Self::Archived(_) => None,
            Self::Failed(error) => Some(error.as_ref()),
        }
    }
}

/// Identify terminal access failures and retryable restoration errors.
fn session_access_error_response(error: SessionAccessError) -> Response {
    let (status, code, retryable) = match &error {
        SessionAccessError::NotFound(_) => (StatusCode::NOT_FOUND, "session_not_found", false),
        SessionAccessError::Archived(_) => (StatusCode::CONFLICT, "session_archived", false),
        SessionAccessError::Failed(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "session_restore_failed",
            true,
        ),
    };
    session_http_error_response(status, code, &error.to_string(), retryable)
}

fn session_http_error_response(
    status: StatusCode,
    code: &'static str,
    message: &str,
    retryable: bool,
) -> Response {
    let mut response = (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message,
                "retryable": retryable,
            }
        })),
    )
        .into_response();
    // An upgrade client may have only read the headers when it sees the
    // rejection. Keep the failure code available without the JSON body.
    response
        .headers_mut()
        .insert(SESSION_ERROR_CODE_HEADER, HeaderValue::from_static(code));
    if retryable {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    response
}

/// A client attachment to one server-owned session worker.
#[derive(Clone)]
pub struct SessionHandle {
    session_id: SessionId,
    commands: mpsc::Sender<WorkerRequest>,
    events: SessionEventHub,
    pending: PendingInteractionRouter,
    rpc_requests: RpcRequestLedger,
    queue: AgentQueueHandle,
    session_reader: SessionReadHandle,
    shutdown: watch::Receiver<bool>,
}

/// Ordered event subscription with pending interactions and an initial replay.
/// After a resync control, the current interaction set precedes live delivery.
pub struct SessionSubscription {
    pending: VecDeque<PublishedSessionEvent>,
    receiver: broadcast::Receiver<PublishedSessionEvent>,
    base_cursor: u64,
    pending_router: PendingInteractionRouter,
    pending_interaction_snapshot_ids: HashSet<u64>,
}

impl SessionSubscription {
    /// Receive the next replayed or live session event.
    pub async fn recv(
        &mut self,
    ) -> std::result::Result<RpcOutputRecord, broadcast::error::RecvError> {
        self.recv_published().await.map(|event| event.record)
    }

    async fn recv_published(
        &mut self,
    ) -> std::result::Result<PublishedSessionEvent, broadcast::error::RecvError> {
        loop {
            let (event, from_receiver) = if let Some(event) = self.pending.pop_front() {
                (event, false)
            } else {
                (self.receiver.recv().await?, true)
            };
            if let Some(event) = self.process_received_event(event, from_receiver) {
                return Ok(event);
            }
        }
    }

    fn try_recv_published(
        &mut self,
    ) -> std::result::Result<PublishedSessionEvent, broadcast::error::TryRecvError> {
        loop {
            let (event, from_receiver) = if let Some(event) = self.pending.pop_front() {
                (event, false)
            } else {
                (self.receiver.try_recv()?, true)
            };
            if let Some(event) = self.process_received_event(event, from_receiver) {
                return Ok(event);
            }
        }
    }

    fn process_received_event(
        &mut self,
        event: PublishedSessionEvent,
        from_receiver: bool,
    ) -> Option<PublishedSessionEvent> {
        match &event.record {
            RpcOutputRecord::Event(value)
                if value.get("type").and_then(serde_json::Value::as_str)
                    == Some("server_resync_required") =>
            {
                self.queue_resync_interactions();
            }
            RpcOutputRecord::InteractionRequest(request)
                if from_receiver && self.pending_interaction_snapshot_ids.contains(&request.id) =>
            {
                return None;
            }
            RpcOutputRecord::InteractionResolved(resolved) => {
                self.pending_interaction_snapshot_ids.remove(&resolved.id);
            }
            _ => {}
        }
        Some(event)
    }

    fn queue_resync_interactions(&mut self) {
        // Subscription-local records drain before the live receiver. This
        // makes the set below a replacement snapshot between the resync
        // control and later interaction changes, including oversized-event
        // controls that are not created by cursor replay.
        let requests = {
            let router = read_lock(&self.pending_router);
            let pending = mutex_lock(&router);
            ordered_pending_interaction_records(&pending)
        };
        self.pending_interaction_snapshot_ids = requests.iter().map(|request| request.id).collect();
        self.pending
            .extend(requests.into_iter().map(|record| PublishedSessionEvent {
                cursor: None,
                replayed: false,
                record: RpcOutputRecord::InteractionRequest(record),
            }));
    }
}

impl SessionHandle {
    /// Return the persistent ID of the attached session.
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    fn is_busy(&self) -> bool {
        self.queue.status().running
            || self.session_reader.is_compacting()
            || self.events.is_bash_running()
    }

    /// Set the persistent session name through its worker command queue.
    pub async fn set_session_name(&self, name: &str) -> Result<()> {
        let response = self
            .request(RpcInputRecord::Command(RpcCommand::SetSessionName {
                id: None,
                name: name.to_owned(),
            }))
            .await?;
        match response {
            Some(RpcOutputRecord::Response(response)) if response.success => Ok(()),
            Some(RpcOutputRecord::Response(response)) => {
                bail!(
                    "set session name failed: {}",
                    response.error.unwrap_or_default()
                )
            }
            _ => bail!("set session name returned no command response"),
        }
    }

    /// Subscribe to live agent and interaction events for this session.
    pub fn subscribe(&self) -> SessionSubscription {
        self.subscribe_with_cursor(None, false, false)
    }

    /// Subscribe at a session-local cursor, replaying retained events before
    /// live delivery and emitting a resync control when the cursor has a gap.
    fn subscribe_from(&self, after: Option<u64>) -> SessionSubscription {
        self.subscribe_with_cursor(after, true, false)
    }

    fn subscribe_after_lag(&self, after: Option<u64>) -> SessionSubscription {
        self.subscribe_with_cursor(after, true, true)
    }

    fn subscribe_with_cursor(
        &self,
        after: Option<u64>,
        include_cursor_controls: bool,
        force_resync: bool,
    ) -> SessionSubscription {
        // Interaction creation sends its event while holding this same lock.
        // Taking the receiver before releasing it makes replay and live delivery
        // gap-free without delivering the same pending request twice.
        let _router_guard = read_lock(&self.pending);
        let pending_state = Arc::clone(&_router_guard);
        let pending = mutex_lock(&pending_state);
        let mut replay = self.events.snapshot(after);
        if force_resync {
            // Broadcast lag can drop cursorless interaction resolution records
            // even when the cursor journal itself can replay every event.
            replay.gap = true;
            replay.events.clear();
        }
        let pending_records = if include_cursor_controls && replay.gap {
            Vec::new()
        } else {
            ordered_pending_interaction_records(&pending)
                .into_iter()
                .map(|request| PublishedSessionEvent {
                    cursor: None,
                    replayed: false,
                    record: RpcOutputRecord::InteractionRequest(request),
                })
                .collect()
        };
        let mut records = VecDeque::new();
        if include_cursor_controls && replay.gap {
            // The resync control must precede the authoritative interaction
            // snapshot so clients clear stale requests before rebuilding it.
            records.push_back(cursor_control_event(
                replay.cursor,
                "server_resync_required",
            ));
        } else {
            records.extend(pending_records);
        }
        if include_cursor_controls && !replay.gap {
            records.append(&mut replay.events);
            records.push_back(cursor_control_event(
                replay.cursor,
                "server_event_stream_ready",
            ));
        }
        SessionSubscription {
            pending: records,
            receiver: replay.receiver,
            base_cursor: replay.cursor,
            pending_router: Arc::clone(&self.pending),
            pending_interaction_snapshot_ids: HashSet::new(),
        }
    }

    /// Submit one RPC input record to the session worker.
    ///
    /// Commands are processed in the order they enter the worker queue. A
    /// prompt response acknowledges acceptance; completion arrives separately
    /// through the event subscription. Interaction responses do not produce a
    /// command response record.
    pub async fn request(&self, record: RpcInputRecord) -> Result<Option<RpcOutputRecord>> {
        let permit = self
            .commands
            .reserve()
            .await
            .context("session worker is no longer available")?;
        receive_worker_reply(enqueue_worker_request(permit, record))
            .await
            .map_err(anyhow::Error::msg)
    }

    /// Capture state, history, and the event cursor at one point in the worker.
    pub async fn snapshot(&self) -> Result<SessionSnapshotResponse> {
        self.snapshot_with_history_limit(None).await
    }

    async fn snapshot_with_history_limit(
        &self,
        recent_limit: Option<NonZeroUsize>,
    ) -> Result<SessionSnapshotResponse> {
        let (reply, snapshot) = oneshot::channel();
        self.commands
            .send(WorkerRequest::Snapshot {
                recent_limit,
                reply,
            })
            .await
            .context("session worker is no longer available")?;
        snapshot
            .await
            .context("session worker dropped the snapshot request")?
    }
}

#[derive(Clone)]
struct ServerState {
    sessions: SessionManager,
    durable: Option<DurableManager>,
    owner_token: Arc<str>,
    grants: Arc<SessionGrantStore>,
    grant_revocations: broadcast::Sender<SessionGrantId>,
}

impl ServerState {
    fn durable(&self) -> Result<&DurableManager, StatusCode> {
        self.durable.as_ref().ok_or(StatusCode::NOT_FOUND)
    }
}

/// A validated rustls certificate and private key pair for the server.
///
/// Construct this before binding a non-loopback listener so malformed or
/// mismatched PEM files cannot leave a network socket open without TLS.
pub struct TlsConfig(RustlsConfig);

impl TlsConfig {
    /// Load and validate a PEM certificate chain and private key.
    pub async fn from_pem_files(
        certificate: impl AsRef<std::path::Path>,
        private_key: impl AsRef<std::path::Path>,
    ) -> Result<Self> {
        let config = RustlsConfig::from_pem_file(certificate, private_key)
            .await
            .context("load and validate Vanora TLS certificate and private key")?;
        Ok(Self(config))
    }
}

#[derive(Default, Deserialize)]
struct SessionWebSocketQuery {
    #[serde(default)]
    after: Option<u64>,
}

enum AuthenticatedPrincipal {
    Owner,
    Grant {
        grant: SessionGrant,
        bearer_token: String,
    },
}

/// Run the HTTP/WebSocket server without TLS.
///
/// The listener must be loopback-only. Use [`serve_tls`] for a remote listener.
/// Every session route requires the configured bearer token. Browser-origin
/// WebSocket upgrades are rejected; native clients negotiate `vanora.v4`.
pub async fn serve(
    listener: TcpListener,
    sessions: SessionManager,
    durable: DurableManager,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
) -> Result<()> {
    serve_inner(
        listener,
        sessions,
        Some(durable),
        owner_token,
        grants_database,
        None,
    )
    .await
}

/// Run the HTTP/WebSocket server without Durable task routes or its scheduler.
///
/// This is the graceful-degradation path for hosts where the optional Durable
/// store cannot be opened. Session APIs continue to work normally.
pub async fn serve_without_durable(
    listener: TcpListener,
    sessions: SessionManager,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
) -> Result<()> {
    serve_inner(listener, sessions, None, owner_token, grants_database, None).await
}

/// Run the HTTPS/WebSocket server with a previously validated TLS key pair.
///
/// Use [`TlsConfig::from_pem_files`] before binding the listener. A non-loopback
/// listener is rejected unless this TLS configuration is supplied.
pub async fn serve_tls(
    listener: TcpListener,
    sessions: SessionManager,
    durable: DurableManager,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
    tls: TlsConfig,
) -> Result<()> {
    serve_inner(
        listener,
        sessions,
        Some(durable),
        owner_token,
        grants_database,
        Some(tls),
    )
    .await
}

/// Run the HTTPS/WebSocket server without Durable task routes or its scheduler.
pub async fn serve_tls_without_durable(
    listener: TcpListener,
    sessions: SessionManager,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
    tls: TlsConfig,
) -> Result<()> {
    serve_inner(
        listener,
        sessions,
        None,
        owner_token,
        grants_database,
        Some(tls),
    )
    .await
}

async fn serve_inner(
    listener: TcpListener,
    sessions: SessionManager,
    durable: Option<DurableManager>,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
    tls: Option<TlsConfig>,
) -> Result<()> {
    let address = listener
        .local_addr()
        .context("read Vanora server listener address")?;
    if !address.ip().is_loopback() && tls.is_none() {
        bail!("Vanora server requires HTTPS/TLS for non-loopback listeners, got {address}");
    }
    validate_owner_token(&owner_token)?;
    sessions.supervisor.ensure_rpc_request_store()?;
    let sessions_for_shutdown = sessions.clone();
    let grants = SessionGrantStore::open(grants_database)?;
    let (grant_revocations, _) = broadcast::channel(32);

    let scheduler_durable = durable.clone();
    let state = ServerState {
        sessions,
        durable,
        owner_token: Arc::from(owner_token),
        grants: Arc::new(grants),
        grant_revocations,
    };
    let shutdown_signal = shutdown_signal()?;
    let mut app = Router::new()
        .route("/v2/health", get(health))
        .route("/v2/models", get(list_models))
        .route("/v2/access", get(access_info))
        .route("/v2/sessions", get(list_sessions).post(create_session))
        .route(
            "/v2/session-requests",
            post(session_requests::request_session),
        )
        .route(
            "/v2/sessions/{session_id}/archive",
            put(archive_session).delete(restore_session),
        )
        .route(
            "/v2/sessions/{session_id}/snapshot",
            get(get_session_snapshot),
        )
        .route(
            "/v2/sessions/{session_id}/snapshot/recent",
            get(session_history::get_recent_snapshot),
        )
        .route(
            "/v2/sessions/{session_id}/history",
            get(session_history::get_older_page),
        )
        .route(
            "/v2/sessions/{session_id}/export.html",
            get(session_export::download_html),
        )
        .route("/v2/sessions/{session_id}/fork", post(fork_session))
        .route(
            "/v2/sessions/{session_id}/grants",
            get(list_session_grants).post(create_session_grant),
        )
        .route("/v2/grants/{grant_id}", delete(revoke_session_grant))
        .route("/v2/sessions/{session_id}/ws", get(session_websocket));
    if scheduler_durable.is_some() {
        app = app
            .route("/v2/durable/task-kinds", get(durable_task_kinds))
            .route(
                "/v2/durable/tasks",
                get(list_durable_tasks).post(submit_durable_task),
            )
            .route(
                "/v2/durable/tasks/{task_id}",
                get(get_durable_task).delete(abort_durable_task),
            )
            .route(
                "/v2/durable/tasks/{task_id}/signals",
                post(deliver_durable_signal),
            )
            .route(
                "/v2/durable/submissions/{submission_id}",
                get(get_durable_submission),
            )
            .route(
                "/v2/durable/conversations/{conversation_id}/entries",
                get(get_durable_entries),
            );
    }
    let app = app.with_state(state);
    let (durable_shutdown, durable_shutdown_rx) = tokio::sync::watch::channel(false);
    let server: Pin<Box<dyn Future<Output = Result<()>> + Send>> = match tls {
        Some(tls) => {
            let listener = listener
                .into_std()
                .context("convert bound Vanora listener for HTTPS")?;
            Box::pin(async move {
                let handle = axum_server::Handle::new();
                let shutdown_handle = handle.clone();
                let server = axum_server::from_tcp_rustls(listener, tls.0)
                    .context("create Vanora HTTPS listener")?
                    .handle(handle)
                    .serve(app.into_make_service());
                tokio::pin!(server);
                tokio::select! {
                    result = &mut server => {
                        result.context("serve Vanora HTTPS/WebSocket API")
                    }
                    _ = shutdown_signal => {
                        shutdown_handle.graceful_shutdown(Some(SERVER_SHUTDOWN_GRACE));
                        server.await.context("serve Vanora HTTPS/WebSocket API")
                    }
                }
            })
        }
        None => Box::pin(async move {
            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            let server = std::future::IntoFuture::into_future(
                axum::serve(listener, app).with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                }),
            );
            tokio::pin!(server);
            tokio::select! {
                result = &mut server => {
                    result.context("serve Vanora HTTP/WebSocket API")
                }
                _ = shutdown_signal => {
                    let _ = shutdown_tx.send(());
                    match tokio::time::timeout(SERVER_SHUTDOWN_GRACE, &mut server).await {
                        Ok(result) => result.context("serve Vanora HTTP/WebSocket API"),
                        Err(_) => bail!("Vanora HTTP/WebSocket server did not stop within {SERVER_SHUTDOWN_GRACE:?}"),
                    }
                }
            }
        }),
    };
    let mut server = tokio::spawn(server);
    let scheduler = async move {
        match scheduler_durable {
            Some(durable) => durable.run_forever(durable_shutdown_rx).await,
            None => {
                let mut shutdown = durable_shutdown_rx;
                loop {
                    if *shutdown.borrow() {
                        break;
                    }
                    if shutdown.changed().await.is_err() {
                        break;
                    }
                }
                Ok(())
            }
        }
    };
    tokio::pin!(scheduler);
    enum ServerExit {
        Api(std::result::Result<Result<()>, tokio::task::JoinError>),
        Scheduler(Result<()>),
    }
    let exit = tokio::select! {
        result = &mut server => ServerExit::Api(result),
        result = &mut scheduler => ServerExit::Scheduler(result),
    };
    let (server_result, completed_scheduler) = match exit {
        ServerExit::Api(Ok(result)) => (result, None),
        ServerExit::Api(Err(error)) => {
            (Err(error).context("join Vanora server listener task"), None)
        }
        ServerExit::Scheduler(result) => {
            server.abort();
            let _ = server.await;
            (
                Err(anyhow::anyhow!(
                    "server Durable scheduler stopped before server shutdown"
                )),
                Some(result.context("run server Durable scheduler")),
            )
        }
    };
    let worker_shutdown = sessions_for_shutdown.shutdown_workers().await;
    durable_shutdown.send_replace(true);
    let scheduler_shutdown = match completed_scheduler {
        Some(result) => result,
        None => scheduler.await.context("run server Durable scheduler"),
    };
    worker_shutdown.context("stop Vanora session workers")?;
    scheduler_shutdown?;
    server_result
}

#[cfg(unix)]
fn shutdown_signal() -> Result<impl Future<Output = ()> + Send + 'static> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("register Vanora server SIGTERM handler")?;
    Ok(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
    })
}

#[cfg(not(unix))]
fn shutdown_signal() -> Result<impl Future<Output = ()> + Send + 'static> {
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

/// Validate a token before binding the server, including tokens supplied by an
/// environment variable. Generated UUID v4 tokens meet the length requirement.
pub fn validate_owner_token(token: &str) -> Result<()> {
    if token.len() < MIN_OWNER_TOKEN_LENGTH
        || !token.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
    {
        bail!(
            "server bearer tokens must contain at least {MIN_OWNER_TOKEN_LENGTH} visible ASCII characters"
        );
    }
    Ok(())
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "protocolVersion": PROTOCOL_VERSION,
    }))
}

async fn list_models(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let principal = authenticate(&headers, &state)?;
    if matches!(
        principal,
        AuthenticatedPrincipal::Grant {
            grant: SessionGrant {
                permission: SessionGrantPermission::View,
                ..
            },
            ..
        }
    ) {
        return Err(StatusCode::FORBIDDEN);
    }
    let models = state
        .sessions
        .available_models()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "models": models,
    })))
}

async fn durable_task_kinds(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let task_kinds = state
        .durable()?
        .task_kinds()
        .iter()
        .map(|kind| json!({ "kind": kind.kind, "version": kind.version }))
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "taskKinds": task_kinds,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubmitDurableTaskRequest {
    kind: String,
    input: serde_json::Value,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    abandon_on_restart: bool,
}

async fn submit_durable_task(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<SubmitDurableTaskRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let durable = state.durable()?;
    if let Some(request_id) = request.request_id.as_deref() {
        match durable.replay(
            request_id,
            &request.kind,
            &request.input,
            request.background,
            request.abandon_on_restart,
        ) {
            Ok(Some(submitted)) => return Ok(Json(durable_submission_value(submitted))),
            Ok(None) => {}
            Err(error) if error.downcast_ref::<TaskRequestConflict>().is_some() => {
                return Err(StatusCode::CONFLICT);
            }
            Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }
    durable
        .validate_submission(&request.kind, &request.input, request.background)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let submitted = durable
        .submit_with_request_id(
            request.request_id,
            &request.kind,
            request.input,
            request.background,
            request.abandon_on_restart,
        )
        .map_err(|error| {
            if error.downcast_ref::<TaskRequestConflict>().is_some() {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        })?;
    Ok(Json(durable_submission_value(submitted)))
}

fn durable_submission_value(submitted: DurableSubmission) -> serde_json::Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "task": submitted.task,
        "submission": submitted.submission,
        "entry": submitted.entry,
    })
}

async fn list_durable_tasks(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let tasks = state
        .durable()?
        .tasks()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "tasks": tasks,
    })))
}

async fn get_durable_task(
    State(state): State<ServerState>,
    Path(raw_task_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let task_id = parse_durable_task_id(&raw_task_id)?;
    let task = state
        .durable()?
        .task(task_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "task": task,
    })))
}

async fn get_durable_submission(
    State(state): State<ServerState>,
    Path(raw_submission_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let submission_id = parse_durable_submission_id(&raw_submission_id)?;
    let submission = state
        .durable()?
        .submission(submission_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "submission": submission,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeliverDurableSignalRequest {
    signal: String,
    key: String,
    version: u32,
    value: serde_json::Value,
}

async fn deliver_durable_signal(
    State(state): State<ServerState>,
    Path(raw_task_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<DeliverDurableSignalRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    if request.signal.trim().is_empty()
        || request.signal.contains('/')
        || request.key.trim().is_empty()
        || request.version == 0
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let task_id = parse_durable_task_id(&raw_task_id)?;
    let delivery = state
        .durable()?
        .deliver_signal(
            task_id,
            &request.signal,
            &request.key,
            request.version,
            request.value,
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match delivery {
        SignalDelivery::Invalid => return Err(StatusCode::BAD_REQUEST),
        SignalDelivery::NotFound => return Err(StatusCode::NOT_FOUND),
        _ => {}
    }
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "taskId": task_id,
        "delivery": delivery,
    })))
}

async fn abort_durable_task(
    State(state): State<ServerState>,
    Path(raw_task_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let task_id = parse_durable_task_id(&raw_task_id)?;
    if state
        .durable()?
        .task(task_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .is_none()
    {
        return Err(StatusCode::NOT_FOUND);
    }
    let affected = state
        .durable()?
        .request_abort(task_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "taskId": task_id,
        "affected": affected,
    })))
}

#[derive(Debug, Deserialize)]
struct DurableEntriesQuery {
    after: Option<String>,
    limit: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DurableEntriesResponse {
    protocol_version: u32,
    conversation_id: ConversationId,
    entries: Vec<EntryRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_after: Option<i64>,
}

enum DurableEntriesHttpError {
    Status(StatusCode),
    InvalidLimit,
    InvalidAfter,
    UnknownAfter(i64),
}

impl From<StatusCode> for DurableEntriesHttpError {
    fn from(status: StatusCode) -> Self {
        Self::Status(status)
    }
}

impl IntoResponse for DurableEntriesHttpError {
    fn into_response(self) -> Response {
        match self {
            Self::Status(status) => status.into_response(),
            Self::InvalidLimit => session_http_error_response(
                StatusCode::BAD_REQUEST,
                "durable_entries_invalid_limit",
                &format!("limit must be an integer between 1 and {MAX_DURABLE_ENTRIES_PAGE_LIMIT}"),
                false,
            ),
            Self::InvalidAfter => session_http_error_response(
                StatusCode::BAD_REQUEST,
                "durable_entries_invalid_after",
                "after must be a positive Durable entry ID",
                false,
            ),
            Self::UnknownAfter(anchor) => session_http_error_response(
                StatusCode::BAD_REQUEST,
                "durable_entries_unknown_after",
                &format!("after anchor {anchor} is not an entry in this conversation"),
                false,
            ),
        }
    }
}

async fn get_durable_entries(
    State(state): State<ServerState>,
    Path(raw_conversation_id): Path<String>,
    Query(query): Query<DurableEntriesQuery>,
    headers: HeaderMap,
) -> Result<Json<DurableEntriesResponse>, DurableEntriesHttpError> {
    authorize(&headers, &state.owner_token)?;
    let conversation_id = parse_durable_conversation_id(&raw_conversation_id)?;
    if !state
        .durable()?
        .has_conversation(conversation_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let entries = state
        .durable()?
        .entries(conversation_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    // Without a cursor or limit this route keeps its original full-read shape.
    if query.after.is_none() && query.limit.is_none() {
        return Ok(Json(DurableEntriesResponse {
            protocol_version: PROTOCOL_VERSION,
            conversation_id,
            entries,
            next_after: None,
        }));
    }

    let limit = match query.limit.as_deref() {
        Some(raw_limit) => raw_limit
            .parse::<usize>()
            .ok()
            .filter(|limit| (1..=MAX_DURABLE_ENTRIES_PAGE_LIMIT).contains(limit))
            .ok_or(DurableEntriesHttpError::InvalidLimit)?,
        None => DEFAULT_DURABLE_ENTRIES_PAGE_LIMIT,
    };
    let after = match query.after.as_deref() {
        Some(raw_after) => Some(
            raw_after
                .parse::<i64>()
                .ok()
                .filter(|after| *after > 0)
                .ok_or(DurableEntriesHttpError::InvalidAfter)?,
        ),
        None => None,
    };
    let start = match after {
        Some(anchor) => entries
            .iter()
            .position(|entry| entry.id.get() == anchor)
            .map(|position| position + 1)
            .ok_or(DurableEntriesHttpError::UnknownAfter(anchor))?,
        None => 0,
    };
    let mut page: Vec<EntryRecord> = entries.into_iter().skip(start).take(limit + 1).collect();
    let next_after = if page.len() > limit {
        page.truncate(limit);
        page.last().map(|entry| entry.id.get())
    } else {
        None
    };
    Ok(Json(DurableEntriesResponse {
        protocol_version: PROTOCOL_VERSION,
        conversation_id,
        entries: page,
        next_after,
    }))
}

fn parse_durable_task_id(raw_id: &str) -> Result<DurableTaskId, StatusCode> {
    let id = raw_id.parse::<i64>().map_err(|_| StatusCode::NOT_FOUND)?;
    if id <= 0 {
        return Err(StatusCode::NOT_FOUND);
    }
    serde_json::from_value(json!(id)).map_err(|_| StatusCode::NOT_FOUND)
}

fn parse_durable_submission_id(raw_id: &str) -> Result<SubmissionId, StatusCode> {
    let id = raw_id.parse::<i64>().map_err(|_| StatusCode::NOT_FOUND)?;
    if id <= 0 {
        return Err(StatusCode::NOT_FOUND);
    }
    serde_json::from_value(json!(id)).map_err(|_| StatusCode::NOT_FOUND)
}

fn parse_durable_conversation_id(raw_id: &str) -> Result<ConversationId, StatusCode> {
    let id = raw_id.parse::<i64>().map_err(|_| StatusCode::NOT_FOUND)?;
    if id <= 0 {
        return Err(StatusCode::NOT_FOUND);
    }
    serde_json::from_value(json!(id)).map_err(|_| StatusCode::NOT_FOUND)
}

async fn access_info(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let principal = match authenticate(&headers, &state)? {
        AuthenticatedPrincipal::Owner => json!({ "kind": "owner" }),
        AuthenticatedPrincipal::Grant { grant, .. } => json!({
            "kind": "grant",
            "grantId": grant.id.to_string(),
            "sessionId": grant.session_id.to_string(),
            "permission": grant.permission,
            "expiresAtMs": grant.expires_at_ms,
        }),
    };
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "principal": principal,
    })))
}

#[derive(Deserialize)]
struct SessionListQuery {
    #[serde(default)]
    archived: bool,
}

async fn list_sessions(
    State(state): State<ServerState>,
    Query(query): Query<SessionListQuery>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let principal = authenticate(&headers, &state)?;
    let session_summaries = match principal {
        AuthenticatedPrincipal::Owner => state
            .sessions
            .session_summaries_for(query.archived)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        AuthenticatedPrincipal::Grant { bearer_token, .. } => {
            if query.archived {
                return Err(StatusCode::FORBIDDEN);
            }
            let summaries = state
                .grants
                .list_session_ids_for_token(&bearer_token)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                .into_iter()
                .map(|session_id| {
                    state
                        .sessions
                        .session_summary(session_id)
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            summaries
                .into_iter()
                .filter(|summary| summary.archived_at_ms.is_none())
                .collect()
        }
    };
    let sessions = session_summaries
        .iter()
        .map(|summary| summary.session_id.clone())
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessions": sessions,
        "sessionSummaries": session_summaries,
    })))
}

async fn create_session(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let session = state
        .sessions
        .create_session()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(created_session_response(session.session_id()))
}

fn created_session_response(session_id: SessionId) -> Json<serde_json::Value> {
    Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessionId": session_id.to_string(),
    }))
}

async fn archive_session(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<SessionArchiveResponse>, SessionHttpError> {
    set_session_archive(&state, &session_id, &headers, true).await
}

async fn restore_session(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<SessionArchiveResponse>, SessionHttpError> {
    set_session_archive(&state, &session_id, &headers, false).await
}

async fn set_session_archive(
    state: &ServerState,
    raw_session_id: &str,
    headers: &HeaderMap,
    archive: bool,
) -> Result<Json<SessionArchiveResponse>, SessionHttpError> {
    authorize(headers, &state.owner_token)?;
    let session_id =
        parse_session_id(raw_session_id).map_err(|_| SessionHttpError::InvalidSessionId)?;
    let archived_at_ms = state
        .sessions
        .set_archived(session_id, archive)
        .await
        .map_err(SessionHttpError::Access)?;
    Ok(Json(SessionArchiveResponse {
        protocol_version: PROTOCOL_VERSION,
        session_id: session_id.to_string(),
        archived_at_ms,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForkSessionRequest {
    #[serde(default)]
    entry_id: Option<String>,
    #[serde(default)]
    position: Option<SessionForkPosition>,
}

async fn fork_session(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<ForkSessionRequest>,
) -> Result<Json<serde_json::Value>, SessionHttpError> {
    authorize(&headers, &state.owner_token)?;
    let source_id = SessionId::from_str(&raw_session_id).map_err(|_| StatusCode::NOT_FOUND)?;
    let entry_id = request
        .entry_id
        .as_deref()
        .map(EntryId::from_str)
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let (session, selected_text, selected_images) = state
        .sessions
        .fork_session(source_id, entry_id, request.position)
        .await
        .map_err(|error| fork_session_http_error(source_id, error))?;
    Ok(forked_session_response(
        source_id,
        session.session_id(),
        selected_text,
        selected_images,
    ))
}

fn fork_session_http_error(source_id: SessionId, error: ForkSessionError) -> SessionHttpError {
    match error {
        ForkSessionError::NotFound => StatusCode::NOT_FOUND.into(),
        ForkSessionError::Archived => {
            SessionHttpError::Access(SessionAccessError::Archived(source_id))
        }
        ForkSessionError::InvalidTarget => StatusCode::BAD_REQUEST.into(),
        ForkSessionError::Busy => StatusCode::CONFLICT.into(),
        ForkSessionError::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR.into(),
    }
}

fn forked_session_response(
    source_id: SessionId,
    session_id: SessionId,
    selected_text: Option<String>,
    selected_images: Vec<ImageContent>,
) -> Json<serde_json::Value> {
    let mut response = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sourceSessionId": source_id.to_string(),
        "sessionId": session_id.to_string(),
    });
    if let Some(selected_text) = selected_text {
        response["selectedText"] = json!(selected_text);
    }
    if !selected_images.is_empty() {
        response["selectedImages"] = json!(selected_images);
    }
    Json(response)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateSessionGrantRequest {
    permission: SessionGrantPermission,
    #[serde(default)]
    expires_in_ms: Option<u64>,
}

async fn list_session_grants(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let session_id = parse_session_id(&raw_session_id)?;
    ensure_session_exists(&state.sessions, session_id)?;
    let grants = state
        .grants
        .list_active_grants_for_session(session_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessionId": session_id.to_string(),
        "grants": grants.iter().map(grant_metadata).collect::<Vec<_>>(),
    })))
}

async fn create_session_grant(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<CreateSessionGrantRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let session_id = parse_session_id(&raw_session_id)?;
    ensure_session_exists(&state.sessions, session_id)?;
    let CreatedSessionGrant {
        grant,
        bearer_token,
    } = state
        .grants
        .create(session_id, request.permission, request.expires_in_ms)
        .map_err(|error| {
            if error.downcast_ref::<InvalidGrantExpiry>().is_some() {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        })?;
    let mut response = grant_metadata(&grant);
    response["protocolVersion"] = json!(PROTOCOL_VERSION);
    response["bearerToken"] = json!(bearer_token);
    Ok(Json(response))
}

async fn revoke_session_grant(
    State(state): State<ServerState>,
    Path(raw_grant_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let grant_id = SessionGrantId::from_str(&raw_grant_id).map_err(|_| StatusCode::NOT_FOUND)?;
    let revoked = state
        .grants
        .revoke(grant_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if !revoked {
        return Err(StatusCode::NOT_FOUND);
    }
    let _ = state.grant_revocations.send(grant_id);
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "grantId": grant_id.to_string(),
        "revoked": true,
    })))
}

fn grant_metadata(grant: &SessionGrant) -> serde_json::Value {
    json!({
        "grantId": grant.id.to_string(),
        "sessionId": grant.session_id.to_string(),
        "permission": grant.permission,
        "createdAtMs": grant.created_at_ms,
        "revokedAtMs": grant.revoked_at_ms,
        "expiresAtMs": grant.expires_at_ms,
    })
}

fn parse_session_id(raw_session_id: &str) -> Result<SessionId, StatusCode> {
    SessionId::from_str(raw_session_id).map_err(|_| StatusCode::NOT_FOUND)
}

enum SessionHttpError {
    InvalidSessionId,
    EntryNotFound,
    Status(StatusCode),
    Access(SessionAccessError),
}

impl From<StatusCode> for SessionHttpError {
    fn from(status: StatusCode) -> Self {
        Self::Status(status)
    }
}

impl IntoResponse for SessionHttpError {
    fn into_response(self) -> Response {
        match self {
            Self::InvalidSessionId => session_http_error_response(
                StatusCode::NOT_FOUND,
                "session_not_found",
                "Invalid session ID",
                false,
            ),
            Self::EntryNotFound => session_http_error_response(
                StatusCode::NOT_FOUND,
                "session_entry_not_found",
                "The history cursor was not found in this session",
                false,
            ),
            Self::Status(status) => status.into_response(),
            Self::Access(error) => session_access_error_response(error),
        }
    }
}

async fn get_session_snapshot(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    read_http_session_snapshot(state, raw_session_id, headers, None).await
}

async fn read_http_session_snapshot(
    state: ServerState,
    raw_session_id: String,
    headers: HeaderMap,
    recent_limit: Option<NonZeroUsize>,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate(&headers, &state)?;
    let session = attach_http_session(&state, &principal, &raw_session_id).await?;
    let snapshot = session.snapshot_with_history_limit(recent_limit).await;
    // A grant can expire or be revoked while the worker is producing data.
    recheck_session_grant(&principal, session.session_id(), &state.grants)?;
    let snapshot =
        snapshot.map_err(|error| SessionHttpError::Access(SessionAccessError::Failed(error)))?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(snapshot)).into_response())
}

async fn attach_http_session(
    state: &ServerState,
    principal: &AuthenticatedPrincipal,
    raw_session_id: &str,
) -> Result<SessionHandle, SessionHttpError> {
    let session_id = authorize_http_session_id(principal, raw_session_id)?;
    let session = state
        .sessions
        .attach_session(session_id)
        .await
        .map_err(SessionHttpError::Access)?;
    recheck_session_grant(principal, session_id, &state.grants)?;
    Ok(session)
}

fn authorize_http_session_id(
    principal: &AuthenticatedPrincipal,
    raw_session_id: &str,
) -> Result<SessionId, SessionHttpError> {
    let session_id =
        parse_session_id(raw_session_id).map_err(|_| SessionHttpError::InvalidSessionId)?;
    if let AuthenticatedPrincipal::Grant { grant, .. } = principal
        && grant.session_id != session_id
    {
        return Err(StatusCode::FORBIDDEN.into());
    }
    Ok(session_id)
}

async fn read_saved_http_session<T: Send + 'static>(
    state: &ServerState,
    principal: &AuthenticatedPrincipal,
    session_id: SessionId,
    read: impl FnOnce(SessionSnapshot) -> Result<T, SessionHttpError> + Send + 'static,
) -> Result<T, SessionHttpError> {
    let sessions = state.sessions.clone();
    let result = tokio::task::spawn_blocking(move || {
        ensure_active_saved_session(&sessions, session_id)?;
        let snapshot = sessions
            .store
            .load(session_id)
            .map_err(SessionAccessError::from)
            .map_err(saved_session_access_error)?;
        read(snapshot)
    })
    .await;
    // Reading saved history can outlast a grant or overlap archival.
    recheck_session_grant(principal, session_id, &state.grants)?;
    ensure_active_saved_session(&state.sessions, session_id)?;
    result.map_err(|error| saved_session_access_error(SessionAccessError::Failed(error.into())))?
}

fn ensure_active_saved_session(
    sessions: &SessionManager,
    session_id: SessionId,
) -> Result<(), SessionHttpError> {
    match sessions.archived_at(session_id) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(SessionHttpError::Access(SessionAccessError::Archived(
            session_id,
        ))),
        Err(error) => Err(saved_session_access_error(SessionAccessError::Failed(
            error,
        ))),
    }
}

fn saved_session_access_error(error: SessionAccessError) -> SessionHttpError {
    match error {
        SessionAccessError::Failed(error) => {
            eprintln!("vanora: read saved session: {error:#}");
            SessionHttpError::Access(SessionAccessError::Failed(anyhow::anyhow!(
                "could not read the saved session"
            )))
        }
        error => SessionHttpError::Access(error),
    }
}

fn recheck_session_grant(
    principal: &AuthenticatedPrincipal,
    session_id: SessionId,
    grants: &SessionGrantStore,
) -> Result<(), StatusCode> {
    if matches!(principal, AuthenticatedPrincipal::Grant { .. })
        && active_grant_for_connection(principal, session_id, grants)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .is_none()
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(())
}

fn ensure_session_exists(
    sessions: &SessionManager,
    session_id: SessionId,
) -> Result<(), StatusCode> {
    let session_ids = sessions
        .session_ids()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if session_ids.contains(&session_id) {
        Ok(())
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

async fn session_websocket(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    Query(resume): Query<SessionWebSocketQuery>,
    headers: HeaderMap,
    websocket: WebSocketUpgrade,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate(&headers, &state)?;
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
    Ok(websocket
        .max_message_size(MAX_WEBSOCKET_MESSAGE_BYTES)
        .max_frame_size(MAX_WEBSOCKET_MESSAGE_BYTES)
        .max_write_buffer_size(MAX_WEBSOCKET_WRITE_BUFFER_BYTES)
        .protocols([WEBSOCKET_SUBPROTOCOL])
        .on_upgrade(move |socket| {
            websocket_connection(
                socket,
                session,
                sessions,
                grants,
                principal,
                revocations,
                resume.after,
            )
        }))
}

fn authorize(headers: &HeaderMap, owner_token: &str) -> Result<(), StatusCode> {
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if constant_time_equal(provided.as_bytes(), owner_token.as_bytes()) {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

fn authenticate(
    headers: &HeaderMap,
    state: &ServerState,
) -> Result<AuthenticatedPrincipal, StatusCode> {
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if constant_time_equal(provided.as_bytes(), state.owner_token.as_bytes()) {
        return Ok(AuthenticatedPrincipal::Owner);
    }

    let grant = state
        .grants
        .lookup_token(provided)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::UNAUTHORIZED)?;
    Ok(AuthenticatedPrincipal::Grant {
        grant,
        bearer_token: provided.to_owned(),
    })
}

fn authorize_rpc_input(
    principal: &AuthenticatedPrincipal,
    record: &RpcInputRecord,
    attached_session: SessionId,
    grants: &SessionGrantStore,
) -> Result<RpcAccess> {
    if matches!(principal, AuthenticatedPrincipal::Owner) {
        return Ok(RpcAccess::Allowed);
    }

    // Re-read the grant at every inbound RPC boundary. Work already accepted
    // by the session queue may finish, but a revocation prevents the next RPC.
    let Some(current_grant) = active_grant_for_connection(principal, attached_session, grants)?
    else {
        return Ok(RpcAccess::Revoked);
    };

    let RpcInputRecord::Command(command) = record else {
        return Ok(match current_grant.permission {
            SessionGrantPermission::View => RpcAccess::Forbidden,
            SessionGrantPermission::Full => RpcAccess::Allowed,
        });
    };

    if matches!(
        command,
        RpcCommand::ExportHtml { .. }
            | RpcCommand::NewSession { .. }
            | RpcCommand::Fork { .. }
            | RpcCommand::Clone { .. }
            | RpcCommand::SwitchSession { .. }
    ) {
        return Ok(RpcAccess::Forbidden);
    }

    Ok(match current_grant.permission {
        SessionGrantPermission::Full => RpcAccess::Allowed,
        SessionGrantPermission::View => match command {
            RpcCommand::GetState { .. }
            | RpcCommand::GetMessages { .. }
            | RpcCommand::GetForkMessages { .. }
            | RpcCommand::GetEntries { .. }
            | RpcCommand::GetTree { .. }
            | RpcCommand::GetLastAssistantText { .. }
            | RpcCommand::GetSessionStats { .. }
            | RpcCommand::GetCommands { .. } => RpcAccess::Allowed,
            RpcCommand::Prompt { .. }
            | RpcCommand::Steer { .. }
            | RpcCommand::FollowUp { .. }
            | RpcCommand::Abort { .. }
            | RpcCommand::ClearQueue { .. }
            | RpcCommand::SetSteeringMode { .. }
            | RpcCommand::SetFollowUpMode { .. }
            | RpcCommand::SetThinkingLevel { .. }
            | RpcCommand::SetModel { .. }
            | RpcCommand::CycleModel { .. }
            | RpcCommand::GetAvailableModels { .. }
            | RpcCommand::GetAvailableThinkingLevels { .. }
            | RpcCommand::CycleThinkingLevel { .. }
            | RpcCommand::SetAutoCompaction { .. }
            | RpcCommand::SetAutoRetry { .. }
            | RpcCommand::AbortRetry { .. }
            | RpcCommand::ReplyInteraction { .. }
            | RpcCommand::Bash { .. }
            | RpcCommand::AbortBash { .. }
            | RpcCommand::ExportHtml { .. }
            | RpcCommand::SetSessionName { .. }
            | RpcCommand::SetGoal { .. }
            | RpcCommand::SetPlan { .. }
            | RpcCommand::Compact { .. }
            | RpcCommand::NewSession { .. }
            | RpcCommand::Fork { .. }
            | RpcCommand::Clone { .. }
            | RpcCommand::SwitchSession { .. } => RpcAccess::Forbidden,
        },
    })
}

fn active_grant_for_connection(
    principal: &AuthenticatedPrincipal,
    attached_session: SessionId,
    grants: &SessionGrantStore,
) -> Result<Option<SessionGrant>> {
    let AuthenticatedPrincipal::Grant {
        grant: handshake_grant,
        bearer_token,
    } = principal
    else {
        return Ok(None);
    };

    let Some(current_grant) = grants.lookup_token(bearer_token)? else {
        return Ok(None);
    };
    if current_grant.id != handshake_grant.id
        || current_grant.session_id != handshake_grant.session_id
        || current_grant.permission != handshake_grant.permission
        || current_grant.session_id != attached_session
    {
        return Ok(None);
    }
    Ok(Some(current_grant))
}

fn grant_recheck_delay(principal: &AuthenticatedPrincipal) -> std::time::Duration {
    let AuthenticatedPrincipal::Grant { grant, .. } = principal else {
        return std::time::Duration::from_secs(1);
    };
    let Some(expires_at_ms) = grant.expires_at_ms else {
        return std::time::Duration::from_secs(1);
    };
    let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return std::time::Duration::from_secs(1);
    };
    let Ok(now_ms) = u64::try_from(now.as_millis()) else {
        return std::time::Duration::from_secs(1);
    };
    if expires_at_ms <= now_ms {
        return std::time::Duration::ZERO;
    }

    // Recheck at the expiry boundary when it is nearby; otherwise the regular
    // one-second check is already the earliest useful wakeup.
    let remaining_ms = expires_at_ms.saturating_sub(now_ms);
    std::time::Duration::from_millis(remaining_ms.min(1_000))
}

fn parse_websocket_input(text: &str) -> std::result::Result<RpcWebSocketInput, Box<RpcResponse>> {
    // Parse the JSON value first so a well-formed request with an unknown
    // command type can receive a correlated failure instead of a generic
    // parse error. Malformed JSON keeps the uncorrelated "parse" response.
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| Box::new(RpcResponse::failure(None, "parse", error.to_string())))?;
    match serde_json::from_value::<RpcWebSocketInput>(value.clone()) {
        Ok(input) => Ok(input),
        Err(error) => {
            if let Some((id, command)) = unknown_command_correlation(&value) {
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

/// Recover the correlation ID and command name from an unknown command
/// object. Known commands that fail to decode keep the generic parse error.
fn unknown_command_correlation(value: &serde_json::Value) -> Option<(Option<String>, String)> {
    let object = value.as_object()?;
    let command = object.get("type")?.as_str()?;
    if known_websocket_record_type(command) {
        return None;
    }
    let id = object
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Some((id, command.to_owned()))
}

fn known_websocket_record_type(command: &str) -> bool {
    matches!(
        command,
        COMMAND_PROMPT
            | COMMAND_STEER
            | COMMAND_FOLLOW_UP
            | COMMAND_ABORT
            | COMMAND_CLEAR_QUEUE
            | COMMAND_SET_STEERING_MODE
            | COMMAND_SET_FOLLOW_UP_MODE
            | COMMAND_SET_THINKING_LEVEL
            | COMMAND_SET_MODEL
            | COMMAND_CYCLE_MODEL
            | COMMAND_GET_AVAILABLE_MODELS
            | COMMAND_CYCLE_THINKING_LEVEL
            | COMMAND_GET_AVAILABLE_THINKING_LEVELS
            | COMMAND_SET_AUTO_COMPACTION
            | COMMAND_SET_AUTO_RETRY
            | COMMAND_ABORT_RETRY
            | COMMAND_REPLY_INTERACTION
            | COMMAND_BASH
            | COMMAND_ABORT_BASH
            | COMMAND_EXPORT_HTML
            | COMMAND_SET_SESSION_NAME
            | COMMAND_COMPACT
            | COMMAND_NEW_SESSION
            | COMMAND_FORK
            | COMMAND_CLONE
            | COMMAND_SWITCH_SESSION
            | COMMAND_GET_STATE
            | COMMAND_GET_MESSAGES
            | COMMAND_GET_FORK_MESSAGES
            | COMMAND_GET_ENTRIES
            | COMMAND_GET_TREE
            | COMMAND_GET_LAST_ASSISTANT_TEXT
            | COMMAND_GET_SESSION_STATS
            | COMMAND_GET_COMMANDS
            | "rpc_request"
            | "interaction_response"
    )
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

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (left, right)| {
            difference | (*left ^ *right)
        })
        == 0
}

enum SocketOutput {
    Record(RpcOutputRecord),
    SessionEvent {
        session_id: SessionId,
        record: RpcOutputRecord,
    },
    SetSession {
        session_id: SessionId,
        acknowledged: oneshot::Sender<()>,
    },
    Ping,
    Flush,
    Close,
}

enum SubscriptionSwitch {
    Prepare {
        session: SessionHandle,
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
    sender: &mpsc::Sender<SocketOutput>,
    session_id: SessionId,
    event: PublishedSessionEvent,
    last_cursor: &mut Option<u64>,
) -> bool {
    let record = match (event.cursor, event.replayed, event.record) {
        (Some(cursor), replayed, RpcOutputRecord::Event(event)) => {
            *last_cursor = Some(cursor);
            RpcOutputRecord::SessionEvent(SessionEventEnvelope {
                event_type: SessionEventType::Event,
                session_id: session_id.to_string(),
                cursor,
                replayed,
                event,
            })
        }
        (cursor, _, record) => {
            if let Some(cursor) = cursor {
                *last_cursor = Some(cursor);
            }
            record
        }
    };
    sender
        .send(SocketOutput::SessionEvent { session_id, record })
        .await
        .is_ok()
}

async fn drain_subscription_pending(
    sender: &mpsc::Sender<SocketOutput>,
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
    sender: &mpsc::Sender<SocketOutput>,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RpcAccess {
    Allowed,
    Forbidden,
    Revoked,
}

fn websocket_output_message(record: &RpcOutputRecord) -> Option<Message> {
    let size = serialized_json_size(record).ok()?;
    let json = if size > MAX_WEBSOCKET_MESSAGE_BYTES {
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
        if serialized_json_size(&replacement).ok()? > MAX_WEBSOCKET_MESSAGE_BYTES {
            return None;
        }
        serde_json::to_string(&replacement).ok()?
    } else {
        serde_json::to_string(record).ok()?
    };
    Some(Message::Text(json.into()))
}

async fn wait_for_websocket_idle(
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

async fn websocket_connection(
    socket: WebSocket,
    session: SessionHandle,
    sessions: SessionManager,
    grants: Arc<SessionGrantStore>,
    principal: AuthenticatedPrincipal,
    mut revocations: broadcast::Receiver<SessionGrantId>,
    resume_after: Option<u64>,
) {
    let attached_session_id = session.session_id();
    let grant_id = match &principal {
        AuthenticatedPrincipal::Grant { grant, .. } => Some(grant.id),
        AuthenticatedPrincipal::Owner => None,
    };
    let connection_revoked = Arc::new(AtomicBool::new(false));
    let (session_shutdown_updates, mut session_shutdown) = watch::channel(session.shutdown.clone());
    let mut subscription = session.subscribe_from(resume_after);
    let initial_cursor = subscription.base_cursor;
    let (outbound, mut outbound_receiver) = mpsc::channel(SOCKET_OUTBOUND_CAPACITY);
    let (subscription_switches, mut subscription_switch_receiver) = mpsc::channel(1);
    let event_sender = outbound.clone();
    let mut event_session_id = session.session_id();
    let mut event_session = session.clone();
    let event_task = tokio::spawn(async move {
        let mut prepared_session = None;
        let mut paused = false;
        let mut last_event_cursor = Some(resume_after.unwrap_or(initial_cursor));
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
                            prepared_session = Some(session);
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
                            }
                            paused = false;
                            let _ = acknowledged.send(());
                        }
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
    let mut writer_session_id = session.session_id();
    let mut writer_task = tokio::spawn(async move {
        while let Some(output) = outbound_receiver.recv().await {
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
                    let Some(message) = websocket_output_message(&record) else {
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

    let (requests, request_receiver) = mpsc::channel::<SocketRpcRequest>(SOCKET_INBOUND_CAPACITY);
    let dispatch_task = tokio::spawn(dispatch_requests(
        request_receiver,
        session,
        outbound.clone(),
        sessions,
        subscription_switches,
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
                                let (record, request_id) = match input {
                                    RpcWebSocketInput::Request(envelope) => (
                                        RpcInputRecord::Command(envelope.command),
                                        Some(envelope.request_id),
                                    ),
                                    RpcWebSocketInput::Record(record) => (record, None),
                                };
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
                                        if requests.send(SocketRpcRequest { record, request_id }).await.is_err() {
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
        _ = wait_for_attached_worker_stop(&mut session_shutdown) => {
            connection_revoked.store(true, Ordering::SeqCst);
            let _ = outbound.try_send(SocketOutput::Close);
        }
        () = read_socket => {}
        // This deadline also cancels reads stalled on an output or command queue.
        () = wait_for_websocket_idle(frame_activity, &outbound) => {}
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
    outbound: &mpsc::Sender<SocketOutput>,
    subscription_switches: &mpsc::Sender<SubscriptionSwitch>,
) -> bool {
    let (prepare_acknowledged, prepare_response) = oneshot::channel();
    if subscription_switches
        .send(SubscriptionSwitch::Prepare {
            session: new_session.clone(),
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
    mut requests: mpsc::Receiver<SocketRpcRequest>,
    mut session: SessionHandle,
    outbound: mpsc::Sender<SocketOutput>,
    sessions: SessionManager,
    subscription_switches: mpsc::Sender<SubscriptionSwitch>,
) {
    let mut replies = FuturesUnordered::new();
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
        let SocketRpcRequest { record, request_id } = input;
        let switches_session = matches!(
            &record,
            RpcInputRecord::Command(
                RpcCommand::NewSession { .. } | RpcCommand::Fork { .. } | RpcCommand::Clone { .. }
            )
        );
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
        if let RpcInputRecord::Command(RpcCommand::NewSession { id, parent_session }) = &record {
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

            let new_session = match sessions.create_session_with_parent(parent_session.as_deref()) {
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
            let response = RpcOutputRecord::Response(RpcResponse::success(
                id.clone(),
                "new_session",
                Some(
                    serde_json::to_value(vanora_protocol::NewSessionResult {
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
            RpcInputRecord::Command(RpcCommand::Fork { entry_id, .. }) => {
                let result = match entry_id.parse::<EntryId>() {
                    Ok(entry_id) => sessions
                        .fork_session(
                            session.session_id(),
                            Some(entry_id),
                            Some(SessionForkPosition::Before),
                        )
                        .await
                        .map_err(fork_session_error_text),
                    Err(error) => Err(error.to_string()),
                };
                Some((result, true))
            }
            RpcInputRecord::Command(RpcCommand::Clone { .. }) => {
                let result = sessions
                    .fork_session(session.session_id(), None, Some(SessionForkPosition::At))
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
        let reply = enqueue_socket_request(&session, request_id, record).await;
        replies.push(resolve_socket_reply(reply, id, command));
    }
}

async fn send_socket_reply(
    outbound: &mpsc::Sender<SocketOutput>,
    reply: Option<RpcOutputRecord>,
) -> bool {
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

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn mutex_lock<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn emit<T: Serialize>(events: &SessionEventHub, value: T) -> Result<()> {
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

fn model_identity_changed(previous: &serde_json::Value, current: &serde_json::Value) -> bool {
    ["provider", "id", "api"]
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
                vanora_protocol::PlanDecision::AcceptEdits => {
                    vanora_core::PlanDecision::AcceptEdits
                }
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

async fn wait_for_worker_shutdown(shutdown: &mut watch::Receiver<bool>) {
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

async fn run_worker(
    mut agent: AgentSession,
    mut commands: mpsc::Receiver<WorkerRequest>,
    events: SessionEventHub,
    pending: PendingInteractionRouter,
    mut shutdown: watch::Receiver<bool>,
    operation_gate: Arc<AsyncMutex<()>>,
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
                    let _operation_guard = operation_gate.lock().await;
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
    operation_gate: &'a Arc<AsyncMutex<()>>,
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
    let _operation_guard = operation_gate.lock().await;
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
    operation_gate: &'a Arc<AsyncMutex<()>>,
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
    let _operation_guard = operation_gate.lock().await;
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

fn pi_usage_value(usage: &vanora_core::ProviderUsage) -> serde_json::Value {
    let cost = usage.cost.as_ref().map_or_else(
        || json!({"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0}),
        |cost| {
            json!({
                "input": cost.input,
                "output": cost.output,
                "cacheRead": cost.cache_read,
                "cacheWrite": cost.cache_write,
                "total": cost.total,
            })
        },
    );
    json!({
        "input": usage.input_tokens,
        "output": usage.output_tokens,
        "cacheRead": usage.cache_read_tokens,
        "cacheWrite": usage.cache_write_tokens,
        "totalTokens": usage.total_tokens,
        "cost": cost,
    })
}

fn compact_result_value(
    result: ManualCompactionResult,
) -> std::result::Result<serde_json::Value, String> {
    let usage = result.usage.as_ref().map(pi_usage_value);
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

fn success(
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
        } => {
            let previous = agent.model_info().ok().map(public_model_info);
            match agent.set_model(&provider, &model_id).await {
                Ok(model) => {
                    model_snapshot.refresh(agent).await;
                    let model = public_model_info(model);
                    if previous
                        .as_ref()
                        .is_some_and(|previous| model_identity_changed(previous, &model))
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
                            .is_some_and(|previous| model_identity_changed(previous, &model))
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

fn failure(
    id: Option<String>,
    command: impl Into<String>,
    error: impl Into<String>,
) -> RpcOutputRecord {
    RpcOutputRecord::Response(RpcResponse::failure(id, command, error))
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
    operation_gate: &'a Arc<AsyncMutex<()>>,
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
    let _operation_guard = operation_gate.lock().await;
    let run_id = Uuid::new_v4().to_string();
    if let Err(error) = events.begin_run(&run_id, id.as_deref()) {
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
    let _ = events.settle_run(
        SessionRunSummary { run_id, outcome },
        settled_prompt_id,
        prompt_succeeded,
        settled_error,
    );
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
        } => match pending_switch.request_model(&provider, &model_id) {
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

fn capture_session_snapshot(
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
        None => (reader.load_flat()?, None),
    };
    let queue = queue.snapshot();
    events.publish_queue_state(queue_status_from_snapshot(&queue));
    let activity = events.snapshot_activity();
    let state = session_state_from_snapshot(
        &snapshot,
        Some(&queue),
        activity.active_bash.is_some(),
        activity.active_compaction.is_some(),
    );
    Ok(SessionSnapshotResponse {
        protocol_version: PROTOCOL_VERSION,
        cursor: activity.cursor,
        state,
        entries: GetEntriesResult {
            entries: snapshot
                .entries
                .iter()
                .map(pi_compatible_session_entry)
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
) -> RpcSessionState {
    let queue_status = queue.map(queue_status_from_snapshot);
    RpcSessionState {
        session_id: snapshot.session_id.map(|session_id| session_id.to_string()),
        session_name: snapshot.session_name.clone(),
        model: snapshot.model.clone().map(public_model_info),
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
    }
}

fn session_is_busy(queue: AgentQueueStatus, bash_running: bool, compacting: bool) -> bool {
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
            session_read_value(reader, |snapshot| {
                let queue = queue.snapshot();
                events.publish_queue_state(queue_status_from_snapshot(&queue));
                Ok(serde_json::to_value(session_state_from_snapshot(
                    &snapshot,
                    Some(&queue),
                    events.is_bash_running(),
                    events.is_compacting(),
                ))?)
            }),
        ),
        RpcCommand::GetMessages { id } => (
            id.clone(),
            "get_messages",
            session_read_value(reader, |snapshot| {
                Ok(serde_json::to_value(GetMessagesResult {
                    messages: snapshot.messages,
                })?)
            }),
        ),
        RpcCommand::GetForkMessages { id } => (
            id.clone(),
            "get_fork_messages",
            session_read_value(reader, |snapshot| {
                let messages = snapshot
                    .fork_messages
                    .into_iter()
                    .map(serde_json::from_value::<ForkMessage>)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(serde_json::to_value(GetForkMessagesResult { messages })?)
            }),
        ),
        RpcCommand::GetEntries { id, since } => (
            id.clone(),
            "get_entries",
            session_read_value(reader, |snapshot| {
                let entries = snapshot
                    .entries_since(since.as_deref())?
                    .iter()
                    .map(pi_compatible_session_entry)
                    .collect();
                Ok(serde_json::to_value(GetEntriesResult {
                    entries,
                    leaf_id: snapshot.active_leaf,
                })?)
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
            session_read_value(reader, |snapshot| {
                Ok(serde_json::to_value(GetLastAssistantTextResult {
                    text: snapshot.last_assistant_text,
                })?)
            }),
        ),
        RpcCommand::GetSessionStats { id } => (
            id.clone(),
            "get_session_stats",
            session_read_value(reader, |snapshot| {
                let mut stats = snapshot.stats;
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

/// Add Pi's label-entry discriminator and fields to the server's otherwise
/// Vanora-shaped entry. Existing `kind`/`data` fields remain so protocol v4
/// clients can keep projecting the slot and tree.
fn pi_compatible_session_entry(entry: &serde_json::Value) -> serde_json::Value {
    let kind = entry.get("kind").and_then(serde_json::Value::as_str);
    match kind {
        Some("label") => pi_compatible_label_entry(entry),
        Some("branch_summary") => pi_compatible_branch_summary_entry(entry),
        Some("compaction") => pi_compatible_compaction_entry(entry),
        _ => entry.clone(),
    }
}

fn pi_compatible_entry_base(
    entry: &serde_json::Value,
    entry_type: &str,
) -> Option<serde_json::Value> {
    let created_at_ms = entry.get("created_at_ms")?.as_u64()?;
    let timestamp = pi_iso_timestamp(created_at_ms)?;
    let mut mapped = entry.clone();
    let object = mapped.as_object_mut()?;
    object.insert("type".to_owned(), json!(entry_type));
    if let Some(parent_id) = entry.get("parent_id").filter(|parent| !parent.is_null()) {
        object.insert("parentId".to_owned(), parent_id.clone());
    }
    object.insert("timestamp".to_owned(), json!(timestamp));
    Some(mapped)
}

fn pi_compatible_label_entry(entry: &serde_json::Value) -> serde_json::Value {
    let Some(target_id) = entry
        .pointer("/data/targetId")
        .and_then(serde_json::Value::as_str)
    else {
        return entry.clone();
    };
    let Some(mut mapped) = pi_compatible_entry_base(entry, "label") else {
        return entry.clone();
    };
    let Some(object) = mapped.as_object_mut() else {
        return entry.clone();
    };
    object.insert("targetId".to_owned(), json!(target_id));
    if let Some(label) = entry
        .pointer("/data/label")
        .and_then(serde_json::Value::as_str)
    {
        object.insert("label".to_owned(), json!(label));
    }
    mapped
}

fn pi_compatible_compaction_entry(entry: &serde_json::Value) -> serde_json::Value {
    let Some(data) = entry.get("data") else {
        return entry.clone();
    };
    let Some(summary) = data.get("summary").and_then(serde_json::Value::as_str) else {
        return entry.clone();
    };
    let Some(tokens_before) = data.get("tokensBefore").and_then(serde_json::Value::as_u64) else {
        return entry.clone();
    };
    let Some(mut mapped) = pi_compatible_entry_base(entry, "compaction") else {
        return entry.clone();
    };
    let Some(object) = mapped.as_object_mut() else {
        return entry.clone();
    };
    object.insert("summary".to_owned(), json!(summary));
    object.insert(
        "firstKeptEntryId".to_owned(),
        data.get("firstKeptEntryId")
            .cloned()
            .unwrap_or_else(|| entry.get("id").cloned().unwrap_or(serde_json::Value::Null)),
    );
    object.insert("tokensBefore".to_owned(), json!(tokens_before));
    if let Some(details) = data.get("details") {
        object.insert("details".to_owned(), details.clone());
    }
    if let Some(usage) = data.get("usage") {
        let usage = serde_json::from_value::<vanora_core::ProviderUsage>(usage.clone())
            .map(|usage| pi_usage_value(&usage))
            .unwrap_or_else(|_| usage.clone());
        object.insert("usage".to_owned(), usage);
    }
    if let Some(from_hook) = data.get("fromHook") {
        object.insert("fromHook".to_owned(), from_hook.clone());
    }
    mapped
}

fn pi_compatible_branch_summary_entry(entry: &serde_json::Value) -> serde_json::Value {
    let Some(data) = entry.get("data") else {
        return entry.clone();
    };
    let Some(from_id) = data.get("fromId").and_then(serde_json::Value::as_str) else {
        return entry.clone();
    };
    let Some(summary) = data.get("summary").and_then(serde_json::Value::as_str) else {
        return entry.clone();
    };
    let Some(mut mapped) = pi_compatible_entry_base(entry, "branch_summary") else {
        return entry.clone();
    };
    let Some(object) = mapped.as_object_mut() else {
        return entry.clone();
    };
    object.insert("fromId".to_owned(), json!(from_id));
    object.insert("summary".to_owned(), json!(summary));
    if let Some(details) = data.get("details") {
        object.insert("details".to_owned(), details.clone());
    }
    if let Some(usage) = data.get("usage") {
        let usage = serde_json::from_value::<vanora_core::ProviderUsage>(usage.clone())
            .map(|usage| pi_usage_value(&usage))
            .unwrap_or_else(|_| usage.clone());
        object.insert("usage".to_owned(), usage);
    }
    if let Some(from_hook) = data.get("fromHook") {
        object.insert("fromHook".to_owned(), from_hook.clone());
    }
    mapped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_unknown_command_keeps_its_request_id_and_name() {
        let response = parse_websocket_input(r#"{"type":"set_theme","id":"req-1"}"#)
            .expect_err("unknown command must fail");
        assert!(!response.success);
        assert_eq!(response.id.as_deref(), Some("req-1"));
        assert_eq!(response.command, "set_theme");
        assert_eq!(
            response.error.as_deref(),
            Some("unknown command: set_theme")
        );
    }

    #[test]
    fn websocket_malformed_json_returns_an_uncorrelated_parse_failure() {
        let response = parse_websocket_input(r#"{"type":"set_model","id":"req-1""#)
            .expect_err("malformed JSON must fail");
        assert!(!response.success);
        assert!(response.id.is_none());
        assert_eq!(response.command, "parse");
        assert!(response.error.is_some());
    }

    #[test]
    fn websocket_known_command_with_bad_fields_keeps_the_parse_error() {
        let response = parse_websocket_input(r#"{"type":"set_model","id":"req-1"}"#)
            .expect_err("missing model fields must fail");
        assert!(!response.success);
        assert!(response.id.is_none());
        assert_eq!(response.command, "parse");
    }

    #[test]
    fn compact_usage_uses_pi_token_names() {
        let value = compact_result_value(ManualCompactionResult {
            summary: Some("summary".to_owned()),
            tokens_before: 100,
            estimated_tokens_after: 20,
            first_kept_entry_id: None,
            retained_messages: 1,
            usage: Some(vanora_core::ProviderUsage {
                input_tokens: 95,
                output_tokens: 5,
                cache_read_tokens: 3,
                cache_write_tokens: 2,
                total_tokens: 105,
                ..vanora_core::ProviderUsage::default()
            }),
        })
        .expect("compact result value");
        let usage = &value["usage"];
        assert_eq!(usage["input"], 95);
        assert_eq!(usage["output"], 5);
        assert_eq!(usage["cacheRead"], 3);
        assert_eq!(usage["cacheWrite"], 2);
        assert_eq!(usage["totalTokens"], 105);
        assert_eq!(usage["cost"]["total"], 0.0);
        assert!(usage.get("inputTokens").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn websocket_activity_restarts_the_probe_and_timeout() {
        let started = tokio::time::Instant::now();
        let (received, activity) = watch::channel(started);
        let (outbound, mut messages) = mpsc::channel(1);
        let watchdog =
            tokio::spawn(async move { wait_for_websocket_idle(activity, &outbound).await });
        let ping_timeout = WEBSOCKET_PING_AFTER + Duration::from_secs(1);

        let first = tokio::time::timeout(ping_timeout, messages.recv())
            .await
            .expect("first probe deadline");
        assert!(matches!(first, Some(SocketOutput::Ping)));
        assert!(started.elapsed() >= WEBSOCKET_PING_AFTER);

        let received_at = tokio::time::Instant::now();
        received.send_replace(received_at);
        let second = tokio::time::timeout(ping_timeout, messages.recv())
            .await
            .expect("rearmed probe deadline");
        assert!(matches!(second, Some(SocketOutput::Ping)));
        assert!(received_at.elapsed() >= WEBSOCKET_PING_AFTER);

        tokio::time::timeout(
            WEBSOCKET_IDLE_TIMEOUT - WEBSOCKET_PING_AFTER + Duration::from_secs(1),
            watchdog,
        )
        .await
        .expect("idle close deadline")
        .expect("watchdog task");
        assert!(received_at.elapsed() >= WEBSOCKET_IDLE_TIMEOUT);
        assert!(
            messages.recv().await.is_none(),
            "only one probe per idle period"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn websocket_idle_deadline_does_not_wait_for_outbound_capacity() {
        let started = tokio::time::Instant::now();
        let (_received, activity) = watch::channel(started);
        let (outbound, _messages) = mpsc::channel(1);
        assert!(outbound.try_send(SocketOutput::Flush).is_ok());

        tokio::time::timeout(
            WEBSOCKET_IDLE_TIMEOUT + Duration::from_secs(1),
            wait_for_websocket_idle(activity, &outbound),
        )
        .await
        .expect("idle close with a full writer queue");
        assert!(started.elapsed() >= WEBSOCKET_IDLE_TIMEOUT);
    }

    #[tokio::test]
    async fn session_access_errors_are_structured_and_retryable() {
        let response = session_access_error_response(SessionAccessError::Failed(anyhow::anyhow!(
            "model is temporarily unavailable"
        )));
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers()[SESSION_ERROR_CODE_HEADER],
            "session_restore_failed"
        );
        assert_eq!(
            response.headers()[header::RETRY_AFTER].to_str().unwrap(),
            "1"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read error body");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("decode error body");
        assert_eq!(body["error"]["code"], "session_restore_failed");
        assert_eq!(body["error"]["retryable"], true);
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("model is temporarily unavailable")
        );

        let response =
            session_access_error_response(SessionAccessError::NotFound(SessionId::new()));
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            response.headers()[SESSION_ERROR_CODE_HEADER],
            "session_not_found"
        );
        assert!(!response.headers().contains_key(header::RETRY_AFTER));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read error body");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("decode error body");
        assert_eq!(body["error"]["code"], "session_not_found");
        assert_eq!(body["error"]["retryable"], false);
    }

    #[test]
    fn label_entries_keep_server_fields_and_add_pi_shape() {
        let id = EntryId::new();
        let target = EntryId::new();
        let entry = json!({
            "id": id.to_string(),
            "parent_id": target.to_string(),
            "created_at_ms": 0,
            "kind": "label",
            "data": {"targetId": target.to_string(), "label": "checkpoint"},
        });

        let mapped = pi_compatible_session_entry(&entry);
        assert_eq!(mapped["kind"], json!("label"));
        assert_eq!(mapped["type"], json!("label"));
        assert_eq!(mapped["id"], json!(id.to_string()));
        assert_eq!(mapped["parentId"], json!(target.to_string()));
        assert_eq!(mapped["targetId"], json!(target.to_string()));
        assert_eq!(mapped["label"], json!("checkpoint"));
        assert_eq!(mapped["timestamp"], json!("1970-01-01T00:00:00.000Z"));

        let cleared = json!({
            "id": id.to_string(),
            "parent_id": null,
            "created_at_ms": 0,
            "kind": "label",
            "data": {"targetId": target.to_string()},
        });
        let mapped = pi_compatible_session_entry(&cleared);
        assert_eq!(mapped["type"], json!("label"));
        assert!(mapped.get("label").is_none());
        assert!(mapped.get("parentId").is_none());
    }

    #[test]
    fn branch_summary_entries_keep_server_fields_and_add_pi_shape() {
        let id = EntryId::new();
        let target = EntryId::new();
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

        let mapped = pi_compatible_session_entry(&entry);
        assert_eq!(mapped["kind"], json!("branch_summary"));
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
    }

    #[test]
    fn compaction_entries_keep_server_fields_and_add_pi_shape() {
        let id = EntryId::new();
        let first_kept = EntryId::new();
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

        let mapped = pi_compatible_session_entry(&entry);
        assert_eq!(mapped["kind"], json!("compaction"));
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
    }
}
