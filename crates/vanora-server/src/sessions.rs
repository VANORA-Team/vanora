//! Session workers, supervisors, event hubs, and client attachments.

use anyhow::{Result, bail, ensure};
use futures_util::FutureExt;
use serde::Serialize;
use serde_json::json;
use std::{
    collections::HashMap, collections::HashSet, collections::VecDeque, num::NonZeroUsize,
    path::PathBuf, sync::Arc, sync::Mutex, sync::RwLock, sync::Weak, sync::atomic::AtomicBool,
    sync::atomic::Ordering,
};
use tokio::{
    sync::Mutex as AsyncMutex, sync::Semaphore, sync::broadcast, sync::mpsc, sync::oneshot,
    sync::watch, time::Instant,
};
use uuid::Uuid;
use vanora_core::permissions::SandboxMode;
use vanora_core::workspace_resources::{WorkspaceResourceOptions, WorkspaceSessionResources};
use vanora_core::workspace_trust::{WorkspaceTrust, WorkspaceTrustStore, resolve_workspace};
use vanora_core::{
    AgentEvent, AgentQueueHandle, AgentQueueStatus, AgentSession, BashControlHandle,
    CancellationToken, ComputerUseControl, EntryId, ImageContent, InteractionRequest, ModelConfig,
    ModelRecord, ModelSpeed, PermissionMode, PromptTemplates, RunConfig, SessionDefaults,
    SessionError, SessionForkPosition, SessionForkSelectionError, SessionForkTarget, SessionId,
    SessionImport, SessionReadHandle, SessionSnapshot, SessionStartConfig, SessionStore,
    SkillCatalog, ThinkingSelection, ToolCommandExecutor, ToolCommandFuture, ToolCommandOutput,
    ToolCommandRequest, VanoraSettings, configured_chat_models_with_config,
    select_session_fork_target,
};
use vanora_protocol::{
    InteractionRequestMessage, RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse,
    SessionActiveBash, SessionActiveCompaction, SessionActiveRun, SessionBashSummary,
    SessionCompactionSummary, SessionListItem, SessionRunSummary, SessionSettingChange,
    SessionSnapshotResponse, SessionStateChange,
    host_task::{HostTaskExecution, HostTaskRecord},
};

use crate::active_run::ActiveRun;
use crate::compaction_activity::CompactionUpdate;
use crate::grants::SessionGrantStore;
use crate::host_tasks::{
    DirectoryIdentity, OWNER_TASK_SUBMITTER, ensure_separate_directory, revalidate_task_directory,
};
use crate::rpc_ledger::{RpcRequestLedger, SessionRuntimeStore};
use crate::rpc_request_store::{RpcRequestStore, RpcRequestStoreFactory};
use crate::session_worker::{capture_session_snapshot, session_is_busy};
use crate::sync::{mutex_lock, read_lock, write_lock};

use crate::active_bash;
use crate::session_worker::run_worker;

use anyhow::Context;
use std::{path::Path, time::Duration};

mod legacy;

const EVENT_CAPACITY: usize = 256;
const EVENT_JOURNAL_CAPACITY: usize = 256;
const EVENT_JOURNAL_MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const EVENT_JOURNAL_MAX_RECORD_BYTES: usize = 256 * 1024;
const COMMAND_CAPACITY: usize = 128;
const SESSION_WORKER_SHUTDOWN_GRACE: Duration = Duration::from_secs(30);
const SESSION_WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const SESSION_WORKER_IDLE_CHECK: Duration = Duration::from_secs(30);
/// Prune unreferenced per-session gate entries once a gate map reaches this size.
const SESSION_GATE_PRUNE_THRESHOLD: usize = 256;
/// Upper bound on retained finished worker handles awaiting shutdown inspection.
const MAX_FINISHED_TASKS: usize = 256;

pub(crate) type PendingInteractions = Arc<Mutex<PendingInteractionState>>;
pub(crate) type PendingInteractionRouter = Arc<RwLock<PendingInteractions>>;
pub(crate) type AbortResponses = Vec<(
    Option<String>,
    oneshot::Sender<Result<Option<RpcOutputRecord>, String>>,
)>;

#[derive(Default)]
pub(crate) struct PendingInteractionState {
    pub(crate) closed: bool,
    pub(crate) requests: HashMap<u64, PendingInteraction>,
}

pub(crate) struct PendingInteraction {
    pub(crate) request: InteractionRequest,
    pub(crate) record: InteractionRequestMessage,
}

fn ordered_pending_interaction_records(
    pending: &PendingInteractionState,
) -> Vec<InteractionRequestMessage> {
    let mut requests = pending
        .requests
        .values()
        .filter(|pending| pending.request.is_pending())
        .map(|pending| pending.record.clone())
        .collect::<Vec<_>>();
    requests.sort_by_key(|request| request.id);
    requests
}

#[derive(Default)]
pub(crate) struct HostCoordinator {
    owner: Mutex<Option<Uuid>>,
    available: Arc<AtomicBool>,
}

impl HostCoordinator {
    pub(crate) fn attach(self: &Arc<Self>) -> HostCoordinationTicket {
        let id = Uuid::new_v4();
        let mut owner = mutex_lock(&self.owner);
        *owner = Some(id);
        self.available.store(true, Ordering::Release);
        HostCoordinationTicket {
            coordinator: Arc::clone(self),
            id,
        }
    }
}

#[derive(Clone)]
pub(crate) struct HostCoordinationTicket {
    coordinator: Arc<HostCoordinator>,
    id: Uuid,
}

impl HostCoordinationTicket {
    pub(crate) fn is_active(&self) -> bool {
        self.while_active(|| ()).is_some()
    }

    pub(crate) fn while_active<T>(&self, action: impl FnOnce() -> T) -> Option<T> {
        let owner = mutex_lock(&self.coordinator.owner);
        (*owner == Some(self.id)).then(action)
    }

    pub(crate) fn release(&self) {
        let mut owner = mutex_lock(&self.coordinator.owner);
        if *owner == Some(self.id) {
            *owner = None;
            self.coordinator.available.store(false, Ordering::Release);
        }
    }
}

pub(crate) struct SessionWorker {
    commands: mpsc::Sender<WorkerRequest>,
    events: SessionEventHub,
    pending: PendingInteractionRouter,
    rpc_requests: RpcRequestLedger,
    host_coordination: Arc<HostCoordinator>,
    queue: AgentQueueHandle,
    session_reader: SessionReadHandle,
    bash_control: BashControlHandle,
    computer_use: ComputerUseControl,
    team: vanora_core::TeamMembership,
    multi_user: Arc<vanora_core::MultiUserContext>,
    redactor: Arc<vanora_core::SecretRedactor>,
    participants: Arc<crate::participants::SessionParticipants>,
    subagent_runs: watch::Receiver<Vec<vanora_core::BackgroundSubagentSnapshot>>,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
    idle_since: Option<Instant>,
}

impl SessionWorker {
    fn request_shutdown(&self) {
        self.shutdown.send_replace(true);
        self.queue.clear_queue();
        self.queue.abort();
        self.bash_control.abort_bash();
        self.computer_use.stop();
    }
}

pub(crate) struct SessionWorkerRetirement {
    session_id: SessionId,
    sessions: Weak<RwLock<HashMap<SessionId, SessionWorker>>>,
    attach_gate: Arc<AsyncMutex<()>>,
}

impl SessionWorkerRetirement {
    pub(crate) fn begin(
        &self,
        commands: &mut mpsc::Receiver<WorkerRequest>,
        can_restore: bool,
    ) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let attach = self.attach_gate.try_lock().ok()?;
        let sessions = self.sessions.upgrade()?;
        let mut sessions = write_lock(&sessions);
        let worker = sessions.get_mut(&self.session_id)?;
        // get() takes this same lock before handing out a sender. A detached
        // event subscriber also counts as a client even after its handle drops.
        if !can_restore
            || *worker.shutdown.borrow()
            || worker.commands.strong_count() != 1
            || !commands.is_empty()
            || worker.events.events.receiver_count() != 0
        {
            worker.idle_since = None;
            return None;
        }

        let now = Instant::now();
        if now.duration_since(*worker.idle_since.get_or_insert(now)) < SESSION_WORKER_IDLE_TIMEOUT {
            return None;
        }
        commands.close();
        Some(attach)
    }

    pub(crate) fn finish(&self) {
        if let Some(sessions) = self.sessions.upgrade() {
            write_lock(&sessions).remove(&self.session_id);
        }
    }
}

#[derive(Clone)]
pub(crate) struct SessionEventHub {
    pub(crate) events: broadcast::Sender<PublishedSessionEvent>,
    pub(crate) journal: Arc<Mutex<EventJournal>>,
    pub(crate) persistence: Option<SessionRuntimeStore>,
    pub(crate) participants: Arc<Mutex<Vec<vanora_protocol::SessionParticipant>>>,
}

/// One session event with an optional replay cursor.
#[derive(Clone)]
pub(crate) struct PublishedSessionEvent {
    /// Session-local cursor for replayable agent events. Interaction records
    /// use `None` because their active state is replayed from the pending set.
    pub(crate) cursor: Option<u64>,
    pub(crate) replayed: bool,
    /// The protocol record delivered to the subscriber.
    pub(crate) record: PublishedRecord,
}

/// The record of a [`PublishedSessionEvent`].
#[derive(Clone)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum PublishedRecord {
    /// A runtime event shared by the journal, the active run, and every
    /// subscriber without being copied.
    Event(Arc<SharedEvent>),
    /// Interaction records, cursor controls, and replacement events.
    Record(RpcOutputRecord),
}

impl PublishedRecord {
    /// The event payload, when this record is a runtime event.
    pub(crate) fn event(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Event(event) => Some(event.value()),
            Self::Record(RpcOutputRecord::Event(event)) => Some(event),
            Self::Record(_) => None,
        }
    }

    pub(crate) fn into_output(self) -> RpcOutputRecord {
        match self {
            Self::Event(event) => RpcOutputRecord::Event(match Arc::try_unwrap(event) {
                Ok(event) => event.value,
                Err(shared) => shared.value.clone(),
            }),
            Self::Record(record) => record,
        }
    }
}

/// A runtime event serialized once, when it is published.
///
/// The journal needs the encoded size anyway, and every WebSocket subscriber
/// needs the encoding: keeping it lets each socket write only its own envelope
/// fields around the stored JSON instead of reserializing the event.
pub(crate) struct SharedEvent {
    value: serde_json::Value,
    json: String,
}

impl SharedEvent {
    pub(crate) fn new(value: serde_json::Value) -> serde_json::Result<Self> {
        let json = serde_json::to_string(&value)?;
        Ok(Self { value, json })
    }

    pub(crate) fn value(&self) -> &serde_json::Value {
        &self.value
    }

    /// The compact JSON encoding of [`SharedEvent::value`].
    pub(crate) fn json(&self) -> &str {
        &self.json
    }
}

#[derive(Default)]
pub(crate) struct EventJournal {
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
    model_speed: ModelSpeed,
    permission_preset: Option<vanora_protocol::PermissionPreset>,
    permission: Option<vanora_protocol::PermissionSettings>,
}

