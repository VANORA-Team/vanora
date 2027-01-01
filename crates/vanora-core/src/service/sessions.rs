//! Session workers, supervisors, event hubs, and peer attachments.

use crate::protocol::{
    InteractionRequestMessage, RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse,
    SessionActivity, SessionListItem, SessionSnapshotResponse,
    host_task::{HostTaskExecution, HostTaskRecord},
};
use crate::runtime::{
    AgentQueueHandle, AgentSession, BashControlHandle, ComputerUseControl, EntryId, ImageContent,
    InteractionRequest, ModelConfig, ModelRecord, PermissionMode, PromptTemplates, RunConfig,
    SessionDefaults, SessionError, SessionForkPosition, SessionForkSelectionError,
    SessionForkTarget, SessionId, SessionImport, SessionReadHandle, SessionSnapshot,
    SessionStartConfig, SessionStore, SkillCatalog, ThinkingSelection, ToolCommandExecutor,
    ToolCommandFuture, ToolCommandOutput, ToolCommandRequest, VanoraSettings,
    configured_chat_models_with_config, select_session_fork_target,
};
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
    sync::Mutex as AsyncMutex, sync::RwLock as AsyncRwLock, sync::Semaphore, sync::broadcast,
    sync::mpsc, sync::oneshot, sync::watch, time::Instant,
};
use uuid::Uuid;

use crate::runtime::permissions::SandboxMode;
use crate::runtime::workspace_resources::{WorkspaceResourceOptions, WorkspaceSessionResources};
use crate::runtime::workspace_trust::{
    WorkspaceTrust, WorkspaceTrustStore, resolve_workspace, spells_resolved_workspace,
};
use crate::service::access::{AuthenticatedPrincipal, RecheckError, recheck_session_access};
use crate::service::grants::SessionGrantStore;
use crate::service::rpc_ledger::{RpcRequestLedger, SessionRuntimeStore};
use crate::service::rpc_request_store::{RpcRequestStore, RpcRequestStoreFactory};
use crate::service::session_worker::{capture_session_snapshot, session_is_busy};
use crate::service::sync::{mutex_lock, read_lock, write_lock};
use crate::service::task_directory::{
    DirectoryIdentity, OWNER_TASK_SUBMITTER, ensure_separate_directory, revalidate_task_directory,
};
use crate::service::task_reports::{TaskReportSink, TaskReporter};

use crate::service::session_worker::run_worker;

use anyhow::Context;
use std::{path::Path, time::Duration};

mod event_hub;
mod legacy;

pub(super) use event_hub::ActivityUpdate;
pub(crate) use event_hub::SessionEventHub;
use event_hub::cursor_control_event;
pub(crate) use event_hub::{
    EVENT_JOURNAL_MAX_RECORD_BYTES, PublishedRecord, PublishedSessionEvent, SharedEvent,
};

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
    /// Set once the worker ends and takes no further requests.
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
    browser: crate::runtime::BrowserControl,
    team: crate::runtime::TeamMembership,
    multi_user: Arc<crate::runtime::MultiUserContext>,
    redactor: Arc<crate::runtime::SecretRedactor>,
    participants: Arc<crate::service::participants::SessionParticipants>,
    subagent_runs: watch::Receiver<Vec<crate::runtime::BackgroundSubagentSnapshot>>,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
    idle_since: Option<Instant>,
    in_place_sessions: bool,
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
    local_plugins: crate::service::local_plugin::LocalPluginRegistry,
    local_plugin_timers: crate::service::local_plugin::LocalPluginTimers,
}

impl SessionWorkerRetirement {
    /// Retire the worker once it has been idle long enough with no peer, if
    /// `can_retire`: it can be restored from its file, or has none to lose.
    pub(crate) fn begin(
        &self,
        commands: &mut mpsc::Receiver<WorkerRequest>,
        can_retire: bool,
    ) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let attach = self.attach_gate.try_lock().ok()?;
        let sessions = self.sessions.upgrade()?;
        let mut sessions = write_lock(&sessions);
        let worker = sessions.get_mut(&self.session_id)?;
        // get() takes this same lock before handing out a sender. A detached
        // event subscriber also counts as a peer even after its handle drops.
        if !can_retire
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
        crate::service::local_plugin::clear_session_registrations(
            &self.local_plugins,
            &self.local_plugin_timers,
            self.session_id,
        );
        if let Some(sessions) = self.sessions.upgrade() {
            write_lock(&sessions).remove(&self.session_id);
        }
    }
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum WorkerRequest {
    Rpc(WorkerRpcRequest),
    Snapshot {
        recent_limit: Option<NonZeroUsize>,
        reply: oneshot::Sender<Result<SessionSnapshotResponse>>,
    },
    /// What a side question asks with: fresh from an idle session, otherwise
    /// the snapshot taken when the running turn started.
    SideQuestionSource {
        reply: oneshot::Sender<Result<Arc<crate::runtime::SideQuestionSource>>>,
    },
    /// The side questions the conversation kept, with answers still waiting
    /// to be recorded.
    SideQuestionHistory {
        reply: oneshot::Sender<Result<Vec<crate::runtime::SideQuestionRecord>>>,
    },
    /// An answer joined [`SessionEventHub::side_questions`]; an idle worker
    /// records it now, a busy one when its turn ends.
    SideQuestionAnswered,
    /// A direct bash command that ran beside the session finished. An idle
    /// worker records its result in the conversation before the reply; a busy
    /// one replies now and records it at its next safe boundary.
    BashFinished {
        reply: RpcResponse,
        response: oneshot::Sender<WorkerReply>,
    },
}

/// How the client of a session its embedder registered answers it.
#[derive(Clone, Copy, Debug)]
pub struct SessionFrontend {
    /// Whether a client answers the session's approvals and questions.
    /// Without one they fail closed, and the model receives a tool error.
    pub interactive: bool,
    /// Whether the client follows runs it did not start, so the session may
    /// start one by itself when a background process or subagent finishes,
    /// or a question is answered after its turn. A client that only follows
    /// the runs of its own prompts (`vanora -p`, JSON, MCP) leaves those
    /// completions for its next prompt instead.
    pub background_input: bool,
    /// Whether the client can review a request to run a command outside the
    /// sandbox. Without that, the agent offers no sandbox escalation.
    pub sandbox_review: bool,
}

impl Default for SessionFrontend {
    fn default() -> Self {
        Self {
            interactive: true,
            background_input: true,
            sandbox_review: true,
        }
    }
}

/// Verified caller identity attached to one RPC request entering a worker.
#[derive(Clone, Debug)]
pub(crate) struct WorkerRequestAuth {
    pub(crate) author: Option<crate::protocol::MessageAuthor>,
    pub(crate) is_owner: bool,
    /// How the caller's connection encodes messages and session entries in
    /// replies: Vanora's WebSocket form, or Pi's, which `vanora --mode rpc`
    /// writes to its standard output.
    pub(crate) history_format: crate::runtime::session_rpc::SessionHistoryFormat,
}

impl Default for WorkerRequestAuth {
    fn default() -> Self {
        Self {
            author: None,
            is_owner: true,
            history_format: crate::runtime::session_rpc::SessionHistoryFormat::VanoraWebSocket,
        }
    }
}

pub(crate) struct WorkerRpcRequest {
    pub(crate) record: RpcInputRecord,
    pub(crate) response: oneshot::Sender<WorkerReply>,
    pub(crate) host_coordination: Option<HostCoordinationTicket>,
    pub(crate) auth: WorkerRequestAuth,
    pub(crate) submission_ref: Option<String>,
    /// The transport admitted this request as an isolated prompt run, which
    /// owns the transcript alone until it settles.
    pub(crate) isolated: bool,
}

impl WorkerRequest {
    /// Handle a snapshot in the worker's command order, or return the RPC
    /// for the current operation to dispatch.
    pub(crate) fn handle_snapshot(
        self,
        reader: Option<&SessionReadHandle>,
        queue: &AgentQueueHandle,
        events: &SessionEventHub,
        idle_agent: Option<&AgentSession>,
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
                        idle_agent,
                    ));
                }
                None
            }
            Self::SideQuestionSource { reply } => {
                // An idle session may have changed model, prompt, or tools
                // since the last snapshot, so it answers with a fresh one.
                if let Some(agent) = idle_agent
                    && let Ok(source) = agent.side_question_source()
                {
                    events.side_questions.set_source(source);
                }
                let _ = reply.send(
                    events
                        .side_questions
                        .source()
                        .context("side questions are not ready while the session starts"),
                );
                None
            }
            Self::SideQuestionHistory { reply } => {
                let result = reader
                    .context("the session has no saved conversation")
                    .and_then(SessionReadHandle::side_question_history)
                    .map(|mut records| {
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |elapsed| elapsed.as_millis() as u64);
                        records.extend(events.side_questions.unrecorded().into_iter().map(
                            |answer| crate::runtime::SideQuestionRecord {
                                question: answer.question,
                                answer: answer.text,
                                usage: answer.usage,
                                recorded_at_ms: now_ms,
                            },
                        ));
                        records
                    });
                let _ = reply.send(result);
                None
            }
            Self::SideQuestionAnswered => None,
            Self::BashFinished { reply, response } => {
                let _ = response.send(Ok(Some(RpcOutputRecord::Response(reply))));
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
    auth: WorkerRequestAuth,
) -> oneshot::Receiver<WorkerReply> {
    let (response, reply) = oneshot::channel();
    permit.send(WorkerRequest::Rpc(WorkerRpcRequest {
        record,
        response,
        host_coordination,
        auth,
        submission_ref: None,
        isolated: false,
    }));
    reply
}

/// [`enqueue_worker_request`] for capacity reserved by a task that outlives
/// the borrow of the worker's sender.
pub(crate) fn enqueue_owned_worker_request(
    permit: mpsc::OwnedPermit<WorkerRequest>,
    record: RpcInputRecord,
    host_coordination: Option<HostCoordinationTicket>,
    auth: WorkerRequestAuth,
    submission_ref: Option<String>,
    isolated: bool,
) -> oneshot::Receiver<WorkerReply> {
    let (response, reply) = oneshot::channel();
    permit.send(WorkerRequest::Rpc(WorkerRpcRequest {
        record,
        response,
        host_coordination,
        auth,
        submission_ref,
        isolated,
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
    /// Set once shutdown stopped every worker.
    stopped: Arc<watch::Sender<bool>>,
    rpc_request_store: Option<RpcRequestStoreFactory>,
    /// The archive marks every Core of the user shares; see
    /// [`super::rpc_request_store::SessionArchives`].
    session_archives: Option<Arc<super::rpc_request_store::SessionArchives>>,
    model_scope_defaults: Option<Arc<crate::runtime::ScopedModelDefaults>>,
    /// Settled runs and waiting requests for the user's other devices.
    task_reports: Arc<TaskReporter>,
    local_plugins: crate::service::local_plugin::LocalPluginRegistry,
    local_plugin_timers: crate::service::local_plugin::LocalPluginTimers,
    /// Changes whenever [`Self::active_sessions`] does.
    activity_changes: watch::Sender<()>,
}

/// Reports a worker that ended, whatever it was doing.
struct WorkerEnd(watch::Sender<()>);

impl Drop for WorkerEnd {
    fn drop(&mut self) {
        self.0.send_replace(());
    }
}

impl SessionSupervisor {
    pub(crate) fn watch_activity(&self) -> watch::Receiver<()> {
        self.activity_changes.subscribe()
    }

    /// The open sessions that are not idle, in the order of their IDs.
    pub(crate) fn active_sessions(&self) -> Vec<SessionActivity> {
        let mut active = read_lock(&self.sessions)
            .iter()
            .filter(|(_, worker)| !worker.commands.is_closed())
            .filter_map(|(session_id, worker)| {
                let (running, pending_message_count) = worker.events.activity();
                (running || pending_message_count > 0).then(|| SessionActivity {
                    session_id: session_id.to_string(),
                    running,
                    pending_message_count,
                })
            })
            .collect::<Vec<_>>();
        active.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        active
    }

    /// Send this Core's task reports through `sink` from now on.
    pub(crate) fn report_tasks_to(&self, sink: Arc<dyn TaskReportSink>) {
        self.task_reports.install(sink);
    }

    pub(crate) fn local_plugins(&self) -> crate::service::local_plugin::LocalPluginRegistry {
        Arc::clone(&self.local_plugins)
    }

    pub(crate) fn local_plugin_timers(&self) -> crate::service::local_plugin::LocalPluginTimers {
        Arc::clone(&self.local_plugin_timers)
    }

    fn clear_local_plugin_registrations(&self, session_id: SessionId) {
        crate::service::local_plugin::clear_session_registrations(
            &self.local_plugins,
            &self.local_plugin_timers,
            session_id,
        );
    }

    fn clear_all_local_plugin_registrations(&self) {
        crate::service::local_plugin::clear_all_registrations(
            &self.local_plugins,
            &self.local_plugin_timers,
        );
    }

    fn with_rpc_request_store(
        database_path: PathBuf,
        archive_path: PathBuf,
        user_settings: PathBuf,
    ) -> Self {
        Self {
            rpc_request_store: Some(RpcRequestStoreFactory::new(database_path)),
            session_archives: Some(Arc::new(super::rpc_request_store::SessionArchives::new(
                archive_path,
            ))),
            model_scope_defaults: Some(Arc::new(crate::runtime::ScopedModelDefaults::new(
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

    pub(crate) fn core_database(&self, path: &Path) -> Result<super::sync::CoreDatabase> {
        if let Some(factory) = &self.rpc_request_store {
            let store = factory.open()?;
            if store.core().path() == path {
                return Ok(store.core().clone());
            }
        }
        super::sync::CoreDatabase::acquire(path)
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

    /// Serialize opening a persisted session so concurrent peers cannot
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
        self.clear_local_plugin_registrations(session_id);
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
        self.register_worker_as(
            agent,
            session_id,
            reclaim_idle,
            SessionFrontend::default(),
            false,
        )
    }

    /// Start a worker for `agent` under `session_id`, the ID clients address
    /// it by. An unsaved session has no ID of its own, so its embedder picks
    /// one; the session still reports that it has none.
    fn register_worker_as(
        &self,
        mut agent: AgentSession,
        session_id: SessionId,
        reclaim_idle: bool,
        frontend: SessionFrontend,
        in_place_sessions: bool,
    ) -> Result<SessionHandle> {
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
            local_plugins: Arc::clone(&self.local_plugins),
            local_plugin_timers: Arc::clone(&self.local_plugin_timers),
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
        let initial_model_speed = crate::service::session_worker::agent_model_speed(&agent);
        let initial_permission_preset =
            crate::runtime::session_rpc::permissions::rpc_permission_preset(
                agent.permission_preset(),
            );
        let initial_permission = crate::runtime::session_rpc::permissions::rpc_permission_settings(
            agent.permission_axes(),
        );
        let event_tx = SessionEventHub::new(
            persistence,
            initial_model_speed,
            Some(initial_permission_preset),
            Some(initial_permission),
        )?
        .with_activity_changes(self.activity_changes.clone());
        let (shutdown, shutdown_receiver) = watch::channel(false);
        let subagent_runs = agent.subscribe_subagent_runs();
        let computer_use = agent.computer_use_control();
        let browser = agent.enable_browser_control();
        let team = agent.team_membership();
        let multi_user = agent.multi_user_context();
        let redactor = agent.secret_redactor();
        let participants = Arc::new(crate::service::participants::SessionParticipants::new(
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
            browser: browser.clone(),
            team: team.clone(),
            multi_user: Arc::clone(&multi_user),
            redactor: Arc::clone(&redactor),
            participants: Arc::clone(&participants),
            shutdown: shutdown_receiver.clone(),
            in_place_sessions,
        };
        let bash_control = agent.bash_control_handle();
        let end = WorkerEnd(self.activity_changes.clone());
        let worker = run_worker(
            agent,
            command_rx,
            event_tx,
            pending.clone(),
            shutdown_receiver,
            crate::service::session_worker::SessionWorkerOptions {
                operation_gate,
                retirement,
                model_scope_defaults: self.model_scope_defaults.clone(),
                host_coordination: Arc::clone(&host_coordination.available),
                task_reports: Arc::clone(&self.task_reports),
                interactive: frontend.interactive,
                background_input: frontend.background_input,
                sandbox_review: frontend.sandbox_review,
                in_place_sessions,
                requests: command_tx.downgrade(),
            },
        );
        let task = runtime.spawn(async move {
            let _end = end;
            worker.await;
        });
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
                browser,
                shutdown,
                task,
                idle_since: None,
                in_place_sessions,
            },
        );
        Ok(handle)
    }

    /// The open sessions that joined a team. Reading them does not count as
    /// using them, so an idle session can still be retired.
    fn team_members(&self) -> HashMap<SessionId, crate::runtime::JoinedTeam> {
        read_lock(&self.sessions)
            .iter()
            .filter(|(_, worker)| !worker.commands.is_closed())
            .filter_map(|(session_id, worker)| Some((*session_id, worker.team.joined()?)))
            .collect()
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
            browser: worker.browser.clone(),
            team: worker.team.clone(),
            multi_user: Arc::clone(&worker.multi_user),
            redactor: Arc::clone(&worker.redactor),
            participants: Arc::clone(&worker.participants),
            shutdown: worker.shutdown.subscribe(),
            in_place_sessions: worker.in_place_sessions,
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

    /// Count in-process session workers currently executing a turn, tool, compaction, or subagent.
    pub fn busy_session_count(&self) -> usize {
        let mut sessions = write_lock(&self.sessions);
        let finished = sessions
            .iter()
            .filter_map(|(session_id, worker)| worker.task.is_finished().then_some(*session_id))
            .collect::<Vec<_>>();
        for session_id in finished {
            self.retire_finished_worker(&mut sessions, session_id);
        }
        sessions
            .values()
            .filter(|worker| {
                worker.subagent_runs.borrow().iter().any(|run| {
                    matches!(
                        run.status,
                        crate::runtime::BackgroundSubagentStatus::Running
                            | crate::runtime::BackgroundSubagentStatus::Cancelling
                    )
                }) || session_is_busy(
                    worker.queue.status(),
                    worker.events.is_bash_running(),
                    worker.events.is_compacting(),
                )
            })
            .count()
    }

    /// Stop one worker while its caller holds the session's attachment gate.
    async fn stop_session(&self, session_id: SessionId) {
        let worker = write_lock(&self.sessions).remove(&session_id);
        self.clear_local_plugin_registrations(session_id);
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
                            crate::runtime::BackgroundSubagentStatus::Running
                                | crate::runtime::BackgroundSubagentStatus::Cancelling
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
        self.clear_local_plugin_registrations(session_id);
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

    /// Resolves once [`Self::shutdown`] stopped every worker, so a connection
    /// that serves several sessions has none left.
    pub(crate) async fn stopped(&self) {
        let mut stopped = self.stopped.subscribe();
        // The supervisor holds the sender, so the wait ends only with the value.
        let _ = stopped.wait_for(|stopped| *stopped).await;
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
        self.clear_all_local_plugin_registrations();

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
        self.stopped.send_replace(true);
        if let Some(error) = join_error {
            return Err(error).context("join Vanora session worker during shutdown");
        }
        if timed_out {
            bail!("Vanora session workers did not stop within {SESSION_WORKER_SHUTDOWN_GRACE:?}");
        }
        Ok(())
    }
}

/// Workers are opened lazily when a peer attaches. Every worker resumes the
/// selected branch from the same project store; newly created sessions inherit
/// the server's startup provider and tool configuration.
#[derive(Clone)]
pub struct SessionManager(Arc<SessionManagerInner>);

/// The Core behind a [`SessionManager`] handle: its sessions and the configuration they are
/// opened with. A session holds this only weakly, so a worker never keeps the Core, or the
/// database lease it holds, alive.
#[derive(Clone)]
pub struct SessionManagerInner {
    pub(crate) supervisor: SessionSupervisor,
    pub(crate) store: SessionStore,
    config: Arc<RunConfig>,
    refresh_provider_auth: bool,
    /// New sessions take the saved default model, as it is when they open,
    /// rather than the model the server started with.
    follow_default_model: bool,
    /// Sessions in the startup workspace read its resources when they open,
    /// as sessions in any other workspace do, rather than keeping the ones
    /// the server was configured with.
    live_startup_resources: bool,
    prompt_templates: Arc<PromptTemplates>,
    skills: Arc<SkillCatalog>,
    plugins: Arc<crate::runtime::plugins::PluginManager>,
    session_defaults: SessionDefaults,
    settings: Arc<VanoraSettings>,
    workspace_resource_options: WorkspaceResourceOptions,
    launcher: Option<SessionLauncher>,
    /// Keeps a workspace's trust as it is while a session opens. Sessions open
    /// beside each other, as one can wait long for a sign-in to be renewed.
    workspace_gate: Arc<AsyncRwLock<()>>,
}

/// Builds a conversation's run configuration and resource options from the
/// `vanora serve` options a terminal would otherwise start a Core of its own
/// with, so options that configure a whole Core, such as `--api-key` or
/// `--plugin`, apply to the conversations that terminal opens in the shared
/// one. The arguments are the options and the conversation's workspace.
pub type SessionLauncher = Arc<
    dyn Fn(
            Vec<String>,
            PathBuf,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<SessionLaunch>> + Send>>
        + Send
        + Sync,
>;

/// What a [`SessionLauncher`] builds for one conversation.
pub struct SessionLaunch {
    pub config: RunConfig,
    pub resource_options: WorkspaceResourceOptions,
}

fn user_data_directory() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".vanora")
}

fn host_task_sandbox_ceiling(mode: SandboxMode) -> SandboxMode {
    // Preserve the existing read-only ceiling for delegated Windows and macOS tasks.
    if cfg!(any(windows, target_os = "macos"))
        || crate::runtime::OS_SANDBOX_DISABLED
        || mode == SandboxMode::ReadOnly
    {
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
            agent.set_permission_axes(crate::runtime::permissions::PermissionAxes {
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
        !crate::runtime::OS_SANDBOX_DISABLED
    }

    fn execute(&self, _request: ToolCommandRequest) -> ToolCommandFuture<'_, ToolCommandOutput> {
        Box::pin(async move { bail!("{}", self.sandbox_refusal().unwrap_or_default()) })
    }
}

impl std::ops::Deref for SessionManager {
    type Target = SessionManagerInner;

    fn deref(&self) -> &SessionManagerInner {
        &self.0
    }
}

impl std::ops::DerefMut for SessionManager {
    /// A handle another reference shares is copied first, as a clone of the manager once was,
    /// so changing one handle's options leaves the others as they were.
    fn deref_mut(&mut self) -> &mut SessionManagerInner {
        Arc::make_mut(&mut self.0)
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
        Self(Arc::new(SessionManagerInner {
            supervisor: SessionSupervisor::with_rpc_request_store(
                crate::runtime::storage::state::path(&database_directory),
                crate::runtime::storage::state::path(&user_config_dir),
                user_config_dir.join("settings.json"),
            ),
            store,
            config: Arc::new(config),
            refresh_provider_auth: false,
            follow_default_model: false,
            live_startup_resources: false,
            prompt_templates,
            skills,
            plugins: crate::runtime::plugins::global_plugins()
                .unwrap_or_else(|| Arc::new(crate::runtime::plugins::PluginManager::empty())),
            session_defaults: SessionDefaults::default(),
            settings,
            workspace_resource_options: WorkspaceResourceOptions::new(user_config_dir),
            launcher: None,
            workspace_gate: Arc::new(AsyncRwLock::new(())),
        }))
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

    /// Open new sessions on the saved `defaultModel` of their workspace, read
    /// when each opens. A shared Core started without a model choice outlives
    /// the terminals using it, so a default the user saved since applies to
    /// their next conversation.
    pub fn with_live_default_model(mut self) -> Self {
        self.follow_default_model = true;
        self
    }

    /// Read the startup workspace's settings, MCP servers, plugins and
    /// catalogs when a session opens there, through the workspace resource
    /// options, instead of keeping the resources this manager was built
    /// with. A shared Core outlives the terminals that use it, so what a user
    /// changed since it started applies to their next conversation, as it did
    /// when each terminal ran its own sessions.
    pub fn with_live_startup_resources(mut self) -> Self {
        self.live_startup_resources = true;
        self
    }

    /// Let the owner open conversations with launch options; see
    /// [`SessionLauncher`].
    pub fn with_session_launcher(mut self, launcher: SessionLauncher) -> Self {
        self.launcher = Some(launcher);
        self
    }

    /// Configure resource discovery for scoped workspaces and session reloads.
    pub fn with_workspace_resource_options(mut self, options: WorkspaceResourceOptions) -> Self {
        self.workspace_resource_options = options;
        self
    }

    /// Attach an explicit plugin manager to this server instance.
    pub fn with_plugins(mut self, plugins: Arc<crate::runtime::plugins::PluginManager>) -> Self {
        self.plugins = plugins;
        self
    }

    /// Return the server's plugin manager.
    pub fn plugins(&self) -> &Arc<crate::runtime::plugins::PluginManager> {
        &self.plugins
    }

    pub(crate) async fn reload_plugins(&self) -> Vec<crate::runtime::plugins::PluginError> {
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

        let load_config = crate::runtime::plugins::PluginLoadConfig {
            workspace: self.default_workspace(),
            user_config_dir: &self.workspace_resource_options.user_config_dir,
            settings: &settings,
            cli_plugins,
            workspace_trusted,
            trust_project: self
                .workspace_resource_options
                .trusts_project_plugins(&settings),
        };
        self.plugins.reload_from_config(&load_config).await
    }

    pub(crate) fn plugin_trust_settings_path(&self) -> PathBuf {
        self.workspace_resource_options
            .user_config_dir
            .join("settings.json")
    }

    pub(crate) fn user_config_dir(&self) -> &Path {
        &self.workspace_resource_options.user_config_dir
    }

    pub(crate) fn default_workspace(&self) -> &Path {
        &self.config.tool_dir
    }

    /// The permissions of a session that does not choose its own.
    pub(crate) fn default_permission_axes(&self) -> crate::runtime::permissions::PermissionAxes {
        crate::runtime::permission_axes_for_config(&self.config)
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
            let _change = sessions.workspace_gate.write().await;
            let trust = sessions.workspace_trust_store();
            let changed = tokio::task::spawn_blocking(move || {
                let previous = trust.status(&reviewed)?;
                // A redirected path must receive a new review.
                if !spells_resolved_workspace(&reviewed, &previous.workspace) {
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
        let startup = same_workspace(self.default_workspace(), workspace);
        if startup
            && !self.live_startup_resources
            && decision
                .trusted
                .is_none_or(|trusted| trusted == self.config.workspace_trusted)
        {
            // The startup workspace already has the resources this manager
            // was built with.
            return Ok(None);
        }
        // A workspace reads its settings, MCP servers, plugins and catalogs
        // when a session opens there (see `with_live_startup_resources` for
        // the startup one). The options keep what the Core was started with,
        // such as `--plugin` or `--no-plugins`. The startup workspace keeps
        // the trust the Core was started with until the user reviews it, as
        // `--trust-project` decides it for that run without saving a
        // decision.
        let trusted = match decision.trusted {
            None if startup => self.config.workspace_trusted,
            _ => decision.allows_project_resources(),
        };
        self.workspace_resource_options
            .load_with_trust(workspace, trusted)
            .await
            .map(Some)
    }

    async fn scoped_workspace_resources_for_cwd(
        &self,
        cwd: Option<&Path>,
    ) -> Result<Option<WorkspaceSessionResources>> {
        self.workspace_resources(cwd.unwrap_or(self.default_workspace()))
            .await
    }

    fn base_run_config(&self) -> RunConfig {
        let mut config = self.config.as_ref().clone();
        if let Some(user_dir) = config.agent_user_dir.parent()
            && let Ok(Some(enabled)) =
                crate::runtime::image_auto_resize_default_at(&user_dir.join("settings.json"))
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
            if crate::runtime::is_signed_out_model(config.provider.id(), &config.model) {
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
        if self.follow_default_model
            && !signed_in
            && let Some((provider, model)) = saved_default_model(settings, &config)
        {
            config = config.with_preferred_model(&provider, &model).await?;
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
        // The session opens its teammates through the Core that runs it, which it holds weakly.
        let inner = Arc::downgrade(&self.0);
        let creator: std::sync::Weak<dyn crate::runtime::TeamMemberCreator> = inner;
        agent.team_membership().set_creator(creator);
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

    /// Serve a session that its embedder built, such as the conversation of a
    /// headless `vanora` run, which configures it from its own options before
    /// handing it to the Core it runs in. Its resources stay the ones the
    /// embedder installed, and the worker stays while the Core runs.
    ///
    /// The session is served under a new ID that addresses it only here: its
    /// conversation can change in place (`new_session`, `fork`, `clone`), and
    /// an unsaved one (`--no-session`) has no ID of its own. It still reports
    /// the ID of the conversation it holds, if any. `frontend` says how its
    /// client answers it.
    pub fn register_session(
        &self,
        agent: AgentSession,
        frontend: SessionFrontend,
    ) -> Result<SessionHandle> {
        self.supervisor.ensure_rpc_request_store()?;
        let inner = Arc::downgrade(&self.0);
        let creator: std::sync::Weak<dyn crate::runtime::TeamMemberCreator> = inner;
        agent.team_membership().set_creator(creator);
        self.supervisor
            .register_worker_as(agent, SessionId::new(), false, frontend, true)
    }

    /// Stop serving a session its embedder registered: its run ends, its
    /// plugins shut down, and its conversation is released.
    pub async fn close_session(&self, session_id: SessionId) {
        self.supervisor.stop_session(session_id).await;
    }

    /// Stop all in-process session workers before shutting down the server.
    pub async fn shutdown_workers(&self) -> Result<()> {
        self.supervisor.shutdown().await
    }

    /// Count live session workers currently executing a turn, command, compaction, or subagent.
    pub fn busy_session_count(&self) -> usize {
        self.supervisor.busy_session_count()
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
    pub(crate) async fn lock_workspace_gate(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.workspace_gate.read().await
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
        workspace_guard: &tokio::sync::RwLockReadGuard<'_, ()>,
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
        let change = self.workspace_gate.read().await;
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
        _workspace_guard: &tokio::sync::RwLockReadGuard<'_, ()>,
        session_id: SessionId,
        workspace: &Path,
        parent_session: Option<&str>,
    ) -> Result<SessionHandle> {
        self.start_workspace_worker(session_id, workspace, parent_session, false)
            .await
    }

    /// Start a session in one of `project`'s directories. The session binds
    /// the Project: its file tools and shell reach every Project directory
    /// that exists, and its shell commands start with the Project's
    /// environment. The named directory is where commands start and relative
    /// paths resolve; the other directories keep their own session stores.
    pub(crate) async fn create_project_session(
        &self,
        session_id: SessionId,
        project: &crate::runtime::projects::Project,
        directory: &Path,
    ) -> Result<SessionHandle> {
        anyhow::ensure!(
            project.directories.iter().any(|member| member == directory),
            "directory {} does not belong to project {}",
            directory.display(),
            project.name
        );
        let _change = self.workspace_gate.read().await;
        let resources = self.workspace_resources(directory).await?;
        let mut start = self
            .start_config(self.workspace_run_config(directory), resources.as_ref())
            .await?;
        start.runtime.project = Some(project.clone());
        let agent =
            AgentSession::create_with_parent_and_id(start, self.store.clone(), None, session_id)?;
        match resources {
            Some(resources) => self.register_worker(agent, true, Some(resources)),
            None => self.register(agent),
        }
    }
    /// Start a session in `workspace`. `save_now` writes its file before the worker starts, for
    /// a session that has to be found again before it has its first message; a start that then
    /// fails takes the file with it.
    async fn start_workspace_worker(
        &self,
        session_id: SessionId,
        workspace: &Path,
        parent_session: Option<&str>,
        save_now: bool,
    ) -> Result<SessionHandle> {
        let resources = self.workspace_resources(workspace).await?;
        let config = self
            .start_config(self.workspace_run_config(workspace), resources.as_ref())
            .await?;
        let agent = AgentSession::create_with_parent_and_id(
            config,
            self.store.clone(),
            parent_session,
            session_id,
        )?;
        if save_now {
            agent.save_pending_session()?;
        }
        let started = match resources {
            Some(resources) => self.register_worker(agent, true, Some(resources)),
            None => self.register(agent),
        };
        if started.is_err() && save_now {
            let _ = self.store.delete_session(session_id);
        }
        started
    }

    /// Open the teammate `request` asks for: a new saved conversation in its workspace, joined
    /// to the team its creator is in. The team's own directory is what the teammate joins, so a
    /// team that spans workspaces takes it in as well.
    async fn create_team_member(
        &self,
        request: crate::runtime::TeamMemberRequest,
    ) -> Result<String> {
        let creator: SessionId = request
            .creator
            .parse()
            .context("a teammate is created for an identified session")?;
        let handle = self
            .supervisor
            .get(creator)
            .context("the session that creates a teammate is not open in this Core")?;
        let (team, root) = handle
            .team
            .current(&request.creator)
            .context("join a team before creating a teammate")?;
        let open = handle.team.open_members(&request.creator)?;
        ensure!(
            open < crate::runtime::MAX_OPEN_MEMBERS,
            "the team already has {open} members open; close one before creating another"
        );
        if let Some(name) = &request.name {
            ensure!(
                !handle.team.member_named(&request.creator, name)?,
                "a member of the team is already named {name:?}"
            );
        }
        // The workspace gate keeps a change of trust from racing the teammate's start.
        let _change = self.workspace_gate.read().await;
        let workspace = match &request.workspace {
            // A relative directory is the creator's, not the Core's, and it is the real one.
            Some(workspace) => {
                let workspace =
                    dunce::canonicalize(handle.session_reader.working_directory().join(workspace))
                        .with_context(|| {
                            format!("locate the teammate's workspace {}", workspace.display())
                        })?;
                ensure!(
                    workspace.is_dir(),
                    "the teammate's workspace {} is not a directory",
                    workspace.display()
                );
                workspace
            }
            None => handle.session_reader.working_directory().to_path_buf(),
        };
        let member = self
            .start_workspace_worker(SessionId::new(), &workspace, Some(&request.creator), true)
            .await?;
        let member_id = member.session_id();
        // The name goes in before the teammate joins, so it is how the team reads it from the
        // start. One that cannot be set leaves a member that is known by its ID.
        if let Some(name) = &request.name
            && let Err(error) = member.set_session_name(name).await
        {
            log::warn!("vanora: could not name the new teammate {member_id}: {error:#}");
        }
        if let Err(error) = member
            .team
            .join_team_at(&member_id.to_string(), &team, &root)
        {
            self.supervisor.stop_session(member_id).await;
            let _ = self.store.delete_session(member_id);
            return Err(error);
        }
        Ok(member_id.to_string())
    }

    /// Start a conversation in `workspace` configured by `launch`, the options
    /// a terminal would otherwise start a Core of its own with. The launch
    /// decides the model and its credentials, so the saved default does not
    /// replace them; the conversation keeps its own resource options when it
    /// reloads them.
    pub(crate) async fn create_launched_session(
        &self,
        session_id: SessionId,
        workspace: &Path,
        launch: Vec<String>,
    ) -> Result<SessionHandle> {
        let launcher = self
            .launcher
            .clone()
            .context("this Core cannot open a conversation with launch options")?;
        let SessionLaunch {
            mut config,
            resource_options,
        } = launcher(launch, workspace.to_path_buf()).await?;
        let _change = self.workspace_gate.read().await;
        let trusted = self
            .workspace_trust_store()
            .status(workspace)?
            .allows_project_resources();
        let resources = resource_options.load_with_trust(workspace, trusted).await?;
        resources.configure(&mut config);
        let defaults = resources
            .settings
            .session_defaults_for_model(config.provider.id(), &config.model);
        self.supervisor.ensure_rpc_request_store()?;
        let mut agent = AgentSession::create_with_parent_and_id(
            config.with_session_defaults(defaults),
            self.store.clone(),
            None,
            session_id,
        )?;
        resources.install(&mut agent);
        agent.set_workspace_resource_options(resource_options);
        self.supervisor.register_worker(agent, true)
    }

    /// Open a saved conversation in `workspace` rather than the folder it
    /// recorded, as `vanora --resume ID --tool-dir DIR` did when the terminal
    /// ran its sessions itself: the way to go on with one whose folder moved.
    /// A conversation a client already has open keeps its folder.
    pub(crate) async fn reopen_session_in(
        &self,
        session_id: SessionId,
        workspace: &Path,
    ) -> std::result::Result<SessionHandle, SessionAccessError> {
        let _change = Arc::clone(&self.workspace_gate).read_owned().await;
        let _attach = self.supervisor.attach_gate(session_id).lock_owned().await;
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
        let index = self.store.load_index(session_id)?;
        let resources = self
            .workspace_resources(workspace)
            .await
            .map_err(SessionAccessError::Failed)?;
        let mut base = self.workspace_run_config(workspace);
        base.thinking_selection = ThinkingSelection::Unspecified;
        let mut config = crate::runtime::restore_session_run_config_indexed_with_auth(
            &base,
            &self.store,
            &index,
            self.refresh_provider_auth,
        )
        .await
        .map_err(SessionAccessError::Failed)?;
        config.tool_dir = workspace.to_path_buf();
        config.agent_project_dir = workspace.join(".vanora/agents");
        if let Some(resources) = &resources {
            resources.configure(&mut config);
        }
        self.supervisor
            .ensure_rpc_request_store()
            .map_err(SessionAccessError::Failed)?;
        let agent = AgentSession::resume_with_tool_dir(config, self.store.clone(), session_id)
            .map_err(SessionAccessError::Failed)?;
        self.register_worker(agent, true, resources)
            .map_err(SessionAccessError::Failed)
    }

    /// Reopen a saved conversation with owner launch options such as a
    /// session-scoped desktop plugin, preserving the saved conversation's
    /// model and settings while installing the launch resources.
    pub(crate) async fn reopen_session_in_with_launch(
        &self,
        session_id: SessionId,
        workspace: &Path,
        launch: Vec<String>,
    ) -> std::result::Result<SessionHandle, SessionAccessError> {
        if launch.is_empty() {
            return self.reopen_session_in(session_id, workspace).await;
        }
        let _change = Arc::clone(&self.workspace_gate).read_owned().await;
        let _attach = self.supervisor.attach_gate(session_id).lock_owned().await;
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
        let launcher = self
            .launcher
            .clone()
            .context("this Core cannot open a conversation with launch options")
            .map_err(SessionAccessError::Failed)?;
        let SessionLaunch {
            config: launch_config,
            resource_options,
        } = launcher(launch, workspace.to_path_buf())
            .await
            .map_err(SessionAccessError::Failed)?;
        let index = self.store.load_index(session_id)?;
        let decision = self
            .workspace_trust_store()
            .status(workspace)
            .map_err(SessionAccessError::Failed)?;
        let startup = same_workspace(self.default_workspace(), workspace);
        let trusted = match decision.trusted {
            None if startup => self.config.workspace_trusted,
            _ => decision.allows_project_resources(),
        };
        let resources = resource_options
            .load_with_trust(workspace, trusted)
            .await
            .map_err(SessionAccessError::Failed)?;
        let mut base = launch_config;
        base.thinking_selection = ThinkingSelection::Unspecified;
        base.tool_dir = workspace.to_path_buf();
        base.agent_project_dir = workspace.join(".vanora/agents");
        let mut config = crate::runtime::restore_session_run_config_indexed_with_auth(
            &base,
            &self.store,
            &index,
            self.refresh_provider_auth,
        )
        .await
        .map_err(SessionAccessError::Failed)?;
        config.tool_dir = workspace.to_path_buf();
        config.agent_project_dir = workspace.join(".vanora/agents");
        resources.configure(&mut config);
        self.supervisor
            .ensure_rpc_request_store()
            .map_err(SessionAccessError::Failed)?;
        let mut agent = AgentSession::resume_with_tool_dir(config, self.store.clone(), session_id)
            .map_err(SessionAccessError::Failed)?;
        resources.install(&mut agent);
        agent.set_workspace_resource_options(resource_options);
        self.supervisor
            .register_worker(agent, true)
            .map_err(SessionAccessError::Failed)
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
        let config = self.start_config(runtime, Some(&resources)).await?;
        let config = if task.request.execution.is_none() {
            config.with_managed_host_checkout(Path::new(&task.checkout))
        } else {
            config.with_host_task_checkout(Path::new(&task.checkout))
        };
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
        if self.archived_at(id)?.is_some() {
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
        let change = self.workspace_gate.read().await;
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
        _workspace_guard: &tokio::sync::RwLockReadGuard<'_, ()>,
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
            .scoped_workspace_resources_for_cwd(source.cwd())
            .await
            .map_err(ForkSessionError::Failed)?;
        let mut base = self.base_run_config();
        if let Some(resources) = &resources {
            resources.configure(&mut base);
        }
        let (config, initial_entry) = crate::runtime::prepare_session_fork_with_auth(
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
        let archived = self.session_archives()?.archived_sessions()?;
        let mut members = self.supervisor.team_members();
        // A session's team outlasts the worker that had it open, so the teams of the sessions
        // this process does not have open come from the shared registry.
        let mut places = match crate::runtime::memberships(&self.config.agent_user_dir) {
            Ok(places) => places
                .into_iter()
                .map(|place| (place.session_id.clone(), place))
                .collect::<HashMap<_, _>>(),
            Err(error) => {
                eprintln!("vanora: could not read team memberships: {error:#}");
                HashMap::new()
            }
        };
        if let Some((workspace, _)) = workspace {
            // A team can span linked worktrees and repositories. Its members
            // belong together in the list of any workspace that one works in.
            let teams = members
                .values()
                .filter(|joined| {
                    joined
                        .session
                        .workspace
                        .as_deref()
                        .is_some_and(|path| same_workspace(Path::new(path), workspace))
                })
                .map(|joined| joined.root.clone())
                .collect::<HashSet<_>>();
            members.retain(|_, joined| teams.contains(&joined.root));
            let mut team_keys = teams
                .iter()
                .filter_map(|root| root.file_name().and_then(std::ffi::OsStr::to_str))
                .map(str::to_owned)
                .collect::<HashSet<_>>();
            // The workspace's own team is this list's even while none of its members is open
            // here, as a member that closed is still a member.
            team_keys.extend(crate::runtime::workspace_team_key(
                &self.config.agent_user_dir,
                workspace,
            ));
            places.retain(|_, place| {
                team_keys.contains(&place.key)
                    || place
                        .workspace
                        .as_deref()
                        .is_some_and(|path| same_workspace(Path::new(path), workspace))
            });
        }
        let mut summaries = Vec::new();
        for session_id in self.store.list_session_ids()? {
            let member = members.remove(&session_id);
            let place = places.remove(&session_id.to_string());
            let archived_at_ms = archived.get(&session_id).copied();
            if archived_only != archived_at_ms.is_some() {
                continue;
            }
            // A summary validates the session like a load but skips entry
            // payloads, so listing long sessions stays cheap.
            let workspace = workspace
                .map(|(path, _)| path)
                .filter(|_| member.is_none() && place.is_none());
            if let Some(mut summary) = self.read_list_summary(session_id, archived_at_ms, workspace)
            {
                summary.team = member
                    .map(|joined| joined.team)
                    .or_else(|| place.map(|place| place.team));
                summaries.push(summary);
            }
        }
        if !archived_only {
            // A session is saved with its first message. A teammate that waits
            // for work has none, and would otherwise be missing here.
            summaries.extend(
                members
                    .into_iter()
                    .map(|(session_id, joined)| unsaved_member_item(session_id, joined)),
            );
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

    pub(crate) fn session_archives(
        &self,
    ) -> Result<Arc<super::rpc_request_store::SessionArchives>> {
        self.supervisor
            .session_archives
            .clone()
            .context("server session manager requires a runtime database")
    }

    pub(crate) fn archived_at(&self, session_id: SessionId) -> Result<Option<u64>> {
        self.session_archives()?.archived_at(session_id)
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
                .session_archives()
                .map_err(SessionAccessError::Failed)?;
            // The archive flag lives in the user's state database, not in the
            // session file, so the session store cannot see this change.
            if archived {
                let archived_at = store
                    .archive_session(session_id)
                    .map_err(SessionAccessError::Failed)?;
                sessions.store.note_list_change();
                sessions.supervisor.stop_session(session_id).await;
                Ok(Some(archived_at))
            } else {
                store
                    .restore_session(session_id)
                    .map_err(SessionAccessError::Failed)?;
                sessions.store.note_list_change();
                Ok(None)
            }
        })
        .await
        .context("join session archive transition")
        .map_err(SessionAccessError::Failed)?
    }

    /// Validate the replacement with the same provider credentials used by
    /// cold attachment. A running session must use the live set_model RPC.
    pub(crate) async fn change_saved_model(
        &self,
        id: SessionId,
        expected_leaf: Option<EntryId>,
        provider: String,
        model_id: String,
        grants: Arc<SessionGrantStore>,
        principal: &AuthenticatedPrincipal,
    ) -> std::result::Result<(), ChangeSavedModelError> {
        let selection = crate::runtime::PersistedModelSelection {
            provider: provider.clone(),
            model_id: model_id.clone(),
            api: None,
            from_model_change: true,
        };
        crate::runtime::run_config_for_selection(
            &self.base_run_config(),
            selection,
            self.refresh_provider_auth,
        )
        .await
        .map_err(|_| ChangeSavedModelError::ModelUnavailable)?;
        let gate = self.supervisor.attach_gate(id).lock_owned().await;
        recheck_session_access(principal, id, &grants).map_err(ChangeSavedModelError::Recheck)?;
        self.ensure_not_archived(id)
            .map_err(ChangeSavedModelError::Session)?;
        if self.supervisor.get(id).is_some() {
            return Err(ChangeSavedModelError::Session(SessionAccessError::InUse(
                id,
            )));
        }
        let store = self.store.clone();
        // Keep the attachment gate until the write finishes even if the phone disconnects.
        let changed = tokio::task::spawn_blocking(move || {
            let _gate = gate;
            store.change_saved_model(
                id,
                expected_leaf,
                json!({"provider": provider, "modelId": model_id}),
            )
        })
        .await
        .map_err(|_| ChangeSavedModelError::Interrupted)?
        .map_err(|error| {
            ChangeSavedModelError::Session(match error {
                SessionError::WriterBusy(_) => SessionAccessError::InUse(id),
                other => other.into(),
            })
        })?;
        if !changed {
            return Err(ChangeSavedModelError::BranchChanged);
        }
        Ok(())
    }

    /// Reject work on a saved session that was archived.
    pub(crate) fn ensure_not_archived(
        &self,
        session_id: SessionId,
    ) -> std::result::Result<(), SessionAccessError> {
        match self.archived_at(session_id) {
            Ok(None) => Ok(()),
            Ok(Some(_)) => Err(SessionAccessError::Archived(session_id)),
            Err(error) => Err(SessionAccessError::Failed(error)),
        }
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

    /// Delete a persisted session after all its peers have detached.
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
            // The attach gate prevents new peers. A detached worker may
            // still be busy and must finish before its file can be deleted.
            let stopped_live = sessions.supervisor.stop_closed_session(session_id).await?;
            let store = sessions.store.clone();
            let runtime = sessions
                .runtime_store()
                .map_err(SessionAccessError::Failed)?;
            let agent_user_dir = sessions.config.agent_user_dir.clone();
            tokio::task::spawn_blocking(move || {
                let persisted = match store.session_summary(session_id) {
                    Ok(_) => true,
                    Err(crate::runtime::SessionError::SessionNotFound(_)) if stopped_live => false,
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
                // The session can never be opened again, so it leaves its team for good. The
                // deletion stands even when the team cannot be reached.
                if let Err(error) = crate::runtime::forget(&agent_user_dir, &session_id.to_string())
                {
                    eprintln!(
                        "vanora: could not remove the deleted session from its team: {error:#}"
                    );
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
        let change = Arc::clone(&self.workspace_gate).read_owned().await;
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

        // Loading the compact byte-offset index validates the file and primes
        // the store's index cache without materializing a full JSON DOM.
        let gates = (change, attach);
        let (index, _gates) = match (self.store.load_index(session_id), legacy_grants) {
            (Err(SessionError::SessionNotFound(_)), Some(grants)) => {
                let sessions = self.clone();
                tokio::task::spawn_blocking(move || {
                    let index = sessions.recover_legacy_session(session_id, &grants)?;
                    Ok::<_, SessionAccessError>((index, gates))
                })
                .await
                .context("join legacy session recovery")
                .map_err(SessionAccessError::Failed)??
            }
            (result, _) => (result?, gates),
        };

        let reclaim_idle = config_override.is_none();
        let resources = self
            .scoped_workspace_resources_for_cwd(index.cwd())
            .await
            .map_err(SessionAccessError::Failed)?;
        let mut config = match config_override {
            Some(config) => config,
            None => {
                // Startup thinking selection configures new sessions. An
                // existing branch restores its persisted selection instead of
                // appending an override entry when a peer reopens it.
                let mut base = self.base_run_config();
                base.thinking_selection = ThinkingSelection::Unspecified;
                crate::runtime::restore_session_run_config_indexed_with_auth(
                    &base,
                    &self.store,
                    &index,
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

/// The provider and model a `defaultModel` setting names: `provider/model`,
/// or a model ID of `defaultProvider` or else of the session's provider.
fn saved_default_model(settings: &VanoraSettings, config: &RunConfig) -> Option<(String, String)> {
    let value = settings.default_model.as_deref()?.trim();
    if value.is_empty() {
        return None;
    }
    // The provider is the part before the first slash; model IDs may contain more.
    match value.split_once('/') {
        Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
            Some((provider.to_owned(), model.to_owned()))
        }
        Some(_) => None,
        None => Some((
            settings
                .default_provider
                .clone()
                .unwrap_or_else(|| config.provider.id().to_owned()),
            value.to_owned(),
        )),
    }
}

fn session_list_item(
    summary: crate::runtime::SessionSummary,
    archived_at_ms: Option<u64>,
) -> SessionListItem {
    SessionListItem {
        session_id: summary.id.to_string(),
        created_at_ms: summary.created_at_ms,
        session_name: summary.display_name,
        last_message_at_ms: summary.last_message_at_ms,
        first_message_preview: summary.first_message_preview,
        // Imported session metadata can contain a local file path. Only
        // publish parent IDs that a remote peer can actually resolve.
        parent_session: summary
            .parent_session
            .and_then(|parent| parent.parse::<SessionId>().ok())
            .map(|parent| parent.to_string()),
        entry_count: summary.entry_count,
        active_leaf: summary.active_leaf.map(|entry_id| entry_id.to_string()),
        archived_at_ms,
        cwd: summary.cwd.as_deref().map(plain_path),
        team: None,
    }
}

/// The list entry of an open team session that has not saved anything yet.
fn unsaved_member_item(
    session_id: SessionId,
    joined: crate::runtime::JoinedTeam,
) -> SessionListItem {
    SessionListItem {
        session_id: session_id.to_string(),
        created_at_ms: joined.session.updated_at.saturating_mul(1_000),
        session_name: joined.session.name,
        last_message_at_ms: None,
        first_message_preview: joined.session.title,
        parent_session: None,
        entry_count: 0,
        active_leaf: None,
        archived_at_ms: None,
        cwd: joined.session.workspace.as_deref().map(plain_path),
        team: Some(joined.team),
    }
}

/// A folder as clients spell it. On Windows, sessions record theirs with the
/// `\\?\` prefix, which compares unequal to the same folder without it.
fn plain_path(path: &str) -> String {
    dunce::simplified(Path::new(path))
        .to_string_lossy()
        .into_owned()
}

/// The public, credential-free subset of a Pi-compatible model record.
///
/// Remote peers need these fields to display and select models. Endpoint
/// configuration, headers, compatibility hooks, and provider credentials stay
/// on the server.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerModelInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    rank: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    fast_description: Option<String>,
}

impl From<ModelRecord> for ServerModelInfo {
    fn from(model: ModelRecord) -> Self {
        Self {
            supports_fast: model.supports_fast(),
            fast_description: model.fast_description().map(str::to_owned),
            rank: (model.rank() != 0).then(|| model.rank()),
            label: model.label().map(str::to_owned),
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

/// Why a closed session's model could not be changed.
#[derive(Debug)]
pub(crate) enum ChangeSavedModelError {
    /// This Core cannot configure the requested provider and model.
    ModelUnavailable,
    /// The caller lost its access while the change waited.
    Recheck(RecheckError),
    /// The session is archived, open or unreadable.
    Session(SessionAccessError),
    /// The conversation moved on from the leaf the caller chose the model for.
    BranchChanged,
    /// The write was interrupted.
    Interrupted,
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

/// The Core as the thing that opens the teammates its sessions ask for, reached through the
/// weak reference a session holds.
impl crate::runtime::TeamMemberCreator for SessionManagerInner {
    fn create_member(
        self: Arc<Self>,
        request: crate::runtime::TeamMemberRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send>> {
        Box::pin(async move { SessionManager(self).create_team_member(request).await })
    }
}

/// A peer attachment to one server-owned session worker.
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
    pub(crate) subagent_runs: watch::Receiver<Vec<crate::runtime::BackgroundSubagentSnapshot>>,
    pub(crate) computer_use: ComputerUseControl,
    pub(crate) browser: crate::runtime::BrowserControl,
    pub(crate) team: crate::runtime::TeamMembership,
    pub(crate) multi_user: Arc<crate::runtime::MultiUserContext>,
    pub(crate) redactor: Arc<crate::runtime::SecretRedactor>,
    pub(crate) participants: Arc<crate::service::participants::SessionParticipants>,
    pub(crate) shutdown: watch::Receiver<bool>,
    /// Whether `new_session`, `fork` and `clone` replace the conversation in
    /// the worker instead of moving the connection to another session.
    pub(crate) in_place_sessions: bool,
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
        completion: crate::protocol::host_task::HostTaskCompletion,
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
            // snapshot so peers clear stale requests before rebuilding it.
            records.push_back(cursor_control_event(
                replay.cursor,
                "server_resync_required",
            ));
        } else {
            // The run's output comes first, so a request about one of its
            // tools follows that tool's card.
            records.extend(
                std::mem::take(&mut replay.active_run)
                    .into_iter()
                    .map(|event| PublishedSessionEvent {
                        cursor: None,
                        replayed: false,
                        record: PublishedRecord::Event(event),
                    }),
            );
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
            WorkerRequestAuth::default(),
        ))
        .await
        .map_err(anyhow::Error::msg)
    }

    /// Capture state, history, and the event cursor at one point in the worker.
    pub async fn snapshot(&self) -> Result<SessionSnapshotResponse> {
        self.snapshot_with_history_limit(None).await
    }

    /// What a side question (`/btw`) on this conversation asks with.
    pub(crate) async fn side_question_source(
        &self,
    ) -> Result<Arc<crate::runtime::SideQuestionSource>> {
        let (reply, source) = oneshot::channel();
        self.commands
            .send(WorkerRequest::SideQuestionSource { reply })
            .await
            .context("session worker is no longer available")?;
        source
            .await
            .context("session worker dropped the side question request")?
    }

    /// Keep a side question's answer with the conversation, so it counts
    /// toward the session's spend and stays in `/btw`'s history.
    pub(crate) fn record_side_question(&self, answer: crate::runtime::SideAnswer) {
        self.events.side_questions.push_answer(answer);
        // A full queue means the worker is busy and records the answer after
        // the request it handles next.
        let _ = self.commands.try_send(WorkerRequest::SideQuestionAnswered);
    }

    /// The side questions this conversation kept, oldest first.
    pub(crate) async fn side_question_history(
        &self,
    ) -> Result<Vec<crate::runtime::SideQuestionRecord>> {
        let (reply, history) = oneshot::channel();
        self.commands
            .send(WorkerRequest::SideQuestionHistory { reply })
            .await
            .context("session worker is no longer available")?;
        history
            .await
            .context("session worker dropped the side question history request")?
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
use crate::runtime;
#[cfg(test)]
#[path = "../../tests/server/common/mod.rs"]
pub(crate) mod test_config;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::State, http::header, response::IntoResponse, routing::post};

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

    #[tokio::test]
    async fn a_session_that_joined_a_team_is_listed_before_its_first_message() {
        // A teammate opened with `/new` and `/team join` waits for work and has
        // nothing saved. It could only be found from the terminal it was opened in.
        let directory = tempfile::tempdir().expect("test directory");
        let workspace = resolve_workspace(directory.path()).expect("workspace");
        let manager = SessionManager::with_prompt_resources_at(
            SessionStore::project(&workspace),
            workspace.clone(),
            test_config::test_config(&workspace, "gpt-4o-mini", ThinkingSelection::Unspecified),
            Arc::new(PromptTemplates::default()),
            Arc::new(SkillCatalog::default()),
        );
        let draft = manager.create_session().expect("open a draft");
        let teammate = manager.create_session().expect("open a teammate");
        let id = teammate.session_id();
        teammate
            .team
            .join(&id.to_string(), Some("Release crew"))
            .expect("join");

        let listed = manager.session_summaries().expect("list sessions");
        assert_eq!(listed.len(), 1, "a draft outside a team stays out");
        assert_eq!(listed[0].session_id, id.to_string());
        assert_eq!(listed[0].team.as_deref(), Some("Release crew"));
        // Clients compare the folder with the one they show, so it has to be
        // spelled the way the Core reports folders everywhere else.
        assert_eq!(
            listed[0].cwd.as_deref().map(Path::new),
            Some(workspace.as_path())
        );
        assert!(
            manager
                .session_summaries_for(true)
                .expect("list archived sessions")
                .is_empty()
        );

        teammate.team.leave();
        assert!(manager.session_summaries().expect("list again").is_empty());
        drop((draft, teammate));
        manager.shutdown_workers().await.expect("shutdown");
    }

    #[tokio::test]
    async fn a_session_whose_worker_is_gone_still_lists_its_team() {
        let directory = tempfile::tempdir().expect("test directory");
        let workspace = resolve_workspace(directory.path()).expect("workspace");
        let manager = SessionManager::with_prompt_resources_at(
            SessionStore::project(&workspace),
            workspace.clone(),
            test_config::test_config(&workspace, "gpt-4o-mini", ThinkingSelection::Unspecified),
            Arc::new(PromptTemplates::default()),
            Arc::new(SkillCatalog::default()),
        );
        // A teammate that saved its conversation and joined a team from this Core.
        let id = test_config::saved_session(&manager.store, &workspace, "gpt-4o-mini");
        let teammate = manager.resume_session(id).await.expect("open the teammate");
        teammate
            .team
            .join(&id.to_string(), Some("Release crew"))
            .expect("join");
        drop(teammate);
        manager.shutdown_workers().await.expect("shutdown");

        // Its worker is gone; the session is still listed with its team.
        let listed = manager.session_summaries().expect("list sessions");
        let row = listed
            .iter()
            .find(|item| item.session_id == id.to_string())
            .expect("the saved teammate is listed");
        assert_eq!(row.team.as_deref(), Some("Release crew"));
    }

    #[tokio::test]
    async fn a_session_creates_a_teammate_through_the_core_it_runs_in() {
        let directory = tempfile::tempdir().expect("test directory");
        let workspace = resolve_workspace(directory.path()).expect("workspace");
        let other = directory.path().join("other-repo");
        std::fs::create_dir_all(&other).expect("the teammate's workspace");
        let manager = SessionManager::with_prompt_resources_at(
            SessionStore::project(&workspace),
            workspace.clone(),
            test_config::test_config(&workspace, "gpt-4o-mini", ThinkingSelection::Unspecified),
            Arc::new(PromptTemplates::default()),
            Arc::new(SkillCatalog::default()),
        );
        let lead = manager.create_session().expect("open the creator");
        let lead_id = lead.session_id();
        lead.team
            .join(&lead_id.to_string(), Some("Release crew"))
            .expect("join");
        let creator = lead
            .team
            .creator()
            .and_then(|creator| creator.upgrade())
            .expect("a session in a Core creates teammates");
        let request =
            |workspace: Option<&Path>, name: Option<&str>| crate::runtime::TeamMemberRequest {
                creator: lead_id.to_string(),
                workspace: workspace.map(Path::to_path_buf),
                name: name.map(str::to_owned),
            };

        // The teammate is saved and open in the workspace it was given, listed with the team its
        // creator is in, and known by its name.
        let created = creator
            .clone()
            .create_member(request(Some(&other), Some("Reviewer")))
            .await
            .expect("create the teammate");
        let listed = manager.session_summaries().expect("list sessions");
        let row = listed
            .iter()
            .find(|item| item.session_id == created)
            .expect("the teammate is listed");
        assert_eq!(row.team.as_deref(), Some("Release crew"));
        assert_eq!(row.session_name.as_deref(), Some("Reviewer"));
        assert_eq!(row.cwd.as_deref().map(Path::new), Some(other.as_path()));
        assert!(
            manager
                .supervisor
                .session_ids()
                .iter()
                .any(|id| id.to_string() == created),
            "the teammate is open"
        );

        // A name the team already uses, and a directory that is not there, are refused.
        let duplicate = creator
            .clone()
            .create_member(request(None, Some("Reviewer")))
            .await;
        assert!(duplicate.is_err());
        let missing = creator
            .create_member(request(Some(Path::new("nowhere")), None))
            .await;
        assert!(missing.is_err());

        // A session in no team has none to create a teammate in.
        let solo = manager.create_session().expect("open a solo session");
        let refused = solo
            .team
            .creator()
            .and_then(|creator| creator.upgrade())
            .expect("creator")
            .create_member(crate::runtime::TeamMemberRequest {
                creator: solo.session_id().to_string(),
                workspace: None,
                name: None,
            })
            .await;
        assert!(refused.is_err());
        manager.shutdown_workers().await.expect("shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn a_teammate_waiting_for_its_first_message_is_not_reclaimed() {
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
        let teammate = manager.create_session().expect("open a teammate");
        let id = teammate.session_id();
        teammate
            .team
            .join(&id.to_string(), Some("Release crew"))
            .expect("join");
        drop(teammate);

        advance_past_idle_timeout().await;
        assert_eq!(
            manager.supervisor.session_ids(),
            vec![id],
            "a teammate waiting for work stays open"
        );
        manager.shutdown_workers().await.expect("shutdown");
    }

    #[tokio::test]
    async fn a_session_opens_while_another_one_is_still_opening() {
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
        // As long as a session that waits for its sign-in to be renewed.
        let opening = manager.lock_workspace_gate().await;
        let session = tokio::time::timeout(
            Duration::from_secs(10),
            manager.create_session_at(SessionId::new(), None),
        )
        .await
        .expect("the other session does not wait")
        .expect("create session");
        // Trust in a workspace must not change under a session that opens.
        assert!(manager.workspace_gate.try_write().is_err());
        drop((opening, session));
        manager.shutdown_workers().await.expect("shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn an_unsaved_session_is_released_once_idle_without_clients() {
        // A terminal opened and closed without a prompt leaves a conversation
        // its first message never saved. While a client follows it, it stays;
        // once none does, it goes like any idle conversation, leaving nothing
        // behind, instead of living until the Core stops.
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
        let subscription = session.subscribe();
        drop(session);

        advance_past_idle_timeout().await;
        assert_eq!(manager.supervisor.session_ids(), vec![id]);

        drop(subscription);
        advance_past_idle_timeout().await;
        assert!(manager.supervisor.session_ids().is_empty());
        assert!(!manager.store.session_path(id).exists());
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

        // A client that opens the stream now, without a cursor, joins the run in progress:
        // its start comes first, before the stream is ready. One that resumes from a cursor
        // replays the journal instead and gets no second start.
        let event_type = |event: &PublishedSessionEvent| match &event.record {
            PublishedRecord::Event(event) => event.value()["type"].as_str().map(str::to_owned),
            PublishedRecord::Record(RpcOutputRecord::Event(event)) => {
                event["type"].as_str().map(str::to_owned)
            }
            PublishedRecord::Record(_) => None,
        };
        let joined = active.subscribe_from(None);
        let first = joined
            .pending
            .front()
            .expect("the joining client is caught up");
        assert_eq!(first.cursor, None);
        assert_eq!(event_type(first).as_deref(), Some("agent_start"));
        assert_eq!(
            joined.pending.back().and_then(event_type).as_deref(),
            Some("server_event_stream_ready")
        );
        let resumed = active.subscribe_from(Some(joined.base_cursor));
        assert!(
            resumed
                .pending
                .iter()
                .all(|event| event_type(event).as_deref() != Some("agent_start"))
        );
        manager.shutdown_workers().await.expect("shutdown");
        model.abort();
    }

    #[tokio::test]
    async fn fork_and_paired_import_propagate_desktop_restrictions() {
        use crate::runtime::SessionMetadata;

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
                crate::runtime::ThinkingSelection::Unspecified,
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

    #[derive(Clone)]
    struct SettlementModelState {
        requests: mpsc::UnboundedSender<usize>,
        next_round: Arc<std::sync::atomic::AtomicUsize>,
        release_first: Arc<tokio::sync::Mutex<Option<oneshot::Receiver<()>>>>,
    }

    async fn settlement_model_reply(
        State(state): State<SettlementModelState>,
    ) -> impl IntoResponse {
        let round = state
            .next_round
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let _ = state.requests.send(round);
        if round == 1
            && let Some(release) = state.release_first.lock().await.take()
        {
            let _ = release.await;
        }
        let chunk = |delta: serde_json::Value, finish_reason: Option<&str>| {
            let value = json!({
                "id": format!("settlement-round-{round}"),
                "object": "chat.completion.chunk",
                "model": "deepseek-chat",
                "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
            });
            format!("data: {value}\n\n")
        };
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!(
                "{}{}data: [DONE]\n\n",
                chunk(
                    json!({"role": "assistant", "content": format!("Round {round} answer.")}),
                    None,
                ),
                chunk(json!({}), Some("stop")),
            ),
        )
    }

    #[tokio::test]
    async fn queued_rounds_settle_once_and_late_output_does_not_settle_again() {
        let directory = tempfile::tempdir().expect("test directory");
        let (requests, mut model_requests) = mpsc::unbounded_channel();
        let (release_first, first_gate) = oneshot::channel();
        let state = SettlementModelState {
            requests,
            next_round: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            release_first: Arc::new(tokio::sync::Mutex::new(Some(first_gate))),
        };
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind model stub");
        let model_url = format!(
            "http://{}/v1",
            listener.local_addr().expect("model address")
        );
        let routes = Router::new()
            .route("/v1/chat/completions", post(settlement_model_reply))
            .with_state(state);
        let model = tokio::spawn(async move {
            let _ = axum::serve(listener, routes).await;
        });

        let mut config = test_config::test_config(
            directory.path(),
            "deepseek-chat",
            ThinkingSelection::Unspecified,
        );
        config.provider = "deepseek".parse().expect("DeepSeek provider");
        config.api = Some(crate::runtime::ProviderApi::OpenAiCompletions);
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
        let mut events = session.subscribe();

        let prompt_reply = session
            .request(RpcInputRecord::Command(RpcCommand::Prompt {
                id: Some("multi-round".to_owned()),
                message: "first round".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: None,
            }))
            .await
            .expect("start prompt");
        let Some(RpcOutputRecord::Response(prompt_response)) = prompt_reply else {
            panic!("prompt returned no response");
        };
        assert!(prompt_response.success, "{:?}", prompt_response.error);
        let run_id = prompt_response
            .data
            .as_ref()
            .and_then(|data| data["runId"].as_str())
            .expect("prompt run ID")
            .to_owned();

        assert_eq!(model_requests.recv().await, Some(1));
        let queued_reply = session
            .request(RpcInputRecord::Command(RpcCommand::FollowUp {
                id: Some("queued-round".to_owned()),
                message: "second round".to_owned(),
                images: Vec::new(),
                intent: None,
            }))
            .await
            .expect("queue follow-up");
        let Some(RpcOutputRecord::Response(queued_response)) = queued_reply else {
            panic!("follow-up returned no response");
        };
        assert!(queued_response.success, "{:?}", queued_response.error);
        assert_eq!(
            queued_response.data,
            Some(json!({ "disposition": "queued", "runId": run_id }))
        );
        release_first.send(()).expect("release first round");
        assert_eq!(model_requests.recv().await, Some(2));

        let mut text_deltas = Vec::new();
        let settled_cursor = loop {
            let event = events.recv_published().await.expect("session event");
            let Some(value) = event.record.event() else {
                continue;
            };
            match value["type"].as_str() {
                Some("message_update")
                    if value["assistantMessageEvent"]["type"] == "text_delta" =>
                {
                    if let Some(delta) = value["assistantMessageEvent"]["delta"].as_str() {
                        text_deltas.push(delta.to_owned());
                    }
                }
                Some("session_settled") => {
                    assert_eq!(value["promptId"], "multi-round");
                    assert_eq!(value["runId"], run_id.as_str());
                    assert_eq!(value["outcome"], "completed");
                    assert_eq!(value["success"], true);
                    break event.cursor.expect("settlement cursor");
                }
                _ => {}
            }
        };
        assert!(
            text_deltas.iter().any(|delta| delta == "Round 1 answer."),
            "missing first round output: {text_deltas:?}"
        );
        assert!(
            text_deltas.iter().any(|delta| delta == "Round 2 answer."),
            "missing second round output: {text_deltas:?}"
        );

        let activity = session.events.snapshot_activity();
        assert!(activity.active_run.is_none());
        assert_eq!(
            activity.last_run.as_ref().map(|run| run.run_id.as_str()),
            Some(run_id.as_str())
        );

        // A late runtime event after settlement must stay ordinary output:
        // it must not reopen the run or emit a second settlement.
        session
            .events
            .publish_with_activity(
                RpcOutputRecord::Event(json!({
                    "type": "message_update",
                    "promptId": "multi-round",
                    "runId": run_id,
                    "assistantMessageEvent": {
                        "type": "text_delta",
                        "contentIndex": 0,
                        "delta": "late trailing output",
                    },
                })),
                ActivityUpdate::PromptEvent(&crate::runtime::AgentEvent::TextDelta {
                    text: "late trailing output".to_owned(),
                }),
            )
            .expect("publish late trailing output");

        let mut late_seen = false;
        while !late_seen {
            let event = events.recv_published().await.expect("late event");
            let Some(value) = event.record.event() else {
                continue;
            };
            match value["type"].as_str() {
                Some("session_settled") => {
                    panic!("late trailing output emitted another session_settled: {value}")
                }
                Some("message_update")
                    if value["assistantMessageEvent"]["delta"] == "late trailing output" =>
                {
                    late_seen = true;
                }
                _ => {}
            }
        }
        let trailing = session.subscribe_from(Some(settled_cursor));
        let trailing_settlements = trailing
            .pending
            .iter()
            .filter_map(|event| event.record.event())
            .filter(|value| value["type"] == "session_settled")
            .count();
        assert_eq!(
            trailing_settlements, 0,
            "late trailing output must not emit a second session_settled"
        );
        let activity = session.events.snapshot_activity();
        assert!(activity.active_run.is_none());
        assert_eq!(
            activity.last_run.as_ref().map(|run| run.run_id.as_str()),
            Some(run_id.as_str())
        );

        manager.shutdown_workers().await.expect("shutdown workers");
        model.abort();
        let _ = model.await;
    }
    async fn insert_pending_permission(session: &SessionHandle) -> u64 {
        use crate::protocol::{InteractionKind, InteractionRequestType, PermissionDecision};
        use crate::runtime::{InteractionClient, InteractionEvent};

        let (client, mut receiver) = InteractionClient::channel();
        let kind = InteractionKind::Permission {
            tool_name: "bash".to_owned(),
            input: json!({"command": "echo hi"}),
            reason: Some("test".to_owned()),
            prefix_rule: None,
            requested_by: None,
            owner_only: false,
            once_only: false,
        };
        let task = tokio::spawn(async move { client.request(kind).await });
        let InteractionEvent::Request(request) = receiver.recv().await.expect("request") else {
            panic!("expected interaction request");
        };
        let id = request.id();
        let record = InteractionRequestMessage {
            message_type: InteractionRequestType::Request,
            id,
            kind: request.kind().clone(),
            deferred: false,
            submission_ref: None,
            tool_call_id: None,
        };
        let pending = read_lock(&session.pending).clone();
        mutex_lock(&pending)
            .requests
            .insert(id, PendingInteraction { request, record });
        std::mem::forget(task);
        let _ = PermissionDecision::AllowOnce;
        id
    }

    #[tokio::test]
    async fn same_interaction_id_is_isolated_between_sessions() {
        use crate::protocol::{InteractionResponse, PermissionDecision};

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
        let session_a = manager.create_session().expect("create session A");
        let session_b = manager.create_session().expect("create session B");
        let id_a = insert_pending_permission(&session_a).await;
        let id_b = insert_pending_permission(&session_b).await;
        assert_eq!(
            id_a, id_b,
            "independent sessions reuse numeric interaction IDs"
        );
        assert_eq!(session_a.pending_interactions().len(), 1);
        assert_eq!(session_b.pending_interactions().len(), 1);

        let reply = session_a
            .request(RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                id: Some("resolve-a".to_owned()),
                interaction_id: id_a,
                response: InteractionResponse::Permission(PermissionDecision::AllowOnce),
            }))
            .await
            .expect("resolve A interaction");
        let Some(RpcOutputRecord::Response(response)) = reply else {
            panic!("reply_interaction returned no response");
        };
        assert!(response.success, "{:?}", response.error);
        assert!(session_a.pending_interactions().is_empty());
        assert_eq!(
            session_b
                .pending_interactions()
                .iter()
                .map(|request| request.id)
                .collect::<Vec<_>>(),
            vec![id_b]
        );

        let subscription_b = session_b.subscribe_from(None);
        assert!(
            subscription_b.pending.iter().any(|event| matches!(
                &event.record,
                PublishedRecord::Record(RpcOutputRecord::InteractionRequest(request))
                    if request.id == id_b
            )),
            "session B snapshot must still include its pending interaction"
        );
        manager.shutdown_workers().await.expect("shutdown workers");
    }
    #[tokio::test]
    async fn reconnecting_clients_share_run_pending_and_history() {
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
        let client_a = manager.resume_session(id).await.expect("first client");
        let client_b = manager
            .resume_session(id)
            .await
            .expect("reconnecting client");
        let interaction_id = insert_pending_permission(&client_a).await;
        client_a
            .events
            .begin_run("shared-run", Some("prompt-1"), None)
            .await
            .expect("begin run");

        let snapshot_a = client_a.snapshot().await.expect("first snapshot");
        let snapshot_b = client_b.snapshot().await.expect("reconnect snapshot");
        assert_eq!(snapshot_a.cursor, snapshot_b.cursor);
        assert_eq!(
            snapshot_a
                .active_run
                .as_ref()
                .map(|run| run.run_id.as_str()),
            Some("shared-run")
        );
        assert_eq!(
            snapshot_b
                .active_run
                .as_ref()
                .map(|run| run.run_id.as_str()),
            Some("shared-run")
        );
        assert_eq!(snapshot_a.entries.entries, snapshot_b.entries.entries);
        assert!(
            !snapshot_b.entries.entries.is_empty(),
            "saved history must remain visible after reconnect"
        );
        assert_eq!(
            client_b
                .pending_interactions()
                .iter()
                .map(|request| request.id)
                .collect::<Vec<_>>(),
            vec![interaction_id]
        );
        manager.shutdown_workers().await.expect("shutdown workers");
    }
}