pub(crate) enum ActivityUpdate<'a> {
    Unchanged,
    PromptEvent(&'a AgentEvent),
    PromptSettled(SessionRunSummary),
    BashStarted(SessionActiveBash),
    BashOutput(&'a str),
    BashSettled(SessionBashSummary),
    Compaction(CompactionUpdate),
    QueueChanged(usize, usize),
}

pub(crate) struct SessionActivitySnapshot {
    pub(crate) cursor: u64,
    pub(crate) model_speed: ModelSpeed,
    pub(crate) permission_preset: Option<vanora_protocol::PermissionPreset>,
    pub(crate) permission: Option<vanora_protocol::PermissionSettings>,
    pub(crate) active_run: Option<SessionActiveRun>,
    pub(crate) last_run: Option<SessionRunSummary>,
    pub(crate) active_bash: Option<SessionActiveBash>,
    pub(crate) last_bash: Option<SessionBashSummary>,
    pub(crate) active_compaction: Option<SessionActiveCompaction>,
    pub(crate) last_compaction: Option<SessionCompactionSummary>,
}

struct JournaledEvent {
    cursor: u64,
    bytes: usize,
    event: Arc<SharedEvent>,
}

pub(crate) struct EventJournalSnapshot {
    receiver: broadcast::Receiver<PublishedSessionEvent>,
    events: VecDeque<PublishedSessionEvent>,
    cursor: u64,
    gap: bool,
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum WorkerRequest {
    Rpc(WorkerRpcRequest),
    Snapshot {
        recent_limit: Option<NonZeroUsize>,
        reply: oneshot::Sender<Result<SessionSnapshotResponse>>,
    },
}

/// Verified caller identity attached to one RPC request entering a worker.
#[derive(Clone, Debug)]
pub(crate) struct WorkerRequestAuth {
    pub(crate) author: Option<vanora_protocol::MessageAuthor>,
    pub(crate) is_owner: bool,
}

impl Default for WorkerRequestAuth {
    fn default() -> Self {
        Self {
            author: None,
            is_owner: true,
        }
    }
}

pub(crate) struct WorkerRpcRequest {
    pub(crate) record: RpcInputRecord,
    pub(crate) response: oneshot::Sender<WorkerReply>,
    pub(crate) host_coordination: Option<HostCoordinationTicket>,
    pub(crate) desktop_connection: Option<CancellationToken>,
    pub(crate) auth: WorkerRequestAuth,
}

impl WorkerRequest {
    /// Handle a snapshot in the worker's command order, or return the RPC
    /// for the current operation to dispatch.
    pub(crate) fn handle_snapshot(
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

pub(crate) type WorkerReply = Result<Option<RpcOutputRecord>, String>;

pub(crate) fn enqueue_worker_request(
    permit: mpsc::Permit<'_, WorkerRequest>,
    record: RpcInputRecord,
    host_coordination: Option<HostCoordinationTicket>,
    desktop_connection: Option<CancellationToken>,
    auth: WorkerRequestAuth,
) -> oneshot::Receiver<WorkerReply> {
    let (response, reply) = oneshot::channel();
    permit.send(WorkerRequest::Rpc(WorkerRpcRequest {
        record,
        response,
        host_coordination,
        desktop_connection,
        auth,
    }));
    reply
}

/// [`enqueue_worker_request`] for capacity reserved by a task that outlives
/// the borrow of the worker's sender.
pub(crate) fn enqueue_owned_worker_request(
    permit: mpsc::OwnedPermit<WorkerRequest>,
    record: RpcInputRecord,
    host_coordination: Option<HostCoordinationTicket>,
    desktop_connection: Option<CancellationToken>,
    auth: WorkerRequestAuth,
) -> oneshot::Receiver<WorkerReply> {
    let (response, reply) = oneshot::channel();
    permit.send(WorkerRequest::Rpc(WorkerRpcRequest {
        record,
        response,
        host_coordination,
        desktop_connection,
        auth,
    }));
    reply
}

pub(crate) async fn receive_worker_reply(reply: oneshot::Receiver<WorkerReply>) -> WorkerReply {
    reply
        .await
        .unwrap_or_else(|_| Err("session worker dropped a request response".to_owned()))
}

/// Registry of independent per-session workers.
///
/// The supervisor does not construct sessions or decide who may access them.
/// The application supplies an identified [`AgentSession`], and its authenticated
/// transport must authorize a principal before forwarding any request.
#[derive(Clone, Default)]
pub struct SessionSupervisor {
    pub(crate) sessions: Arc<RwLock<HashMap<SessionId, SessionWorker>>>,
    operation_gates: Arc<Mutex<HashMap<SessionId, Arc<Semaphore>>>>,
    attach_gates: Arc<Mutex<HashMap<SessionId, Arc<AsyncMutex<()>>>>>,
    finished_tasks: Arc<Mutex<VecDeque<tokio::task::JoinHandle<()>>>>,
    finished_task_error: Arc<Mutex<Option<tokio::task::JoinError>>>,
    shutting_down: Arc<AtomicBool>,
    rpc_request_store: Option<RpcRequestStoreFactory>,
    model_scope_defaults: Option<Arc<vanora_core::ScopedModelDefaults>>,
}

impl SessionSupervisor {
    fn with_rpc_request_store(database_path: PathBuf, user_settings: PathBuf) -> Self {
        Self {
            rpc_request_store: Some(RpcRequestStoreFactory::new(database_path)),
            model_scope_defaults: Some(Arc::new(vanora_core::ScopedModelDefaults::new(
                user_settings,
            ))),
            ..Self::default()
        }
    }

    pub(crate) fn ensure_rpc_request_store(&self) -> Result<()> {
        if let Some(factory) = &self.rpc_request_store {
            factory.open()?;
        }
        Ok(())
    }

    fn operation_gate(&self, session_id: SessionId) -> Arc<Semaphore> {
        let mut operation_gates = mutex_lock(&self.operation_gates);
        if operation_gates.len() >= SESSION_GATE_PRUNE_THRESHOLD {
            operation_gates.retain(|id, gate| *id == session_id || Arc::strong_count(gate) > 1);
        }
        Arc::clone(
            operation_gates
                .entry(session_id)
                .or_insert_with(|| Arc::new(Semaphore::new(1))),
        )
    }

    /// Serialize opening a persisted session so concurrent clients cannot
    /// construct competing workers for it. This is separate from the
    /// operation gate, which a running worker may hold for a whole turn.
    pub(crate) fn attach_gate(&self, session_id: SessionId) -> Arc<AsyncMutex<()>> {
        let mut attach_gates = mutex_lock(&self.attach_gates);
        if attach_gates.len() >= SESSION_GATE_PRUNE_THRESHOLD {
            attach_gates.retain(|id, gate| *id == session_id || Arc::strong_count(gate) > 1);
        }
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
            self.record_finished_task(worker.task);
        }
    }

    fn record_finished_task(&self, mut task: tokio::task::JoinHandle<()>) {
        // Poll the already-finished handle right away so clean exits free their
        // JoinHandle immediately while the first worker panic is still retained
        // for shutdown to report.
        match (&mut task).now_or_never() {
            Some(Ok(())) => return,
            Some(Err(error)) => {
                eprintln!("vanora: retired session worker exited with error: {error}");
                mutex_lock(&self.finished_task_error).get_or_insert(error);
                return;
            }
            None => {}
        }
        let mut finished_tasks = mutex_lock(&self.finished_tasks);
        finished_tasks.push_back(task);
        while finished_tasks.len() > MAX_FINISHED_TASKS {
            if let Some(mut oldest) = finished_tasks.pop_front()
                && let Some(Err(error)) = (&mut oldest).now_or_never()
            {
                eprintln!("vanora: retired session worker exited with error: {error}");
                mutex_lock(&self.finished_task_error).get_or_insert(error);
            }
        }
    }

    /// Register an identified session and start its dedicated worker task.
    pub fn register(&self, agent: AgentSession) -> Result<SessionHandle> {
        self.register_worker(agent, false)
    }

    fn register_worker(&self, agent: AgentSession, reclaim_idle: bool) -> Result<SessionHandle> {
        let session_id = agent
            .session_id()
            .context("server sessions need a session ID")?;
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
            .context("server sessions need a read handle")?;
        let operation_gate = self.operation_gate(session_id);
        let runtime = tokio::runtime::Handle::try_current()
            .context("session workers must be registered inside a Tokio runtime")?;
        let retirement = reclaim_idle.then(|| SessionWorkerRetirement {
            session_id,
            sessions: Arc::downgrade(&self.sessions),
            attach_gate: self.attach_gate(session_id),
        });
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
        let initial_model_speed = crate::session_worker::agent_model_speed(&agent);
        let initial_permission_preset =
            crate::session_worker::rpc_permission_preset(agent.permission_preset());
        let initial_permission =
            crate::session_worker::rpc_permission_settings(agent.permission_axes());
        let event_tx = SessionEventHub::new(
            persistence,
            initial_model_speed,
            Some(initial_permission_preset),
            Some(initial_permission),
        )?;
        let (shutdown, shutdown_receiver) = watch::channel(false);
        let subagent_runs = agent.subscribe_subagent_runs();
        let computer_use = agent.computer_use_control();
        let team = agent.team_membership();
        let multi_user = agent.multi_user_context();
        let redactor = agent.secret_redactor();
        let participants = Arc::new(crate::participants::SessionParticipants::new(
            Arc::clone(&multi_user),
            event_tx.clone(),
        ));
        let host_coordination = Arc::new(HostCoordinator::default());
        let handle = SessionHandle {
            session_id,
            commands: command_tx.clone(),
            events: event_tx.clone(),
            pending: Arc::clone(&pending),
            rpc_requests: rpc_requests.clone(),
            host_coordination: Arc::clone(&host_coordination),
            queue: queue.clone(),
            session_reader: session_reader.clone(),
            subagent_runs: subagent_runs.clone(),
            computer_use: computer_use.clone(),
            team: team.clone(),
            multi_user: Arc::clone(&multi_user),
            redactor: Arc::clone(&redactor),
            participants: Arc::clone(&participants),
            shutdown: shutdown_receiver.clone(),
        };
        let bash_control = agent.bash_control_handle();
        let task = runtime.spawn(run_worker(
            agent,
            command_rx,
            event_tx,
            pending.clone(),
            shutdown_receiver,
            crate::session_worker::SessionWorkerOptions {
                operation_gate,
                retirement,
                model_scope_defaults: self.model_scope_defaults.clone(),
                host_coordination: Arc::clone(&host_coordination.available),
            },
        ));
        sessions.insert(
            session_id,
            SessionWorker {
                commands: command_tx,
                events: handle.events.clone(),
                pending,
                rpc_requests,
                host_coordination,
                queue,
                session_reader,
                bash_control,
                computer_use,
                team,
                multi_user,
                redactor,
                participants,
                subagent_runs,
                shutdown,
                task,
                idle_since: None,
            },
        );
        Ok(handle)
    }

    /// Attach to a session already managed by this server process.
    pub fn get(&self, session_id: SessionId) -> Option<SessionHandle> {
        let mut sessions = write_lock(&self.sessions);
        self.retire_finished_worker(&mut sessions, session_id);
        let worker = sessions.get_mut(&session_id)?;
        if worker.commands.is_closed() {
            return None;
        }
        worker.idle_since = None;
        Some(SessionHandle {
            session_id,
            commands: worker.commands.clone(),
            events: worker.events.clone(),
            pending: Arc::clone(&worker.pending),
            rpc_requests: worker.rpc_requests.clone(),
            host_coordination: Arc::clone(&worker.host_coordination),
            queue: worker.queue.clone(),
            session_reader: worker.session_reader.clone(),
            subagent_runs: worker.subagent_runs.clone(),
            computer_use: worker.computer_use.clone(),
            team: worker.team.clone(),
            multi_user: Arc::clone(&worker.multi_user),
            redactor: Arc::clone(&worker.redactor),
            participants: Arc::clone(&worker.participants),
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
        Self::shutdown_session_worker(session_id, worker).await;
    }

    async fn stop_closed_session(
        &self,
        session_id: SessionId,
    ) -> std::result::Result<bool, SessionAccessError> {
        let worker = {
            let mut sessions = write_lock(&self.sessions);
            self.retire_finished_worker(&mut sessions, session_id);
            if sessions.get(&session_id).is_some_and(|worker| {
                worker.commands.strong_count() != 1
                    || worker.commands.capacity() < worker.commands.max_capacity()
                    || worker.events.events.receiver_count() != 0
                    || worker.subagent_runs.borrow().iter().any(|run| {
                        matches!(
                            run.status,
                            vanora_core::BackgroundSubagentStatus::Running
                                | vanora_core::BackgroundSubagentStatus::Cancelling
                        )
                    })
                    || session_is_busy(
                        worker.queue.status(),
                        worker.events.is_bash_running(),
                        worker.events.is_compacting(),
                    )
            }) {
                return Err(SessionAccessError::InUse(session_id));
            }
            sessions.remove(&session_id)
        };
        let had_worker = worker.is_some();
        Self::shutdown_session_worker(session_id, worker).await;
        Ok(had_worker)
    }

    async fn shutdown_session_worker(session_id: SessionId, worker: Option<SessionWorker>) {
        let Some(mut worker) = worker else {
            return;
        };
        worker.request_shutdown();
        match tokio::time::timeout(SESSION_WORKER_SHUTDOWN_GRACE, &mut worker.task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("vanora: join closed session {session_id}: {error}"),
            Err(_) => {
                worker.task.abort();
                let _ = worker.task.await;
                eprintln!("vanora: closed session {session_id} exceeded its shutdown deadline");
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
        let mut join_error = mutex_lock(&self.finished_task_error).take();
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
    pub(crate) fn new(
        persistence: Option<SessionRuntimeStore>,
        initial_model_speed: ModelSpeed,
        initial_permission_preset: Option<vanora_protocol::PermissionPreset>,
        initial_permission: Option<vanora_protocol::PermissionSettings>,
    ) -> Result<Self> {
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
                model_speed: initial_model_speed,
                permission_preset: initial_permission_preset,
                permission: initial_permission,
                ..EventJournal::default()
            })),
            persistence,
            participants: Arc::new(Mutex::new(Vec::new())),
        })
    }

    pub(crate) fn participants(&self) -> Vec<vanora_protocol::SessionParticipant> {
        mutex_lock(&self.participants).clone()
    }

    pub(crate) fn set_participants(&self, participants: Vec<vanora_protocol::SessionParticipant>) {
        *mutex_lock(&self.participants) = participants;
    }

    pub(crate) fn publish(&self, record: RpcOutputRecord) -> Result<()> {
        self.publish_with_activity(record, ActivityUpdate::Unchanged)
    }

    /// Broadcast an ephemeral live event (such as presence roster changes)
    /// without advancing the replayable cursor or storing stale snapshots in
    /// the reconnect journal.
    pub(crate) fn publish_ephemeral(&self, event: serde_json::Value) {
        let _ = self.events.send(PublishedSessionEvent {
            cursor: None,
            replayed: false,
            record: PublishedRecord::Record(RpcOutputRecord::Event(event)),
        });
    }

    pub(crate) fn publish_with_activity(
        &self,
        record: RpcOutputRecord,
        update: ActivityUpdate<'_>,
    ) -> Result<()> {
        let event = match record {
            RpcOutputRecord::Event(event) => event,
            record => {
                let _ = self.events.send(PublishedSessionEvent {
                    cursor: None,
                    replayed: false,
                    record: PublishedRecord::Record(record),
                });
                return Ok(());
            }
        };
        // The encoding measures the event for the reconnect limits and is then
        // shared with every subscriber, so each event is serialized once.
        let event = Arc::new(SharedEvent::new(event).context("serialize server event")?);
        let record_size = event.json().len();
        {
            let mut journal = mutex_lock(&self.journal);
            journal.cursor = journal
                .cursor
                .checked_add(1)
                .context("server event cursor exhausted")?;
            let cursor = journal.cursor;
            if event
                .value()
                .get("type")
                .and_then(serde_json::Value::as_str)
                == Some("session_model_changed")
            {
                journal.model_speed = ModelSpeed::from_fast(
                    event.value()["model"]["modelSpeed"].as_str() == Some("fast"),
                );
            }
            match update {
                ActivityUpdate::Unchanged => {}
                ActivityUpdate::PromptEvent(runtime_event) => {
                    if let Some(run) = journal.active_run.as_mut() {
                        run.observe(runtime_event, &event, record_size);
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
            if record_size <= EVENT_JOURNAL_MAX_RECORD_BYTES {
                while journal.events.len() >= EVENT_JOURNAL_CAPACITY
                    || journal.bytes + record_size > EVENT_JOURNAL_MAX_BYTES
                {
                    let Some(expired) = journal.events.pop_front() else {
                        break;
                    };
                    journal.bytes = journal.bytes.saturating_sub(expired.bytes);
                }
                journal.bytes += record_size;
                journal.events.push_back(JournaledEvent {
                    cursor,
                    bytes: record_size,
                    event: Arc::clone(&event),
                });
            }
            let published_record = if record_size <= EVENT_JOURNAL_MAX_RECORD_BYTES {
                PublishedRecord::Event(event)
            } else {
                PublishedRecord::Record(RpcOutputRecord::Event(
                    json!({ "type": "server_resync_required" }),
                ))
            };
            // Sending while the journal is locked keeps journal order and
            // broadcast order identical for subscribers that replay.
            let _ = self.events.send(PublishedSessionEvent {
                cursor: Some(cursor),
                replayed: false,
                record: published_record,
            });
        }
        Ok(())
    }

    /// Record a new run. The durable marker is written on the RPC store
    /// thread, so the fsync stalls neither the async workers nor, while slow
    /// blocking work holds Tokio's blocking pool, this session's controls.
    pub(crate) async fn begin_run(&self, run_id: &str, prompt_id: Option<&str>) -> Result<()> {
        if let Some(persistence) = self.persistence.clone() {
            let persisted_run_id = run_id.to_owned();
            crate::store_thread::run(move || {
                persistence
                    .store
                    .begin_session_run(persistence.session_id, &persisted_run_id)
            })
            .await
            .context("run start persistence")??;
        }
        mutex_lock(&self.journal).active_run = Some(ActiveRun::new(run_id, prompt_id));
        Ok(())
    }

    pub(crate) async fn settle_run(
        &self,
        summary: SessionRunSummary,
        prompt_id: Option<String>,
        success: bool,
        error: Option<String>,
        automatic: bool,
    ) -> Result<()> {
        let persisted = match self.persistence.clone() {
            Some(persistence) => {
                let (run_id, outcome) = (summary.run_id.clone(), summary.outcome);
                crate::store_thread::run(move || {
                    persistence
                        .store
                        .complete_session_run(persistence.session_id, &run_id, outcome)
                })
                .await
                .context("run outcome persistence")
                .and_then(|completed| completed)
            }
            None => Ok(()),
        };
        if let Err(error) = persisted {
            // The live worker still knows its outcome. A later recovery
            // sees the unfinished marker if this write did not commit.
            eprintln!(
                "vanora: save outcome of prompt run {}: {error:#}",
                summary.run_id
            );
        }
        let mut event = json!({
            "type": "session_settled",
            "promptId": prompt_id,
            "runId": summary.run_id,
            "outcome": summary.outcome,
            "success": success,
            "error": error,
        });
        if automatic {
            event["automatic"] = json!(true);
        }
        if summary.silent {
            event["silent"] = json!(true);
        }
        self.publish_with_activity(
            RpcOutputRecord::Event(event),
            ActivityUpdate::PromptSettled(summary),
        )
    }

    pub(crate) fn begin_bash(&self, active: SessionActiveBash) -> Result<()> {
        let mut event = serde_json::to_value(&active).context("serialize Bash start")?;
        event["type"] = json!("bash_execution_start");
        self.publish_with_activity(
            RpcOutputRecord::Event(event),
            ActivityUpdate::BashStarted(active),
        )
    }

    pub(crate) fn settle_bash(&self, summary: SessionBashSummary) -> Result<()> {
        let mut event = serde_json::to_value(&summary).context("serialize Bash summary")?;
        event["type"] = json!("bash_execution_end");
        self.publish_with_activity(
            RpcOutputRecord::Event(event),
            ActivityUpdate::BashSettled(summary),
        )
    }

    pub(crate) fn is_bash_running(&self) -> bool {
        mutex_lock(&self.journal).active_bash.is_some()
    }

    pub(crate) fn is_compacting(&self) -> bool {
        mutex_lock(&self.journal).active_compaction.is_some()
    }

    pub(crate) fn publish_setting(&self, change: SessionSettingChange) {
        self.publish_state_change(
            SessionStateChange::Settings { change },
            ActivityUpdate::Unchanged,
        );
    }

    pub(crate) fn publish_image_auto_resize(&self, enabled: bool) {
        self.publish_state_change(
            SessionStateChange::ImageAutoResize { enabled },
            ActivityUpdate::Unchanged,
        );
    }

    pub(crate) fn publish_queue_state(&self, queue: AgentQueueStatus) {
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

    pub(crate) fn model_speed(&self) -> ModelSpeed {
        mutex_lock(&self.journal).model_speed
    }

    pub(crate) fn set_model_speed(&self, model_speed: ModelSpeed) {
        mutex_lock(&self.journal).model_speed = model_speed;
    }

    pub(crate) fn set_permissions(
        &self,
        preset: vanora_protocol::PermissionPreset,
        permission: vanora_protocol::PermissionSettings,
    ) {
        let mut journal = mutex_lock(&self.journal);
        journal.permission_preset = Some(preset);
        journal.permission = Some(permission);
    }

    pub(crate) fn permissions(
        &self,
    ) -> (
        Option<vanora_protocol::PermissionPreset>,
        Option<vanora_protocol::PermissionSettings>,
    ) {
        let journal = mutex_lock(&self.journal);
        (journal.permission_preset, journal.permission)
    }

    pub(crate) fn is_read_only(&self) -> bool {
        let journal = mutex_lock(&self.journal);
        journal.permission_preset == Some(vanora_protocol::PermissionPreset::ReadOnly)
            || journal
                .permission
                .is_some_and(|p| p.sandbox_mode == vanora_protocol::SandboxMode::ReadOnly)
    }

    pub(crate) fn snapshot_activity(&self) -> SessionActivitySnapshot {
        let journal = mutex_lock(&self.journal);
        SessionActivitySnapshot {
            cursor: journal.cursor,
            model_speed: journal.model_speed,
            permission_preset: journal.permission_preset,
            permission: journal.permission,
            active_run: journal.active_run.as_ref().map(ActiveRun::snapshot),
            last_run: journal.last_run.clone(),
            active_bash: journal.active_bash.clone(),
            last_bash: journal.last_bash.clone(),
            active_compaction: journal.active_compaction.clone(),
            last_compaction: journal.last_compaction.clone(),
        }
    }

    pub(crate) fn snapshot(&self, after: Option<u64>) -> EventJournalSnapshot {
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
                    record: PublishedRecord::Event(Arc::clone(&event.event)),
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
        record: PublishedRecord::Record(RpcOutputRecord::Event(json!({ "type": event_type }))),
    }
}

/// Workers are opened lazily when a client attaches. Every worker resumes the
/// selected branch from the same project store; newly created sessions inherit
/// the server's startup provider and tool configuration.
#[derive(Clone)]
pub struct SessionManager {
    pub(crate) supervisor: SessionSupervisor,
    pub(crate) store: SessionStore,
    config: Arc<RunConfig>,
    refresh_provider_auth: bool,
    prompt_templates: Arc<PromptTemplates>,
    skills: Arc<SkillCatalog>,
    plugins: Arc<vanora_core::plugins::PluginManager>,
    session_defaults: SessionDefaults,
    settings: Arc<VanoraSettings>,
    workspace_resource_options: WorkspaceResourceOptions,
    workspace_gate: Arc<AsyncMutex<()>>,
}

fn user_data_directory() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".vanora")
}

fn host_task_sandbox_ceiling(mode: SandboxMode) -> SandboxMode {
    // The Windows broker can reuse a parent's writable grant, and macOS does
    // not confine workspace-write shell commands. Do not widen this approval.
    if cfg!(any(windows, target_os = "macos")) || mode == SandboxMode::ReadOnly {
        SandboxMode::ReadOnly
    } else {
        SandboxMode::WorkspaceWrite
    }
}

fn configure_task_agent(
    agent: &mut AgentSession,
    task: &HostTaskRecord,
    identity: Option<DirectoryIdentity>,
) -> Result<()> {
    if task.request.execution.is_some() {
        revalidate_task_directory(task, identity)?;
        let reader = agent
            .session_read_handle()
            .context("missing task session reader")?;
        ensure!(
            resolve_workspace(reader.working_directory())? == Path::new(&task.checkout),
            "the Host task directory changed while the session was opening"
        );
        let axes = agent.permission_axes();
        let sandbox_mode = host_task_sandbox_ceiling(axes.sandbox_mode);
        if sandbox_mode != axes.sandbox_mode {
            agent.set_permission_axes(vanora_core::permissions::PermissionAxes {
                sandbox_mode,
                ..axes
            })?;
        }
        if !agent.sandbox_active() {
            // The ordinary Core may intentionally fall back to a local
            // executor with the sandbox disabled. Do not do this for a task.
            agent.set_tool_command_executor(Arc::new(HostTaskShellUnavailable));
        }
    }
    agent.configure_host_task_tools();
    Ok(())
}

struct HostTaskShellUnavailable;

impl ToolCommandExecutor for HostTaskShellUnavailable {
    fn sandbox_refusal(&self) -> Option<&str> {
        Some("Host task shell commands require a working sandbox; refusing unconfined commands.")
    }

    fn awaits_sandbox(&self) -> bool {
        // Shell availability can recover without ever adopting a local executor.
        !cfg!(target_os = "macos")
    }

    fn execute(&self, _request: ToolCommandRequest) -> ToolCommandFuture<'_, ToolCommandOutput> {
        Box::pin(async move { bail!("{}", self.sandbox_refusal().unwrap_or_default()) })
    }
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
        mut config: RunConfig,
        prompt_templates: Arc<PromptTemplates>,
        skills: Arc<SkillCatalog>,
    ) -> Self {
        if let Ok(workspace) = resolve_workspace(&config.tool_dir) {
            config.tool_dir = workspace;
        }
        let user_config_dir = config
            .agent_user_dir
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(user_data_directory);
        let settings = Arc::new(if config.workspace_trusted {
            VanoraSettings::load(&config.tool_dir, &user_config_dir)
        } else {
            VanoraSettings::load_user(&user_config_dir)
        });
        Self {
            supervisor: SessionSupervisor::with_rpc_request_store(
                database_directory.join("rpc-requests.sqlite"),
                user_config_dir.join("settings.json"),
            ),
            store,
            config: Arc::new(config),
            refresh_provider_auth: false,
            prompt_templates,
            skills,
            plugins: vanora_core::plugins::global_plugins()
                .unwrap_or_else(|| Arc::new(vanora_core::plugins::PluginManager::empty())),
            session_defaults: SessionDefaults::default(),
            settings,
            workspace_resource_options: WorkspaceResourceOptions::new(user_config_dir),
            workspace_gate: Arc::new(AsyncMutex::new(())),
        }
    }

    /// Set the initial runtime options captured when this server creates a session.
    pub fn with_session_defaults(mut self, defaults: SessionDefaults) -> Self {
        self.session_defaults = defaults;
        self
    }

    /// Resolve provider credentials again when starting workers from host configuration.
    pub fn with_live_provider_auth(mut self) -> Self {
        self.refresh_provider_auth = true;
        self
    }

    /// Configure resource discovery for scoped workspaces and session reloads.
    pub fn with_workspace_resource_options(mut self, options: WorkspaceResourceOptions) -> Self {
        self.workspace_resource_options = options;
        self
    }

    /// Attach an explicit plugin manager to this server instance.
    pub fn with_plugins(mut self, plugins: Arc<vanora_core::plugins::PluginManager>) -> Self {
        self.plugins = plugins;
        self
    }

    /// Return the server's plugin manager.
    pub fn plugins(&self) -> &Arc<vanora_core::plugins::PluginManager> {
        &self.plugins
    }

    pub(crate) async fn reload_plugins(&self) -> Vec<vanora_core::plugins::PluginError> {
        let Some(cli_plugins) = &self.workspace_resource_options.cli_plugins else {
            return Vec::new();
        };
        let workspace = self.default_workspace().to_path_buf();
        let user_config_dir = self.workspace_resource_options.user_config_dir.clone();
        let default_trusted = self.config.workspace_trusted;
        let trust_store = self.workspace_trust_store();
        let (workspace_trusted, settings) = tokio::task::spawn_blocking(move || {
            let trusted = trust_store
                .status(&workspace)
                .ok()
                .and_then(|status| status.trusted)
                .unwrap_or(default_trusted);
            let settings = if trusted {
                VanoraSettings::read_for_workspace(&workspace, &user_config_dir)
            } else {
                VanoraSettings::read_for_user(&user_config_dir)
            };
            (trusted, settings)
        })
        .await
        .unwrap_or_else(|_| (default_trusted, (*self.settings).clone()));

        let load_config = vanora_core::plugins::PluginLoadConfig {
            workspace: self.default_workspace(),
            user_config_dir: &self.workspace_resource_options.user_config_dir,
            settings: &settings,
            cli_plugins,
            workspace_trusted,
            trust_project: false,
        };
        self.plugins.reload_from_config(&load_config).await
    }

    pub(crate) fn plugin_trust_settings_path(&self) -> PathBuf {
        self.workspace_resource_options
            .user_config_dir
            .join("settings.json")
    }

    pub(crate) fn default_workspace(&self) -> &Path {
        &self.config.tool_dir
    }

    pub(crate) fn workspace_trust_store(&self) -> WorkspaceTrustStore {
        WorkspaceTrustStore::new(self.workspace_resource_options.user_config_dir.clone())
    }

    pub(crate) async fn set_workspace_trust(
        &self,
        reviewed: &Path,
        trusted: bool,
    ) -> Result<Option<WorkspaceTrust>> {
        let sessions = self.clone();
        let reviewed = reviewed.to_owned();
        // Keep the update and worker retirement together when the HTTP requester disconnects.
        tokio::spawn(async move {
            let _change = sessions.workspace_gate.lock().await;
            let trust = sessions.workspace_trust_store();
            let changed = tokio::task::spawn_blocking(move || {
                let previous = trust.status(&reviewed)?;
                // A redirected path must receive a new review.
                if previous.workspace != reviewed {
                    return Ok::<_, anyhow::Error>(None);
                }
                let updated = trust.set(&reviewed, trusted)?;
                Ok(Some((previous, updated)))
            })
            .await
            .context("join workspace trust write")??;
            let Some((previous, updated)) = changed else {
                return Ok(None);
            };
            let previously_trusted = previous.trusted.unwrap_or_else(|| {
                sessions.config.workspace_trusted
                    && same_workspace(sessions.default_workspace(), &updated.workspace)
            });
            if previously_trusted && !trusted {
                for id in sessions.supervisor.session_ids() {
                    let gate = sessions.supervisor.attach_gate(id);
                    let _attach = gate.lock().await;
                    if sessions.supervisor.get(id).is_some_and(|session| {
                        same_workspace(
                            session.session_reader.working_directory(),
                            &updated.workspace,
                        )
                    }) {
                        sessions.supervisor.stop_session(id).await;
                    }
                }
            }
            Ok(Some(updated))
        })
        .await
        .context("join workspace trust update")?
    }

    async fn workspace_resources(
        &self,
        workspace: &Path,
    ) -> Result<Option<WorkspaceSessionResources>> {
        let decision = self
            .workspace_trust_store()
            .status(workspace)
            .map_err(|error| {
                if workspace.is_dir() {
                    error
                } else {
                    error.context(format!(
                        "tool directory does not exist: {}",
                        workspace.display()
                    ))
                }
            })?;
        if same_workspace(self.default_workspace(), workspace)
            && decision
                .trusted
                .is_none_or(|trusted| trusted == self.config.workspace_trusted)
        {
            // The startup workspace already has the CLI-selected resources.
            Ok(None)
        } else {
            self.workspace_resource_options
                .load_with_trust(workspace, decision.allows_project_resources())
                .await
                .map(Some)
        }
    }

    async fn scoped_workspace_resources(
        &self,
        snapshot: &vanora_core::SessionSnapshot,
    ) -> Result<Option<WorkspaceSessionResources>> {
        self.workspace_resources(snapshot.cwd().unwrap_or(self.default_workspace()))
            .await
    }

    fn base_run_config(&self) -> RunConfig {
        let mut config = self.config.as_ref().clone();
        if let Some(user_dir) = config.agent_user_dir.parent()
            && let Ok(Some(enabled)) =
                vanora_core::image_auto_resize_default_at(&user_dir.join("settings.json"))
        {
            config.auto_resize_images = enabled;
        }
        if let Some(defaults) = &self.supervisor.model_scope_defaults
            && let Some(models) = defaults.saved()
        {
            config.scoped_models = models;
        }
        config
    }

    async fn start_config(
        &self,
        mut config: RunConfig,
        resources: Option<&WorkspaceSessionResources>,
    ) -> Result<SessionStartConfig> {
        let settings = resources.map_or(self.settings.as_ref(), |resources| {
            resources.configure(&mut config);
            resources.settings.as_ref()
        });
        let mut signed_in = false;
        if self.refresh_provider_auth {
            if vanora_core::is_signed_out_model(config.provider.id(), &config.model) {
                if config.select_model_after_sign_in(settings).await? {
                    signed_in = true;
                    if config.thinking_selection == ThinkingSelection::Unspecified {
                        config.thinking_selection = settings
                            .default_thinking_selection_for_model(
                                config.provider.id(),
                                &config.model,
                            )
                            .unwrap_or(ThinkingSelection::Unspecified);
                    }
                }
            } else {
                config.refresh_provider_auth().await?;
            }
        }
        let defaults = if signed_in || resources.is_some() {
            settings.session_defaults_for_model(config.provider.id(), &config.model)
        } else {
            self.session_defaults
        };
        Ok(config.with_session_defaults(defaults))
    }

    pub(crate) fn register(&self, agent: AgentSession) -> Result<SessionHandle> {
        self.register_worker(agent, true, None)
    }

    fn register_worker(
        &self,
        mut agent: AgentSession,
        reclaim_idle: bool,
        resources: Option<WorkspaceSessionResources>,
    ) -> Result<SessionHandle> {
        if let Some(resources) = resources {
            resources.install(&mut agent);
        } else {
            agent.set_settings(Arc::clone(&self.settings));
            agent.set_prompt_templates(Arc::clone(&self.prompt_templates));
            agent.set_skill_catalog(Arc::clone(&self.skills));
        }
        agent.set_workspace_resource_options(self.workspace_resource_options.clone());
        self.supervisor.register_worker(agent, reclaim_idle)
    }

    /// Stop all in-process session workers before shutting down the server.
    pub async fn shutdown_workers(&self) -> Result<()> {
        self.supervisor.shutdown().await
    }

    /// Start a live session that saves its first conversation entry on demand.
    pub fn create_session(&self) -> Result<SessionHandle> {
        let config = self
            .base_run_config()
            .with_session_defaults(self.session_defaults);
        self.start_worker(SessionId::new(), None, config, None)
    }

    /// Acquire the global workspace gate before any per-session `attach_gate`
    /// to preserve the strict `workspace_gate` -> `attach_gate(id)` lock order.
    pub(crate) async fn lock_workspace_gate(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.workspace_gate.lock().await
    }

    /// Start a live session at a new or reserved ID, optionally recording its parent.
    pub(crate) async fn create_session_at(
        &self,
        session_id: SessionId,
        parent_session: Option<&str>,
    ) -> Result<SessionHandle> {
        self.create_workspace_session_with_parent(
            session_id,
            self.default_workspace(),
            parent_session,
        )
        .await
    }

    /// Start a live session at a new or reserved ID while the caller already
    /// holds [`Self::lock_workspace_gate`].
    pub(crate) async fn create_session_at_locked(
        &self,
        workspace_guard: &tokio::sync::MutexGuard<'_, ()>,
        session_id: SessionId,
        parent_session: Option<&str>,
    ) -> Result<SessionHandle> {
        self.create_workspace_session_with_parent_locked(
            workspace_guard,
            session_id,
            self.default_workspace(),
            parent_session,
        )
        .await
    }

    pub(crate) async fn create_workspace_session(
        &self,
        session_id: SessionId,
        workspace: &Path,
    ) -> Result<SessionHandle> {
        self.create_workspace_session_with_parent(session_id, workspace, None)
            .await
    }

    pub(crate) async fn create_workspace_session_with_parent(
        &self,
        session_id: SessionId,
        workspace: &Path,
        parent_session: Option<&str>,
    ) -> Result<SessionHandle> {
        let change = self.workspace_gate.lock().await;
        self.create_workspace_session_with_parent_locked(
            &change,
            session_id,
            workspace,
            parent_session,
        )
        .await
    }

    async fn create_workspace_session_with_parent_locked(
        &self,
        _workspace_guard: &tokio::sync::MutexGuard<'_, ()>,
        session_id: SessionId,
        workspace: &Path,
        parent_session: Option<&str>,
    ) -> Result<SessionHandle> {
        let resources = self.workspace_resources(workspace).await?;
        let config = self
            .start_config(self.workspace_run_config(workspace), resources.as_ref())
            .await?;
        self.start_worker(session_id, parent_session, config, resources)
    }

    fn workspace_run_config(&self, workspace: &Path) -> RunConfig {
        let mut config = self.base_run_config();
        if workspace != config.tool_dir {
            config.tool_dir = workspace.to_path_buf();
            config.agent_project_dir = workspace.join(".vanora/agents");
        }
        config
    }

    pub(crate) async fn create_task_session(
        &self,
        session_id: SessionId,
        task: &HostTaskRecord,
        identity: Option<DirectoryIdentity>,
    ) -> Result<SessionHandle> {
        let (config, resources) = self.host_task_config(task, identity).await?;
        self.supervisor.ensure_rpc_request_store()?;
        let mut agent =
            AgentSession::create_with_parent_and_id(config, self.store.clone(), None, session_id)?;
        configure_task_agent(&mut agent, task, identity)?;
        match (&task.request.execution, task.submitted_by.as_str()) {
            (None, OWNER_TASK_SUBMITTER) => {
                agent.configure_host_task_computer_use(Path::new(&task.workspace));
            }
            (Some(HostTaskExecution::Directory { path }), OWNER_TASK_SUBMITTER) => {
                agent.configure_in_place_host_task_computer_use(Path::new(path));
            }
            _ => agent.computer_use_control().disable_for_shared_session(),
        }
        self.register_worker(agent, false, Some(resources))
    }

    async fn host_task_config(
        &self,
        task: &HostTaskRecord,
        identity: Option<DirectoryIdentity>,
    ) -> Result<(SessionStartConfig, WorkspaceSessionResources)> {
        revalidate_task_directory(task, identity)?;
        let workspace = Path::new(
            task.working_directory
                .as_deref()
                .context("missing task directory")?,
        );
        let mut runtime = self.workspace_run_config(workspace);
        if task.request.execution.is_some() {
            for control_dir in [
                self.store.sessions_dir(),
                &self.workspace_resource_options.user_config_dir,
            ] {
                let control_dir =
                    resolve_workspace(control_dir).or_else(|_| std::path::absolute(control_dir))?;
                ensure_separate_directory(workspace, &control_dir)?;
            }
            let mode = runtime
                .sandbox_mode
                .or_else(|| {
                    runtime
                        .permission_preset
                        .map(|preset| preset.sandbox_mode())
                })
                .unwrap_or(match runtime.permission_mode {
                    PermissionMode::ReadOnly => SandboxMode::ReadOnly,
                    PermissionMode::Ask => SandboxMode::WorkspaceWrite,
                    PermissionMode::Allow => SandboxMode::DangerFullAccess,
                });
            runtime.sandbox_mode = Some(host_task_sandbox_ceiling(mode));
            // Subagents are not available in a Host task; do not discover their project files.
            runtime.agent_project_dir.clear();
        }
        let instruction = match &task.request.execution {
            Some(HostTaskExecution::Directory { .. }) => {
                "Work in the approved Host directory. Changes here are made in place. Check what commands that search parent directories resolve before using them, and keep project changes in the approved directory."
            }
            Some(HostTaskExecution::Temporary) => {
                "Use this task's initially empty Host directory. It is not a copy of another project. Keep task outputs in this directory and identify relevant files in your result."
            }
            None => {
                "Use the verified private checkout for this Host task. Tools that search parent directories can select another project. Check the directory they resolve before running project commands or relying on their results, and keep project changes in the private checkout."
            }
        };
        runtime.append_system_prompt.push(instruction.to_owned());
        let resources = self
            .workspace_resource_options
            .load_for_host_task(workspace, task.request.trust_workspace)
            .await?;
        let config = self
            .start_config(runtime, Some(&resources))
            .await?
            .with_host_task_checkout(Path::new(&task.checkout));
        // Resource and provider setup may wait; do not launch using a directory
        // that disappeared or was redirected while those operations ran.
        revalidate_task_directory(task, identity)?;
        Ok((config, resources))
    }

    pub(crate) async fn finish_task_session(&self, session_id: SessionId) {
        let gate = self.supervisor.attach_gate(session_id);
        let _attach = gate.lock().await;
        self.supervisor.stop_session(session_id).await;
    }

    pub(crate) async fn attach_task_session(
        &self,
        session_id: SessionId,
        task: &HostTaskRecord,
        identity: Option<DirectoryIdentity>,
    ) -> std::result::Result<SessionHandle, SessionAccessError> {
        let gate = self.supervisor.attach_gate(session_id);
        let _attach = gate.lock().await;
        if self
            .archived_at(session_id)
            .map_err(SessionAccessError::Failed)?
            .is_some()
        {
            return Err(SessionAccessError::Archived(session_id));
        }
        if let Some(session) = self.supervisor.get(session_id) {
            if task.status.is_terminal() {
                revalidate_task_directory(task, identity).map_err(SessionAccessError::Failed)?;
            }
            return Ok(session);
        }
        if !task.status.is_terminal() || task.working_directory.is_none() {
            return Err(SessionAccessError::NotFound(session_id));
        }
        let (config, resources) = self
            .host_task_config(task, identity)
            .await
            .map_err(SessionAccessError::Failed)?;
        let mut agent = AgentSession::resume_host_task(config, self.store.clone(), session_id)
            .map_err(SessionAccessError::Failed)?;
        configure_task_agent(&mut agent, task, identity).map_err(SessionAccessError::Failed)?;
        agent.computer_use_control().disable_for_shared_session();
        self.register_worker(agent, true, Some(resources))
            .map_err(SessionAccessError::Failed)
    }

    fn start_worker(
        &self,
        session_id: SessionId,
        parent_session: Option<&str>,
        config: SessionStartConfig,
        resources: Option<WorkspaceSessionResources>,
    ) -> Result<SessionHandle> {
        self.supervisor.ensure_rpc_request_store()?;
        let agent = AgentSession::create_with_parent_and_id(
            config,
            self.store.clone(),
            parent_session,
            session_id,
        )?;
        match resources {
            Some(resources) => self.register_worker(agent, true, Some(resources)),
            None => self.register(agent),
        }
    }

    /// Save validated history under the same ID without starting a worker.
    pub(crate) async fn import_session(
        &self,
        jsonl: impl AsRef<[u8]> + Send + 'static,
        grants: Arc<SessionGrantStore>,
        restrict_desktop: bool,
    ) -> std::result::Result<SessionId, SessionImportError> {
        let import = tokio::task::spawn_blocking(move || SessionImport::read_jsonl(jsonl.as_ref()))
            .await
            .context("join session import validation")?
            .map_err(SessionImportError::Invalid)?;
        let id = import.session_id();
        let attached = self.supervisor.attach_gate(id).lock_owned().await;
        let sessions = self.clone();
        tokio::task::spawn_blocking(move || {
            // Let a committing import keep the gate if its HTTP caller disconnects.
            let _attached = attached;
            sessions.persist_session_import(import, &grants, restrict_desktop)
        })
        .await
        .context("join session import")
        .map_err(SessionImportError::Failed)?
    }

    fn check_session_import_slot(
        &self,
        id: SessionId,
        grants: &SessionGrantStore,
    ) -> std::result::Result<(), SessionImportError> {
        let runtime = self.runtime_store()?;
        if runtime.archived_at(id)?.is_some() {
            return Err(SessionImportError::Archived(id));
        }
        if runtime.session_retired(id)? {
            return Err(SessionImportError::Retired(id));
        }
        if self.supervisor.get(id).is_some() || runtime.session_id_reserved(id)? {
            return Err(SessionImportError::AlreadyExists(id));
        }
        // Older Core versions did not record tombstones for ordinary
        // deletions. An orphaned grant must not become usable again.
        if !self
            .store
            .session_path(id)
            .try_exists()
            .context("check saved session destination")?
            && !grants.list_active_grants_for_session(id)?.is_empty()
        {
            return Err(SessionImportError::Retired(id));
        }
        Ok(())
    }

    fn persist_session_import(
        &self,
        import: SessionImport,
        grants: &SessionGrantStore,
        restrict_desktop: bool,
    ) -> std::result::Result<SessionId, SessionImportError> {
        let id = import.session_id();
        self.check_session_import_slot(id, grants)?;
        match self.store.import_session(import) {
            Ok(_) => {
                if restrict_desktop {
                    grants.record_desktop_shared_session(id)?;
                }
                Ok(id)
            }
            Err(SessionError::SessionAlreadyExists(_)) => {
                Err(SessionImportError::AlreadyExists(id))
            }
            Err(error) => Err(anyhow::Error::from(error).into()),
        }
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
        self.fork_session_with_target(source_id, entry_id, position, None, None, false)
            .await
    }

    pub(crate) async fn fork_session_restricted(
        &self,
        source_id: SessionId,
        entry_id: Option<EntryId>,
        position: Option<SessionForkPosition>,
        grants: &SessionGrantStore,
        force_restrict_desktop: bool,
    ) -> std::result::Result<(SessionHandle, Option<String>, Vec<ImageContent>), ForkSessionError>
    {
        self.fork_session_with_target(
            source_id,
            entry_id,
            position,
            None,
            Some(grants),
            force_restrict_desktop,
        )
        .await
    }

    pub(crate) async fn fork_session_with_target(
        &self,
        source_id: SessionId,
        entry_id: Option<EntryId>,
        position: Option<SessionForkPosition>,
        target_session_id: Option<SessionId>,
        grants: Option<&SessionGrantStore>,
        force_restrict_desktop: bool,
    ) -> std::result::Result<(SessionHandle, Option<String>, Vec<ImageContent>), ForkSessionError>
    {
        let change = self.workspace_gate.lock().await;
        self.fork_session_with_target_locked(
            &change,
            source_id,
            entry_id,
            position,
            target_session_id,
            grants,
            force_restrict_desktop,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fork_session_with_target_locked(
        &self,
        _workspace_guard: &tokio::sync::MutexGuard<'_, ()>,
        source_id: SessionId,
        entry_id: Option<EntryId>,
        position: Option<SessionForkPosition>,
        target_session_id: Option<SessionId>,
        grants: Option<&SessionGrantStore>,
        force_restrict_desktop: bool,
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
            .try_acquire_owned()
            .map_err(|_| ForkSessionError::Busy)?;
        let source_worker = self.supervisor.get(source_id);
        if source_worker
            .as_ref()
            .is_some_and(|session| session.is_busy())
        {
            return Err(ForkSessionError::Busy);
        }
        // A shared load reuses a parsed copy and leaves it cached for the
        // branch copy below, which reads the same source again.
        let source = self
            .store
            .load_shared(source_id)
            .map_err(|error| match error {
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
        let resources = self
            .scoped_workspace_resources(&source)
            .await
            .map_err(ForkSessionError::Failed)?;
        let mut base = self.base_run_config();
        if let Some(resources) = &resources {
            resources.configure(&mut base);
        }
        let (config, initial_entry) = vanora_core::prepare_session_fork_with_auth(
            &base,
            &source,
            fork_at,
            self.refresh_provider_auth,
        )
        .await
        .map_err(ForkSessionError::Failed)?;
        let initial_entry = target_session_id.and(initial_entry);
        let branch = self
            .store
            .prepare_branch(
                source_id,
                fork_at,
                target_session_id.unwrap_or_default(),
                initial_entry,
            )
            .map_err(|error| ForkSessionError::Failed(error.into()))?;
        let restrict_desktop = force_restrict_desktop
            || source_worker
                .as_ref()
                .is_some_and(|session| !session.computer_use.is_available())
            || grants
                .map(|grants| grants.desktop_access_restricted(source_id))
                .transpose()
                .map_err(ForkSessionError::Failed)?
                .unwrap_or(false);
        let forked_id = branch.id;
        let agent = AgentSession::start_branch(config, self.store.clone(), branch)
            .map_err(ForkSessionError::Failed)?;
        if restrict_desktop {
            agent.computer_use_control().disable_for_shared_session();
            if let Some(grants) = grants {
                grants
                    .record_desktop_shared_session(forked_id)
                    .map_err(ForkSessionError::Failed)?;
            }
        }
        let session = self
            .register_worker(agent, true, resources)
            .map_err(ForkSessionError::Failed)?;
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
        self.attach_session_with_config(session_id, Some(config), None)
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

    pub(crate) fn session_summaries_for(
        &self,
        archived_only: bool,
    ) -> Result<Vec<SessionListItem>> {
        self.session_summaries_filtered(archived_only, None)
    }

    pub(crate) fn workspace_session_summaries(
        &self,
        workspace: &Path,
        grants: &SessionGrantStore,
    ) -> Result<Vec<SessionListItem>> {
        self.session_summaries_filtered(false, Some((workspace, grants)))
    }

    pub(crate) fn session_workspace(&self, session_id: SessionId) -> Result<PathBuf> {
        self.read_session_workspace(session_id, true)
    }

    pub(crate) fn session_probe_workspace(&self, session_id: SessionId) -> Result<PathBuf> {
        // The bounded probe opens each path component without following links.
        // Resolving here would conceal a redirected saved working directory.
        self.read_session_workspace(session_id, false)
    }

    fn read_session_workspace(
        &self,
        session_id: SessionId,
        resolve_saved: bool,
    ) -> Result<PathBuf> {
        if self.archived_at(session_id)?.is_some() {
            return Err(SessionAccessError::Archived(session_id).into());
        }
        if let Some(handle) = self.supervisor.get(session_id) {
            return Ok(handle.session_reader.working_directory().to_path_buf());
        }
        let summary = self.store.session_summary(session_id)?;
        let path = summary
            .cwd
            .as_deref()
            .map_or(self.default_workspace(), Path::new);
        if resolve_saved {
            resolve_workspace(path)
        } else {
            Ok(path.to_path_buf())
        }
    }

    pub(crate) fn host_session_workspace(
        &self,
        id: SessionId,
        grants: &SessionGrantStore,
    ) -> Result<PathBuf> {
        match self.session_workspace(id) {
            Err(error)
                if matches!(
                    error.downcast_ref::<SessionError>(),
                    Some(SessionError::SessionNotFound(_))
                ) =>
            {
                self.find_legacy_session(id, grants)?
                    .map(|(workspace, _)| workspace)
                    .ok_or(error)
            }
            result => result,
        }
    }

    fn session_summaries_filtered(
        &self,
        archived_only: bool,
        workspace: Option<(&Path, &SessionGrantStore)>,
    ) -> Result<Vec<SessionListItem>> {
        let archived = self.runtime_store()?.archived_sessions()?;
        let mut summaries = Vec::new();
        for session_id in self.store.list_session_ids()? {
            let archived_at_ms = archived.get(&session_id).copied();
            if archived_only != archived_at_ms.is_some() {
                continue;
            }
            // A summary validates the session like a load but skips entry
            // payloads, so listing long sessions stays cheap.
            if let Some(summary) =
                self.read_list_summary(session_id, archived_at_ms, workspace.map(|(path, _)| path))
            {
                summaries.push(summary);
            }
        }
        if let Some((workspace, grants)) = workspace {
            summaries.extend(self.legacy_workspace_summaries(workspace, grants)?);
        }
        summaries.sort_by(|left, right| {
            right
                .last_message_at_ms
                .unwrap_or(right.created_at_ms)
                .cmp(&left.last_message_at_ms.unwrap_or(left.created_at_ms))
                .then_with(|| left.session_id.cmp(&right.session_id))
        });
        Ok(summaries)
    }

    /// Return metadata for one persisted session without listing other sessions.
    pub fn session_summary(&self, session_id: SessionId) -> Result<SessionListItem> {
        let summary = self.store.session_summary(session_id)?;
        Ok(session_list_item(summary, self.archived_at(session_id)?))
    }

    /// List only the active sessions covered by the grant, keeping their given order.
    pub(crate) fn granted_session_summaries(
        &self,
        session_ids: Vec<SessionId>,
    ) -> Result<Vec<SessionListItem>> {
        let mut summaries = Vec::new();
        for session_id in session_ids {
            let summary = self.read_list_summary(session_id, None, None);
            if self.archived_at(session_id)?.is_none()
                && let Some(mut summary) = summary
            {
                // A session grant does not authorize its ancestors.
                summary.parent_session = None;
                summaries.push(summary);
            }
        }
        Ok(summaries)
    }

    fn read_list_summary(
        &self,
        session_id: SessionId,
        archived_at_ms: Option<u64>,
        workspace: Option<&Path>,
    ) -> Option<SessionListItem> {
        match self.store.session_summary(session_id) {
            Ok(summary) => {
                let cwd = summary
                    .cwd
                    .as_deref()
                    .map_or(self.default_workspace(), Path::new);
                workspace
                    .is_none_or(|workspace| same_workspace(cwd, workspace))
                    .then(|| session_list_item(summary, archived_at_ms))
            }
            Err(error) => {
                eprintln!(
                    "vanora: skip unreadable session {session_id} in session list: {error:#}"
                );
                None
            }
        }
    }

    pub(crate) fn runtime_store(&self) -> Result<Arc<RpcRequestStore>> {
        self.supervisor
            .rpc_request_store
            .as_ref()
            .context("server session manager requires a runtime database")?
            .open()
    }

    pub(crate) fn archived_at(&self, session_id: SessionId) -> Result<Option<u64>> {
        self.runtime_store()?.archived_at(session_id)
    }

    pub(crate) async fn set_archived(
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
            // Validate the session file without building its entries.
            sessions.store.session_summary(session_id)?;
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

    /// Rename a saved session without starting a worker for a closed conversation.
    pub(crate) async fn rename_saved_session(
        &self,
        session_id: SessionId,
        name: String,
    ) -> std::result::Result<(), SessionAccessError> {
        let attach_gate = self.supervisor.attach_gate(session_id);
        let _attached = attach_gate.lock().await;
        if self
            .archived_at(session_id)
            .map_err(SessionAccessError::Failed)?
            .is_some()
        {
            return Err(SessionAccessError::Archived(session_id));
        }
        if let Some(session) = self.supervisor.get(session_id) {
            return session
                .set_session_name(&name)
                .await
                .map_err(SessionAccessError::Failed);
        }
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.set_display_name(session_id, name))
            .await
            .context("join saved session rename")
            .map_err(SessionAccessError::Failed)??;
        Ok(())
    }

    /// Delete a persisted session after all its clients have detached.
    pub(crate) async fn delete_saved_session(
        &self,
        session_id: SessionId,
    ) -> std::result::Result<(), SessionAccessError> {
        let sessions = self.clone();
        tokio::spawn(async move {
            let attach_gate = sessions.supervisor.attach_gate(session_id);
            let _attached = attach_gate.lock().await;
            if sessions
                .archived_at(session_id)
                .map_err(SessionAccessError::Failed)?
                .is_some()
            {
                return Err(SessionAccessError::Archived(session_id));
            }
            // The attach gate prevents new clients. A detached worker may
            // still be busy and must finish before its file can be deleted.
            let stopped_live = sessions.supervisor.stop_closed_session(session_id).await?;
            let store = sessions.store.clone();
            let runtime = sessions
                .runtime_store()
                .map_err(SessionAccessError::Failed)?;
            tokio::task::spawn_blocking(move || {
                let persisted = match store.session_summary(session_id) {
                    Ok(_) => true,
                    Err(vanora_core::SessionError::SessionNotFound(_)) if stopped_live => false,
                    Err(error) => return Err(error.into()),
                };
                // Record the tombstone before unlinking so a retry cannot
                // recreate this ID after a crash between the two writes.
                runtime
                    .retire_session(session_id)
                    .map_err(SessionAccessError::Failed)?;
                if persisted {
                    store.delete_session(session_id)?;
                }
                Ok::<_, SessionAccessError>(())
            })
            .await
            .context("join saved session file deletion")
            .map_err(SessionAccessError::Failed)??;
            Ok(())
        })
        .await
        .context("join saved session deletion")
        .map_err(SessionAccessError::Failed)?
    }

    /// Return the models this server can select using its current provider
    /// credentials and model configuration.
    pub(crate) async fn available_models(&self) -> Result<Vec<ServerModelInfo>> {
        let model_config = ModelConfig::load_default_shared()?;
        let mut providers =
            configured_chat_models_with_config(None, None, None, None, Some(model_config.as_ref()))
                .await?;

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
                    Some(model_config.as_ref()),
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

    pub(crate) async fn attach_session(
        &self,
        session_id: SessionId,
    ) -> std::result::Result<SessionHandle, SessionAccessError> {
        self.attach_session_with_config(session_id, None, None)
            .await
    }

    pub(crate) async fn attach_host_session(
        &self,
        session_id: SessionId,
        grants: Arc<SessionGrantStore>,
    ) -> std::result::Result<SessionHandle, SessionAccessError> {
        self.attach_session_with_config(session_id, None, Some(grants))
            .await
    }

    async fn attach_session_with_config(
        &self,
        session_id: SessionId,
        config_override: Option<RunConfig>,
        legacy_grants: Option<Arc<SessionGrantStore>>,
    ) -> std::result::Result<SessionHandle, SessionAccessError> {
        // Live-worker fast path: avoid contending on workspace_gate when a
        // worker is already active. Release attach_gate before taking
        // workspace_gate on the cold path to uphold workspace_gate -> attach_gate.
        {
            let attach = self.supervisor.attach_gate(session_id);
            let _attach = attach.lock().await;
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
        }
        let change = Arc::clone(&self.workspace_gate).lock_owned().await;
        // Archive, restore, and opening an existing worker share this gate.
        let attach = self.supervisor.attach_gate(session_id).lock_owned().await;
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

        // The shared load caches the parsed session, so the resume below and
        // the worker's first reads reuse it instead of parsing the file again.
        let gates = (change, attach);
        let (snapshot, _gates) = match (self.store.load_shared(session_id), legacy_grants) {
            (Err(SessionError::SessionNotFound(_)), Some(grants)) => {
                let sessions = self.clone();
                tokio::task::spawn_blocking(move || {
                    let snapshot = sessions.recover_legacy_session(session_id, &grants)?;
                    Ok::<_, SessionAccessError>((snapshot, gates))
                })
                .await
                .context("join legacy session recovery")
                .map_err(SessionAccessError::Failed)??
            }
            (result, _) => (result?, gates),
        };

        let reclaim_idle = config_override.is_none();
        let resources = self
            .scoped_workspace_resources(&snapshot)
            .await
            .map_err(SessionAccessError::Failed)?;
        let mut config = match config_override {
            Some(config) => config,
            None => {
                // Startup thinking selection configures new sessions. An
                // existing branch restores its persisted selection instead of
                // appending an override entry when a client reopens it.
                let mut base = self.base_run_config();
                base.thinking_selection = ThinkingSelection::Unspecified;
                vanora_core::restore_session_run_config_with_auth(
                    &base,
                    &snapshot,
                    self.refresh_provider_auth,
                )
                .await
                .map_err(SessionAccessError::Failed)?
            }
        };
        if let Some(resources) = &resources {
            resources.configure(&mut config);
        }
        let agent = AgentSession::resume(config, self.store.clone(), session_id)
            .map_err(SessionAccessError::Failed)?;
        match self.register_worker(agent, reclaim_idle, resources) {
            Ok(session) => Ok(session),
            Err(error) => self
                .supervisor
                .get(session_id)
                .ok_or(SessionAccessError::Failed(error)),
        }
    }
}

fn same_workspace(path: &Path, workspace: &Path) -> bool {
    path == workspace
        || resolve_workspace(path).is_ok_and(|path| {
            path == workspace
                || resolve_workspace(workspace).is_ok_and(|workspace| workspace == path)
        })
}

fn session_list_item(
    summary: vanora_core::SessionSummary,
    archived_at_ms: Option<u64>,
) -> SessionListItem {
    SessionListItem {
        session_id: summary.id.to_string(),
        created_at_ms: summary.created_at_ms,
        session_name: summary.display_name,
        last_message_at_ms: summary.last_message_at_ms,
        first_message_preview: summary.first_message_preview,
        // Imported session metadata can contain a local file path. Only
        // publish parent IDs that a remote client can actually resolve.
        parent_session: summary
            .parent_session
            .and_then(|parent| parent.parse::<SessionId>().ok())
            .map(|parent| parent.to_string()),
        entry_count: summary.entry_count,
        active_leaf: summary.active_leaf.map(|entry_id| entry_id.to_string()),
        archived_at_ms,
    }
}

/// The public, credential-free subset of a Pi-compatible model record.
///
/// Server clients need these fields to display and select models. Endpoint
/// configuration, headers, compatibility hooks, and provider credentials stay
/// on the server.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerModelInfo {
    provider: String,
    id: String,
    name: String,
    api: String,
    reasoning: bool,
    input: Vec<String>,
    context_window: u64,
    #[serde(rename = "maxTokens")]
    max_tokens: u64,
    supports_fast: bool,
}

impl From<ModelRecord> for ServerModelInfo {
    fn from(model: ModelRecord) -> Self {
        Self {
            supports_fast: model.supports_fast(),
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
pub(crate) enum SessionAccessError {
    NotFound(SessionId),
    Archived(SessionId),
    InUse(SessionId),
    Failed(anyhow::Error),
}

#[derive(Debug)]
pub(crate) enum SessionImportError {
    Invalid(SessionError),
    AlreadyExists(SessionId),
    Archived(SessionId),
    Retired(SessionId),
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for SessionImportError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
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

pub(crate) fn select_fork_target(
    source: &SessionSnapshot,
    entry_id: Option<EntryId>,
    position: Option<SessionForkPosition>,
) -> std::result::Result<SessionForkTarget, ForkSessionError> {
    let position = position.unwrap_or(if entry_id.is_some() {
        SessionForkPosition::Before
    } else {
        SessionForkPosition::At
    });
    select_session_fork_target(source, entry_id, position).map_err(|error| match error {
        SessionForkSelectionError::EntryNotFound(_) => ForkSessionError::NotFound,
        SessionForkSelectionError::MissingActiveEntry
        | SessionForkSelectionError::ExpectedUserMessage => ForkSessionError::InvalidTarget,
        SessionForkSelectionError::InvalidImages(error) => ForkSessionError::Failed(error.into()),
    })
}

pub(crate) fn fork_session_error_text(error: ForkSessionError) -> String {
    match error {
        ForkSessionError::NotFound => "session or entry was not found".into(),
        ForkSessionError::Archived => "the source session is archived".into(),
        ForkSessionError::InvalidTarget => "fork position is invalid for this entry".into(),
        ForkSessionError::Busy => "fork requires an idle agent session".into(),
        ForkSessionError::Failed(error) => format!("{error:#}"),
    }
}

pub(crate) fn fork_rpc_response(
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
            Self::InUse(session_id) => write!(
                formatter,
                "close all tabs for session {session_id} and wait for its work to finish"
            ),
            Self::Failed(error) => write!(formatter, "could not attach to session: {error:#}"),
        }
    }
}

impl std::error::Error for SessionAccessError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotFound(_) | Self::Archived(_) | Self::InUse(_) => None,
            Self::Failed(error) => Some(error.as_ref()),
        }
    }
}

/// A client attachment to one server-owned session worker.
#[derive(Clone)]
pub struct SessionHandle {
    pub(crate) session_id: SessionId,
    pub(crate) commands: mpsc::Sender<WorkerRequest>,
    pub(crate) events: SessionEventHub,
    pending: PendingInteractionRouter,
    pub(crate) rpc_requests: RpcRequestLedger,
    pub(crate) host_coordination: Arc<HostCoordinator>,
    queue: AgentQueueHandle,
    pub(crate) session_reader: SessionReadHandle,
    pub(crate) subagent_runs: watch::Receiver<Vec<vanora_core::BackgroundSubagentSnapshot>>,
    pub(crate) computer_use: ComputerUseControl,
    pub(crate) team: vanora_core::TeamMembership,
    pub(crate) multi_user: Arc<vanora_core::MultiUserContext>,
    pub(crate) redactor: Arc<vanora_core::SecretRedactor>,
    pub(crate) participants: Arc<crate::participants::SessionParticipants>,
    pub(crate) shutdown: watch::Receiver<bool>,
}

/// Ordered event subscription with pending interactions and an initial replay.
/// After a resync control, the current interaction set precedes live delivery.
pub struct SessionSubscription {
    pending: VecDeque<PublishedSessionEvent>,
    receiver: broadcast::Receiver<PublishedSessionEvent>,
    pub(crate) base_cursor: u64,
    pending_router: PendingInteractionRouter,
    pending_interaction_snapshot_ids: HashSet<u64>,
}

impl SessionSubscription {
    /// Receive the next replayed or live session event.
    pub async fn recv(
        &mut self,
    ) -> std::result::Result<RpcOutputRecord, broadcast::error::RecvError> {
        self.recv_published()
            .await
            .map(|event| event.record.into_output())
    }

    pub(crate) async fn recv_published(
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

    pub(crate) fn try_recv_published(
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
            record
                if record
                    .event()
                    .and_then(|value| value.get("type"))
                    .and_then(serde_json::Value::as_str)
                    == Some("server_resync_required") =>
            {
                self.queue_resync_interactions();
            }
            PublishedRecord::Record(RpcOutputRecord::InteractionRequest(request))
                if from_receiver && self.pending_interaction_snapshot_ids.contains(&request.id) =>
            {
                return None;
            }
            PublishedRecord::Record(RpcOutputRecord::InteractionResolved(resolved)) => {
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
                record: PublishedRecord::Record(RpcOutputRecord::InteractionRequest(record)),
            }));
    }
}

impl SessionHandle {
    /// Return the persistent ID of the attached session.
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    pub(crate) fn pending_interactions(&self) -> Vec<InteractionRequestMessage> {
        let router = read_lock(&self.pending);
        let pending = mutex_lock(&router);
        ordered_pending_interaction_records(&pending)
    }

    pub(crate) fn post_host_task_completion(
        &self,
        completion: vanora_protocol::host_task::HostTaskCompletion,
    ) -> Result<()> {
        self.queue
            .send_background_input(completion.background_message())
    }

    pub(crate) fn is_busy(&self) -> bool {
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
    pub(crate) fn subscribe_from(&self, after: Option<u64>) -> SessionSubscription {
        self.subscribe_with_cursor(after, true, false)
    }

    pub(crate) fn subscribe_after_lag(&self, after: Option<u64>) -> SessionSubscription {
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
                    record: PublishedRecord::Record(RpcOutputRecord::InteractionRequest(request)),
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
        receive_worker_reply(enqueue_worker_request(
            permit,
            record,
            None,
            None,
            WorkerRequestAuth::default(),
        ))
        .await
        .map_err(anyhow::Error::msg)
    }

    /// Capture state, history, and the event cursor at one point in the worker.
    pub async fn snapshot(&self) -> Result<SessionSnapshotResponse> {
        self.snapshot_with_history_limit(None).await
    }

    pub(crate) async fn snapshot_with_history_limit(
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

#[cfg(test)]
#[path = "../tests/integration/common/mod.rs"]
pub(crate) mod test_config;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releasing_a_superseded_host_coordinator_keeps_the_new_owner_available() {
        let coordinator = Arc::new(HostCoordinator::default());
        let previous = coordinator.attach();
        let current = coordinator.attach();

        previous.release();
        assert!(!previous.is_active());
        assert!(current.is_active());
        assert!(coordinator.available.load(Ordering::Acquire));

        current.release();
        assert!(!current.is_active());
        assert!(!coordinator.available.load(Ordering::Acquire));
    }

    async fn advance_past_idle_timeout() {
        let checks = SESSION_WORKER_IDLE_TIMEOUT.as_secs() / SESSION_WORKER_IDLE_CHECK.as_secs();
        for _ in 0..=checks + 1 {
            tokio::time::advance(SESSION_WORKER_IDLE_CHECK).await;
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_worker_retires_after_the_last_subscription_and_reopens_from_disk() {
        let directory = tempfile::tempdir().expect("test directory");
        let manager = SessionManager::with_prompt_resources_at(
            SessionStore::project(directory.path()),
            directory.path().to_path_buf(),
            test_config::test_config(
                directory.path(),
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
            Arc::new(PromptTemplates::default()),
            Arc::new(SkillCatalog::default()),
        );
        let id = test_config::saved_session(&manager.store, directory.path(), "gpt-4o-mini");
        let session = manager
            .resume_session(id)
            .await
            .expect("open saved session");
        session
            .set_session_name("idle probe")
            .await
            .expect("set name");

        advance_past_idle_timeout().await;
        assert_eq!(manager.supervisor.session_ids(), vec![id]);

        let subscription = session.subscribe();
        drop(session);
        advance_past_idle_timeout().await;
        assert_eq!(manager.supervisor.session_ids(), vec![id]);

        drop(subscription);
        advance_past_idle_timeout().await;
        assert!(manager.supervisor.session_ids().is_empty());

        let resumed = manager
            .resume_session(id)
            .await
            .expect("reopen idle session");
        let snapshot = resumed.snapshot().await.expect("read stored session");
        assert_eq!(snapshot.state.session_name.as_deref(), Some("idle probe"));
        manager.shutdown_workers().await.expect("shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn unsaved_lazy_session_worker_does_not_retire_while_idle() {
        let directory = tempfile::tempdir().expect("test directory");
        let manager = SessionManager::with_prompt_resources_at(
            SessionStore::project(directory.path()),
            directory.path().to_path_buf(),
            test_config::test_config(
                directory.path(),
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
            Arc::new(PromptTemplates::default()),
            Arc::new(SkillCatalog::default()),
        );
        let session = manager.create_session().expect("create lazy session");
        let id = session.session_id();
        assert!(!manager.store.session_path(id).exists());
        drop(session);

        advance_past_idle_timeout().await;
        assert_eq!(
            manager.supervisor.session_ids(),
            vec![id],
            "unsaved lazy session worker must stay resident until persisted"
        );
        let resumed = manager
            .resume_session(id)
            .await
            .expect("reopen unsaved lazy session");
        assert_eq!(resumed.session_id(), id);
        manager.shutdown_workers().await.expect("shutdown");
    }

    #[tokio::test]
    async fn detached_worker_does_not_retire_during_a_model_run() {
        let directory = tempfile::tempdir().expect("test directory");
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind model stub");
        let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let model = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept model request");
            std::future::pending::<()>().await;
            drop(stream);
        });
        let mut config = test_config::test_config(
            directory.path(),
            "deepseek-chat",
            ThinkingSelection::Unspecified,
        );
        config.provider = "deepseek".parse().expect("DeepSeek provider");
        config.base_url = Some(model_url.clone());
        config.base_url_override = Some(model_url);
        let manager = SessionManager::with_prompt_resources_at(
            SessionStore::project(directory.path()),
            directory.path().to_path_buf(),
            config,
            Arc::new(PromptTemplates::default()),
            Arc::new(SkillCatalog::default()),
        );
        let session = manager.create_session().expect("create session");
        let id = session.session_id();
        let reply = session
            .request(RpcInputRecord::Command(RpcCommand::Prompt {
                id: Some("idle-run".to_owned()),
                message: "hold the worker open".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: None,
            }))
            .await
            .expect("start run");
        assert!(matches!(reply, Some(RpcOutputRecord::Response(reply)) if reply.success));
        drop(session);

        // Simulate a worker whose idle deadline has already passed. Checking
        // for expiry while its command loop is inside the run would stop it.
        write_lock(&manager.supervisor.sessions)
            .get_mut(&id)
            .unwrap()
            .idle_since = Some(Instant::now() - SESSION_WORKER_IDLE_TIMEOUT);
        tokio::time::pause();
        tokio::time::advance(SESSION_WORKER_IDLE_CHECK).await;
        tokio::time::resume();

        let active = manager
            .supervisor
            .get(id)
            .expect("worker is still attached");
        let snapshot = active.snapshot().await.expect("read active run");
        assert!(snapshot.active_run.is_some());
        manager.shutdown_workers().await.expect("shutdown");
        model.abort();
    }

    #[test]
    fn unused_session_gates_are_pruned_above_threshold() {
        let supervisor = SessionSupervisor::default();
        let active_id = SessionId::new();
        let held_attach = supervisor.attach_gate(active_id);
        let held_op = supervisor.operation_gate(active_id);

        for _ in 0..(SESSION_GATE_PRUNE_THRESHOLD + 64) {
            let id = SessionId::new();
            let _ = supervisor.attach_gate(id);
            let _ = supervisor.operation_gate(id);
        }

        // Trigger one more lookup after all transient gates dropped.
        let tail_id = SessionId::new();
        let _tail_attach = supervisor.attach_gate(tail_id);
        let _tail_op = supervisor.operation_gate(tail_id);

        let attach_gates = mutex_lock(&supervisor.attach_gates);
        let op_gates = mutex_lock(&supervisor.operation_gates);
        assert!(
            attach_gates.len() <= SESSION_GATE_PRUNE_THRESHOLD,
            "attach_gates should stay bounded, got {}",
            attach_gates.len()
        );
        assert!(
            op_gates.len() <= SESSION_GATE_PRUNE_THRESHOLD,
            "operation_gates should stay bounded, got {}",
            op_gates.len()
        );
        assert!(attach_gates.contains_key(&active_id));
        assert!(op_gates.contains_key(&active_id));
        drop(held_attach);
        drop(held_op);
    }

    #[tokio::test]
    async fn finished_tasks_reaps_clean_exits_and_retains_panic_for_shutdown() {
        let supervisor = SessionSupervisor::default();
        for _ in 0..(MAX_FINISHED_TASKS + 32) {
            let handle = tokio::spawn(async {});
            while !handle.is_finished() {
                tokio::task::yield_now().await;
            }
            supervisor.record_finished_task(handle);
        }
        assert!(
            mutex_lock(&supervisor.finished_tasks).len() <= MAX_FINISHED_TASKS,
            "finished_tasks must remain bounded"
        );
        assert!(mutex_lock(&supervisor.finished_task_error).is_none());

        let panicked = tokio::spawn(async {
            panic!("synthetic worker panic");
        });
        while !panicked.is_finished() {
            tokio::task::yield_now().await;
        }
        supervisor.record_finished_task(panicked);
        let shutdown_error = supervisor
            .shutdown()
            .await
            .expect_err("shutdown must report retained worker panic");
        assert!(
            format!("{shutdown_error:#}").contains("join Vanora session worker during shutdown"),
            "{shutdown_error:#}"
        );
    }

    #[tokio::test]
    async fn settle_run_tags_automatic_background_and_goal_runs() {
        let hub = SessionEventHub::new(None, ModelSpeed::Standard, None, None).expect("event hub");
        let mut rx = hub.events.subscribe();

        hub.begin_run("run-user", Some("p-1"))
            .await
            .expect("begin user run");
        hub.settle_run(
            SessionRunSummary {
                run_id: "run-user".to_owned(),
                outcome: vanora_protocol::SessionRunOutcome::Completed,
                silent: false,
            },
            Some("p-1".to_owned()),
            true,
            None,
            false,
        )
        .await
        .expect("settle user run");
        let user_event = rx.recv().await.expect("user settled event");
        let PublishedRecord::Event(user_shared) = user_event.record else {
            panic!("expected journaled event");
        };
        let user_json: serde_json::Value =
            serde_json::from_str(user_shared.json()).expect("parse user settled json");
        assert_eq!(user_json["type"], "session_settled");
        assert!(
            user_json.get("automatic").is_none(),
            "foreground user run must omit automatic flag: {user_json}"
        );

        hub.begin_run("run-bg", None)
            .await
            .expect("begin background run");
        hub.settle_run(
            SessionRunSummary {
                run_id: "run-bg".to_owned(),
                outcome: vanora_protocol::SessionRunOutcome::Completed,
                silent: false,
            },
            None,
            true,
            None,
            true,
        )
        .await
        .expect("settle background run");
        let bg_event = rx.recv().await.expect("background settled event");
        let PublishedRecord::Event(bg_shared) = bg_event.record else {
            panic!("expected journaled event");
        };
        let bg_json: serde_json::Value =
            serde_json::from_str(bg_shared.json()).expect("parse bg settled json");
        assert_eq!(bg_json["type"], "session_settled");
        assert_eq!(bg_json["automatic"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn fork_and_paired_import_propagate_desktop_restrictions() {
        use vanora_core::SessionMetadata;

        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let store = SessionStore::project(workspace);
        let source_id = store
            .create(SessionMetadata::new(serde_json::json!({
                "provider": "openai",
                "model": "gpt-4o-mini",
            })))
            .unwrap()
            .id;
        store
            .append(
                source_id,
                "message",
                serde_json::json!({"type": "user", "payload": "hello"}),
            )
            .unwrap();
        let sessions = SessionManager::new(
            store.clone(),
            test_config::test_config(
                workspace,
                "gpt-4o-mini",
                vanora_core::ThinkingSelection::Unspecified,
            ),
        );
        let grants = Arc::new(
            SessionGrantStore::open(workspace.join("grants.sqlite")).expect("grant store"),
        );
        grants
            .record_desktop_shared_session(source_id)
            .expect("mark source restricted");

        let (forked, _, _) = sessions
            .fork_session_restricted(
                source_id,
                None,
                Some(SessionForkPosition::At),
                &grants,
                false,
            )
            .await
            .expect("fork succeeds");
        assert!(
            !forked.computer_use.is_available(),
            "forked worker must inherit desktop restriction"
        );
        assert!(
            grants
                .desktop_access_restricted(forked.session_id())
                .unwrap(),
            "forked session must be persisted as desktop-restricted"
        );

        // Paired import marks the newly imported session restricted, while a colliding
        // import does not taint an existing unrestricted owner session.
        let owner_id = store
            .create(SessionMetadata::new(serde_json::json!({
                "provider": "openai",
                "model": "gpt-4o-mini",
            })))
            .unwrap()
            .id;
        let owner_jsonl = std::fs::read(store.session_path(owner_id)).unwrap();
        assert!(matches!(
            sessions
                .import_session(owner_jsonl, Arc::clone(&grants), true)
                .await,
            Err(SessionImportError::AlreadyExists(id)) if id == owner_id
        ));
        assert!(
            !grants.desktop_access_restricted(owner_id).unwrap(),
            "conflicting paired import must not restrict an existing owner session"
        );

        let foreign_dir = tempfile::tempdir().unwrap();
        let foreign_store = SessionStore::project(foreign_dir.path());
        let imported_id = foreign_store
            .create(SessionMetadata::new(serde_json::json!({
                "provider": "openai",
                "model": "gpt-4o-mini",
            })))
            .unwrap()
            .id;
        let imported_jsonl = std::fs::read(foreign_store.session_path(imported_id)).unwrap();
        let saved_id = sessions
            .import_session(imported_jsonl, Arc::clone(&grants), true)
            .await
            .expect("paired import succeeds");
        assert_eq!(saved_id, imported_id);
        assert!(
            grants.desktop_access_restricted(imported_id).unwrap(),
            "paired import must persist desktop restriction"
        );

        sessions.shutdown_workers().await.unwrap();
    }
}
