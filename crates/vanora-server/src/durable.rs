//! Server-owned Durable task execution and its built-in workflows.
//!
//! Durable tasks use their own SQLite database and transcript format. They do
//! not create or adapt ordinary `AgentSession` JSONL histories.
//!
//! Two workflows are registered here:
//!
//! * `server.wait_for_signal` sleeps on an external signal key.
//! * `vanora.agent` runs an ordinary coding-agent prompt through the Durable
//!   generation and tool tasks. It is enabled only when the server supplies a
//!   run configuration, because the workflow needs a provider, a tool
//!   workspace, and the server's permission policy.

use std::{
    path::Path,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, bail};
use axum::{
    Json,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use vanora_core::{RunConfig, VanoraSettings};
use vanora_durable::{
    ConversationId, DurableTaskId, DurableToolExecutor, EntryDraft, EntryHead, EntryId,
    EntryRecord, GenerationEngine, GenerationTask, Harness, ROOT_CONVERSATION_ID, SignalDelivery,
    SignalKey, SignalState, SubmissionCreate, SubmissionId, SubmissionKind, SubmissionRecord,
    TaskDefinition, TaskFuture, TaskOutcome, TaskRecord, TaskRegistry, TaskRequestConflict,
    TaskState, ToolTask,
};
use vanora_protocol::PROTOCOL_VERSION;
use vanora_protocol::durable::{
    DurableEntriesResponse, DurableSignalRequest, DurableSignalResponse, DurableSubmissionResponse,
    DurableTaskAbortResponse, DurableTaskAdmissionResponse, DurableTaskKindsResponse,
    DurableTaskListResponse, DurableTaskResponse, RemoteDurableSignalDelivery,
    RemoteDurableTaskKind, RemoteDurableTaskSubmission,
};

use crate::ServerState;
use crate::access::authorize;
use crate::http::session_http_error_response;

/// Page size used when a paged Durable read names a cursor but no limit.
const DEFAULT_DURABLE_PAGE_LIMIT: usize = 50;
/// Largest page a paged Durable read may request.
const MAX_DURABLE_PAGE_LIMIT: usize = 200;

pub const WAIT_FOR_SIGNAL_TASK_KIND: &str = "server.wait_for_signal";
/// Durable task kind that runs one ordinary agent prompt.
pub const AGENT_TASK_KIND: &str = "vanora.agent";
const RESTART_LIMIT: u32 = 5;

/// One task kind this server can admit and resume.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DurableTaskKind {
    pub kind: &'static str,
    pub version: u32,
}

/// A task admitted through the server's Durable entry point.
#[derive(Clone, Debug)]
pub struct DurableSubmission {
    pub task: TaskRecord,
    /// Present when the task was scheduled by a conversation submission.
    pub submission: Option<SubmissionRecord>,
    /// The user transcript entry placed by that submission.
    pub entry: Option<EntryRecord>,
}

/// Server-owned Durable database and fixed native task registry.
#[derive(Clone)]
pub struct DurableManager {
    harness: Harness,
    kinds: Arc<[DurableTaskKind]>,
    /// Serializes request-ID admission so agent submissions and direct tasks
    /// cannot both claim the same key in this process.
    request_admission: Arc<Mutex<()>>,
}

impl DurableManager {
    /// Open the server Durable database, recover interrupted invocations, and
    /// register the built-in tasks that this binary can resume.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut registry = TaskRegistry::default();
        registry.register(WaitForSignalTask)?;
        let harness = Harness::open(path, registry, RESTART_LIMIT)
            .context("open server Durable task database")?;
        Ok(Self {
            harness,
            kinds: Arc::from([DurableTaskKind {
                kind: WAIT_FOR_SIGNAL_TASK_KIND,
                version: 1,
            }]),
            request_admission: Arc::new(Mutex::new(())),
        })
    }

    /// Open the server Durable database with the ordinary agent workflow
    /// enabled. Use the server's effective settings (user settings plus any
    /// trusted workspace overlay) for every Durable agent task.
    pub fn open_with_agent(
        path: impl AsRef<Path>,
        config: &RunConfig,
        settings: &VanoraSettings,
    ) -> Result<Self> {
        let backend = vanora_core::durable_agent::DurableAgentBackend::new(config, settings)
            .context("build Durable agent backends")?;
        let mut registry = TaskRegistry::default();
        registry.register(WaitForSignalTask)?;
        registry.register(GenerationTask::new(backend.generation_engine()))?;
        registry.register(ToolTask::new(backend.tool_executor()))?;
        let harness = Harness::open(path, registry, RESTART_LIMIT)
            .context("open server Durable task database")?;
        Ok(Self {
            harness,
            kinds: Arc::from([
                DurableTaskKind {
                    kind: WAIT_FOR_SIGNAL_TASK_KIND,
                    version: 1,
                },
                DurableTaskKind {
                    kind: AGENT_TASK_KIND,
                    version: 1,
                },
            ]),
            request_admission: Arc::new(Mutex::new(())),
        })
    }

    /// Open the server Durable database with caller-supplied generation and
    /// tool backends. The fixed task registry is the same one
    /// [`Self::open_with_agent`] registers, so work admitted here resumes with
    /// the same kinds after a restart.
    pub fn open_with_backends(
        path: impl AsRef<Path>,
        generation: Arc<dyn GenerationEngine>,
        tools: Arc<dyn DurableToolExecutor>,
    ) -> Result<Self> {
        let mut registry = TaskRegistry::default();
        registry.register(WaitForSignalTask)?;
        registry.register(GenerationTask::new(generation))?;
        registry.register(ToolTask::new(tools))?;
        let harness = Harness::open(path, registry, RESTART_LIMIT)
            .context("open server Durable task database")?;
        Ok(Self {
            harness,
            kinds: Arc::from([
                DurableTaskKind {
                    kind: WAIT_FOR_SIGNAL_TASK_KIND,
                    version: 1,
                },
                DurableTaskKind {
                    kind: AGENT_TASK_KIND,
                    version: 1,
                },
            ]),
            request_admission: Arc::new(Mutex::new(())),
        })
    }

    /// Task kinds this server can admit and resume.
    pub fn task_kinds(&self) -> &[DurableTaskKind] {
        &self.kinds
    }

    fn agent_enabled(&self) -> bool {
        self.kinds.iter().any(|kind| kind.kind == AGENT_TASK_KIND)
    }

    /// Submit one task to the server's root Durable conversation.
    pub fn submit(
        &self,
        kind: &str,
        input: Value,
        background: bool,
        abandon_on_restart: bool,
    ) -> Result<DurableSubmission> {
        self.submit_with_request_id(None, kind, input, background, abandon_on_restart)
    }

    /// Submit or replay one task using a conversation-scoped request ID.
    ///
    /// Reusing a request ID with different content is a conflict. The agent
    /// workflow records the whole input as the submission payload, so a
    /// repeated request returns the original task and transcript entry.
    pub fn submit_with_request_id(
        &self,
        request_id: Option<String>,
        kind: &str,
        input: Value,
        background: bool,
        abandon_on_restart: bool,
    ) -> Result<DurableSubmission> {
        let _admission = request_id.as_ref().map(|_| self.lock_request_admission());
        if let Some(request_id) = request_id.as_deref()
            && let Some(replayed) =
                self.replay_unlocked(request_id, kind, &input, background, abandon_on_restart)?
        {
            return Ok(replayed);
        }
        if kind == AGENT_TASK_KIND {
            if background {
                bail!("Durable agent tasks cannot be background tasks");
            }
            let prompt = agent_prompt(&input)?;
            let dispatch = self.harness.submit(
                SubmissionCreate {
                    conversation_id: ROOT_CONVERSATION_ID,
                    kind: SubmissionKind::Input,
                    request_id,
                    payload: Some(input),
                },
                Some(vanora_core::durable_agent::user_entry(&prompt)?),
                abandon_on_restart,
            )?;
            let task = dispatch
                .task
                .context("Durable agent submission did not schedule a generation task")?;
            return Ok(DurableSubmission {
                task,
                submission: Some(dispatch.submission),
                entry: dispatch.entry,
            });
        }
        let task = self.harness.spawn_with_request_id(
            ROOT_CONVERSATION_ID,
            request_id,
            kind,
            input,
            background,
            abandon_on_restart,
        )?;
        Ok(DurableSubmission {
            task,
            submission: None,
            entry: None,
        })
    }

    fn lock_request_admission(&self) -> std::sync::MutexGuard<'_, ()> {
        self.request_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn validate_submission(
        &self,
        kind: &str,
        input: &Value,
        background: bool,
    ) -> Result<()> {
        match kind {
            WAIT_FOR_SIGNAL_TASK_KIND => WaitForSignalInput::parse(input).map(|_| ()),
            AGENT_TASK_KIND => {
                if self.agent_enabled() {
                    if background {
                        bail!("Durable agent tasks cannot be background tasks");
                    }
                    agent_prompt(input).map(|_| ())
                } else {
                    bail!("this server does not have the Durable agent workflow enabled");
                }
            }
            _ => bail!("unknown Durable task kind {kind:?}"),
        }
    }

    /// Resolve a repeated request ID without admitting new work.
    ///
    /// Returns `Ok(None)` when the request ID is new. A request ID that was
    /// already used with different content is a conflict.
    pub(super) fn replay(
        &self,
        request_id: &str,
        kind: &str,
        input: &Value,
        background: bool,
        abandon_on_restart: bool,
    ) -> Result<Option<DurableSubmission>> {
        let _admission = self.lock_request_admission();
        self.replay_unlocked(request_id, kind, input, background, abandon_on_restart)
    }

    fn replay_unlocked(
        &self,
        request_id: &str,
        kind: &str,
        input: &Value,
        background: bool,
        abandon_on_restart: bool,
    ) -> Result<Option<DurableSubmission>> {
        // Agent submissions and direct tasks persist request IDs in separate
        // tables. Look in both so one key cannot be claimed by either kind.
        let submission = self
            .harness
            .store()
            .submission_by_request(ROOT_CONVERSATION_ID, request_id)?;
        let task = self
            .harness
            .store()
            .task_by_request(ROOT_CONVERSATION_ID, request_id)?;
        if kind == AGENT_TASK_KIND {
            if task.is_some() {
                return Err(request_conflict(request_id));
            }
            let Some(submission) = submission else {
                return Ok(None);
            };
            if submission.kind != SubmissionKind::Input
                || submission.payload.as_ref() != Some(input)
                || background
            {
                return Err(request_conflict(request_id));
            }
            let dispatch = self.submission_dispatch(submission)?;
            if dispatch.task.background
                || dispatch.task.abandon_on_restart != Some(abandon_on_restart)
            {
                return Err(request_conflict(request_id));
            }
            return Ok(Some(dispatch));
        }
        if submission.is_some() {
            return Err(request_conflict(request_id));
        }
        let Some(task) = task else {
            return Ok(None);
        };
        if task.kind != kind
            || task.input != *input
            || task.background != background
            || task.abandon_on_restart != Some(abandon_on_restart)
        {
            return Err(request_conflict(request_id));
        }
        Ok(Some(DurableSubmission {
            task,
            submission: None,
            entry: None,
        }))
    }

    fn submission_dispatch(&self, submission: SubmissionRecord) -> Result<DurableSubmission> {
        let task_id = submission
            .task_id
            .context("Durable agent submission has no scheduled task")?;
        let task = self
            .harness
            .store()
            .task(task_id)?
            .with_context(|| format!("Durable submission task {task_id} disappeared"))?;
        let entry = match submission.entry {
            Some(entry_id) => self
                .harness
                .store()
                .entry(entry_id)?
                .filter(|entry| entry.conversation_id == submission.conversation_id),
            None => None,
        };
        Ok(DurableSubmission {
            task,
            submission: Some(submission),
            entry,
        })
    }

    pub fn task(&self, id: DurableTaskId) -> Result<Option<TaskRecord>> {
        self.harness.store().task(id)
    }

    pub fn tasks(&self) -> Result<Vec<TaskRecord>> {
        self.harness.store().tasks(None)
    }

    /// Read up to `limit` tasks created after the exclusive `after` cursor.
    pub fn tasks_page(
        &self,
        after: Option<DurableTaskId>,
        limit: usize,
    ) -> Result<Vec<TaskRecord>> {
        self.harness.store().tasks_page(after, limit)
    }

    pub fn entries(&self, conversation_id: ConversationId) -> Result<Vec<EntryRecord>> {
        self.harness.store().entries(conversation_id)
    }

    /// Read up to `limit` entries of a conversation after the exclusive `after` cursor.
    pub fn entries_page(
        &self,
        conversation_id: ConversationId,
        after: Option<EntryId>,
        limit: usize,
    ) -> Result<Vec<EntryRecord>> {
        self.harness
            .store()
            .entries_page(conversation_id, after, limit)
    }

    /// Whether `entry_id` names an entry of `conversation_id`.
    pub fn entry_in_conversation(
        &self,
        conversation_id: ConversationId,
        entry_id: EntryId,
    ) -> Result<bool> {
        self.harness
            .store()
            .entry_in_conversation(conversation_id, entry_id)
    }

    pub fn submission(&self, id: vanora_durable::SubmissionId) -> Result<Option<SubmissionRecord>> {
        self.harness.store().submission(id)
    }

    pub fn has_conversation(&self, conversation_id: ConversationId) -> Result<bool> {
        self.harness
            .store()
            .conversation(conversation_id)
            .map(|conversation| conversation.is_some())
    }

    pub fn deliver_signal(
        &self,
        id: DurableTaskId,
        signal: &str,
        key: &str,
        version: u32,
        value: Value,
    ) -> Result<SignalDelivery> {
        let Some(task) = self.harness.store().task(id)? else {
            return Ok(SignalDelivery::NotFound);
        };
        if task.kind != WAIT_FOR_SIGNAL_TASK_KIND {
            return Ok(SignalDelivery::Invalid);
        }
        let Ok(expected) = WaitForSignalInput::parse(&task.input) else {
            return Ok(SignalDelivery::Invalid);
        };
        if expected.signal != signal || expected.key != key {
            return Ok(SignalDelivery::Invalid);
        }

        // Match against persisted input rather than only the current Sleeping
        // state, so a signal may arrive before the first task invocation.
        self.harness.deliver_signal(id, signal, key, version, value)
    }

    pub fn request_abort(&self, id: DurableTaskId) -> Result<usize> {
        self.harness.request_abort(id)
    }

    /// Run one scheduler pass with the server's parallelism.
    pub async fn run_until_idle(&self) -> Result<()> {
        self.harness.run_until_idle(8).await.map(|_| ())
    }

    /// Run the Durable scheduler until the server requests shutdown.
    pub async fn run_forever(&self, shutdown: watch::Receiver<bool>) -> Result<()> {
        self.harness.run_forever(8, shutdown).await
    }

    /// Run an HTTP handler's synchronous store work on Tokio's blocking pool.
    ///
    /// Every store call holds the SQLite connection mutex, and writes fsync
    /// before they return; running them inline would stall the async worker
    /// that serves other requests. A worker that panics maps to HTTP 500.
    async fn run_blocking<T, F>(&self, operation: F) -> Result<T, StatusCode>
    where
        F: FnOnce(&DurableManager) -> T + Send + 'static,
        T: Send + 'static,
    {
        let manager = self.clone();
        tokio::task::spawn_blocking(move || operation(&manager))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }
}

fn request_conflict(request_id: &str) -> anyhow::Error {
    vanora_durable::TaskRequestConflict {
        request_id: request_id.to_owned(),
    }
    .into()
}

fn agent_prompt(input: &Value) -> Result<String> {
    let prompt = input
        .get("prompt")
        .and_then(Value::as_str)
        .context("Durable agent input must contain a prompt string")?;
    if prompt.trim().is_empty() {
        bail!("Durable agent prompt must not be empty");
    }
    Ok(prompt.to_owned())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WaitForSignalInput {
    signal: String,
    key: String,
}

impl WaitForSignalInput {
    pub(crate) fn parse(input: &Value) -> Result<Self> {
        let parsed: Self = serde_json::from_value(input.clone())
            .context("wait_for_signal input must contain signal and key strings")?;
        validate_signal_key(&parsed.signal, &parsed.key)?;
        Ok(parsed)
    }

    fn signal_key(&self) -> SignalKey {
        SignalKey {
            signal: self.signal.clone(),
            key: self.key.clone(),
        }
    }
}

struct WaitForSignalTask;

impl TaskDefinition for WaitForSignalTask {
    fn kind(&self) -> &'static str {
        WAIT_FOR_SIGNAL_TASK_KIND
    }

    fn version(&self) -> u32 {
        1
    }

    fn initial_checkpoint(&self, input: &Value) -> Result<Value> {
        let input = WaitForSignalInput::parse(input)?;
        Ok(json!({ "waitingFor": input.signal_key() }))
    }

    fn run<'a>(
        &'a self,
        task: &'a TaskRecord,
        runtime: &'a vanora_durable::TaskRuntime,
    ) -> TaskFuture<'a> {
        Box::pin(async move {
            let input = WaitForSignalInput::parse(&task.input)?;
            let checkpoint = task
                .state
                .checkpoint()
                .context("wait_for_signal task has no checkpoint")?
                .clone();
            match runtime.read_signal(&input.signal, &input.key).await? {
                Some(SignalState::Value { version, value }) => {
                    runtime.append_entry(EntryDraft {
                        kind: "signal_received".to_owned(),
                        model: None,
                        data: Some(json!({
                            "signal": input.signal,
                            "key": input.key,
                            "version": version,
                            "value": value,
                        })),
                        head: Some(EntryHead::SelfEntry),
                        edits: Vec::new(),
                    })?;
                    Ok(TaskState::Terminal {
                        outcome: TaskOutcome::Completed {
                            result: json!({ "status": "received", "version": version, "value": value }),
                        },
                    })
                }
                Some(SignalState::Expired) => {
                    runtime.append_entry(EntryDraft {
                        kind: "signal_expired".to_owned(),
                        model: None,
                        data: Some(json!({ "signal": input.signal, "key": input.key })),
                        head: Some(EntryHead::SelfEntry),
                        edits: Vec::new(),
                    })?;
                    Ok(TaskState::Terminal {
                        outcome: TaskOutcome::Completed {
                            result: json!({ "status": "expired" }),
                        },
                    })
                }
                None => Ok(TaskState::Sleeping {
                    checkpoint,
                    until_ms: None,
                    signals: vec![input.signal_key()],
                }),
            }
        })
    }
}

fn validate_signal_key(signal: &str, key: &str) -> Result<()> {
    if signal.trim().is_empty() || signal.contains('/') || key.trim().is_empty() {
        bail!("signal must be non-empty and contain no slash, and key must be non-empty");
    }
    Ok(())
}

pub(crate) async fn durable_task_kinds(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<DurableTaskKindsResponse>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let task_kinds = state
        .durable()?
        .task_kinds()
        .iter()
        .map(|kind| RemoteDurableTaskKind {
            kind: kind.kind.to_owned(),
            version: kind.version,
        })
        .collect();
    Ok(Json(DurableTaskKindsResponse {
        protocol_version: PROTOCOL_VERSION,
        task_kinds,
    }))
}

pub(crate) async fn submit_durable_task(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<RemoteDurableTaskSubmission>,
) -> Result<Json<DurableTaskAdmissionResponse<TaskRecord, SubmissionRecord, EntryRecord>>, StatusCode>
{
    authorize(&headers, &state.owner_token)?;
    let submitted = state
        .durable()?
        .run_blocking(move |durable| admit_durable_task(durable, request))
        .await??;
    Ok(Json(DurableTaskAdmissionResponse {
        protocol_version: PROTOCOL_VERSION,
        task: submitted.task,
        submission: submitted.submission,
        entry: submitted.entry,
    }))
}

/// Replay or admit one submitted task, mapping failures to HTTP statuses.
fn admit_durable_task(
    durable: &DurableManager,
    request: RemoteDurableTaskSubmission,
) -> Result<DurableSubmission, StatusCode> {
    if let Some(request_id) = request.request_id.as_deref() {
        match durable.replay(
            request_id,
            &request.kind,
            &request.input,
            request.background,
            request.abandon_on_restart,
        ) {
            Ok(Some(submitted)) => return Ok(submitted),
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
    durable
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
        })
}

#[derive(Debug, Deserialize)]
pub(crate) struct DurableTasksQuery {
    after: Option<String>,
    limit: Option<String>,
}

pub(crate) enum DurableTasksHttpError {
    Status(StatusCode),
    InvalidLimit,
    InvalidAfter,
}

impl From<StatusCode> for DurableTasksHttpError {
    fn from(status: StatusCode) -> Self {
        Self::Status(status)
    }
}

impl IntoResponse for DurableTasksHttpError {
    fn into_response(self) -> Response {
        match self {
            Self::Status(status) => status.into_response(),
            Self::InvalidLimit => session_http_error_response(
                StatusCode::BAD_REQUEST,
                "durable_tasks_invalid_limit",
                &format!("limit must be an integer between 1 and {MAX_DURABLE_PAGE_LIMIT}"),
                false,
            ),
            Self::InvalidAfter => session_http_error_response(
                StatusCode::BAD_REQUEST,
                "durable_tasks_invalid_after",
                "after must be a positive Durable task ID",
                false,
            ),
        }
    }
}

/// List Durable tasks. Without `after` or `limit` the route returns every
/// task in its original shape. Either argument selects one forward keyset
/// page in creation order, with `nextAfter` present only when more tasks
/// follow. Task IDs only grow, so a cursor need not name an existing task.
pub(crate) async fn list_durable_tasks(
    State(state): State<ServerState>,
    Query(query): Query<DurableTasksQuery>,
    headers: HeaderMap,
) -> Result<Json<DurableTaskListResponse<TaskRecord>>, DurableTasksHttpError> {
    authorize(&headers, &state.owner_token)?;
    let durable = state.durable()?;
    if query.after.is_none() && query.limit.is_none() {
        let tasks = durable
            .run_blocking(|durable| durable.tasks())
            .await?
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        return Ok(Json(DurableTaskListResponse {
            protocol_version: PROTOCOL_VERSION,
            tasks,
            next_after: None,
        }));
    }

    let limit =
        parse_page_limit(query.limit.as_deref()).ok_or(DurableTasksHttpError::InvalidLimit)?;
    let after = parse_page_after(query.after.as_deref())
        .ok_or(DurableTasksHttpError::InvalidAfter)?
        .map(durable_id::<DurableTaskId>)
        .transpose()
        .map_err(|_| DurableTasksHttpError::InvalidAfter)?;
    let mut tasks = durable
        .run_blocking(move |durable| durable.tasks_page(after, limit + 1))
        .await?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let next_after = if tasks.len() > limit {
        tasks.truncate(limit);
        tasks.last().map(|task| task.id.get())
    } else {
        None
    };
    Ok(Json(DurableTaskListResponse {
        protocol_version: PROTOCOL_VERSION,
        tasks,
        next_after,
    }))
}

pub(crate) async fn get_durable_task(
    State(state): State<ServerState>,
    AxumPath(raw_task_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<DurableTaskResponse<TaskRecord>>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let task_id = parse_durable_task_id(&raw_task_id)?;
    let task = state
        .durable()?
        .run_blocking(move |durable| durable.task(task_id))
        .await?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(DurableTaskResponse {
        protocol_version: PROTOCOL_VERSION,
        task,
    }))
}

pub(crate) async fn get_durable_submission(
    State(state): State<ServerState>,
    AxumPath(raw_submission_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<DurableSubmissionResponse<SubmissionRecord>>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let submission_id = parse_durable_submission_id(&raw_submission_id)?;
    let submission = state
        .durable()?
        .run_blocking(move |durable| durable.submission(submission_id))
        .await?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(DurableSubmissionResponse {
        protocol_version: PROTOCOL_VERSION,
        submission,
    }))
}

pub(crate) async fn deliver_durable_signal(
    State(state): State<ServerState>,
    AxumPath(raw_task_id): AxumPath<String>,
    headers: HeaderMap,
    Json(request): Json<DurableSignalRequest>,
) -> Result<Json<DurableSignalResponse>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    if request.signal.trim().is_empty()
        || request.signal.contains('/')
        || request.key.trim().is_empty()
        || request.version == 0
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let task_id = parse_durable_task_id(&raw_task_id)?;
    let DurableSignalRequest {
        signal,
        key,
        version,
        value,
    } = request;
    let delivery = state
        .durable()?
        .run_blocking(move |durable| durable.deliver_signal(task_id, &signal, &key, version, value))
        .await?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let delivery = match delivery {
        SignalDelivery::Invalid => return Err(StatusCode::BAD_REQUEST),
        SignalDelivery::NotFound => return Err(StatusCode::NOT_FOUND),
        SignalDelivery::Delivered => RemoteDurableSignalDelivery::Delivered,
        SignalDelivery::Duplicate => RemoteDurableSignalDelivery::Duplicate,
        SignalDelivery::Closed => RemoteDurableSignalDelivery::Closed,
    };
    Ok(Json(DurableSignalResponse {
        protocol_version: PROTOCOL_VERSION,
        task_id: task_id.get(),
        delivery,
    }))
}

pub(crate) async fn abort_durable_task(
    State(state): State<ServerState>,
    AxumPath(raw_task_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<DurableTaskAbortResponse>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let task_id = parse_durable_task_id(&raw_task_id)?;
    let affected = state
        .durable()?
        .run_blocking(move |durable| -> Result<Option<usize>> {
            if durable.task(task_id)?.is_none() {
                return Ok(None);
            }
            durable.request_abort(task_id).map(Some)
        })
        .await?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(DurableTaskAbortResponse {
        protocol_version: PROTOCOL_VERSION,
        task_id: task_id.get(),
        affected,
    }))
}

#[derive(Debug, Deserialize)]
pub(crate) struct DurableEntriesQuery {
    after: Option<String>,
    limit: Option<String>,
}

pub(crate) enum DurableEntriesHttpError {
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
                &format!("limit must be an integer between 1 and {MAX_DURABLE_PAGE_LIMIT}"),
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

pub(crate) async fn get_durable_entries(
    State(state): State<ServerState>,
    AxumPath(raw_conversation_id): AxumPath<String>,
    Query(query): Query<DurableEntriesQuery>,
    headers: HeaderMap,
) -> Result<Json<DurableEntriesResponse<EntryRecord>>, DurableEntriesHttpError> {
    authorize(&headers, &state.owner_token)?;
    let conversation_id = parse_durable_conversation_id(&raw_conversation_id)?;
    let durable = state.durable()?;
    if !durable
        .run_blocking(move |durable| durable.has_conversation(conversation_id))
        .await?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        return Err(StatusCode::NOT_FOUND.into());
    }

    // Without a cursor or limit this route keeps its original full-read shape.
    if query.after.is_none() && query.limit.is_none() {
        let entries = durable
            .run_blocking(move |durable| durable.entries(conversation_id))
            .await?
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        return Ok(Json(DurableEntriesResponse {
            protocol_version: PROTOCOL_VERSION,
            conversation_id: conversation_id.get(),
            entries,
            next_after: None,
        }));
    }

    let limit =
        parse_page_limit(query.limit.as_deref()).ok_or(DurableEntriesHttpError::InvalidLimit)?;
    let anchor =
        parse_page_after(query.after.as_deref()).ok_or(DurableEntriesHttpError::InvalidAfter)?;
    let after = anchor
        .map(durable_id::<EntryId>)
        .transpose()
        .map_err(|_| DurableEntriesHttpError::InvalidAfter)?;
    // A keyset read: the page costs the same however long the transcript is.
    let mut page = durable
        .run_blocking(move |durable| -> Result<Option<Vec<EntryRecord>>> {
            if let Some(after) = after
                && !durable.entry_in_conversation(conversation_id, after)?
            {
                return Ok(None);
            }
            durable
                .entries_page(conversation_id, after, limit + 1)
                .map(Some)
        })
        .await?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(DurableEntriesHttpError::UnknownAfter(
            anchor.unwrap_or_default(),
        ))?;
    let next_after = if page.len() > limit {
        page.truncate(limit);
        page.last().map(|entry| entry.id.get())
    } else {
        None
    };
    Ok(Json(DurableEntriesResponse {
        protocol_version: PROTOCOL_VERSION,
        conversation_id: conversation_id.get(),
        entries: page,
        next_after,
    }))
}

/// Parse a paged read's `limit`: absent means the default page size,
/// otherwise an integer from 1 through the maximum. `None` means invalid.
fn parse_page_limit(raw: Option<&str>) -> Option<usize> {
    match raw {
        Some(raw) => raw
            .parse::<usize>()
            .ok()
            .filter(|limit| (1..=MAX_DURABLE_PAGE_LIMIT).contains(limit)),
        None => Some(DEFAULT_DURABLE_PAGE_LIMIT),
    }
}

/// Parse a paged read's exclusive `after` cursor: absent, or a positive
/// integer. The outer `None` means invalid.
fn parse_page_after(raw: Option<&str>) -> Option<Option<i64>> {
    match raw {
        Some(raw) => raw.parse::<i64>().ok().filter(|after| *after > 0).map(Some),
        None => Some(None),
    }
}

/// Build a Durable ID from an integer. The ID types are only constructed by
/// the store, so outside it they come from their transparent serde form.
fn durable_id<T: serde::de::DeserializeOwned>(id: i64) -> Result<T, serde_json::Error> {
    serde_json::from_value(json!(id))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn task_record() -> TaskRecord {
        serde_json::from_value(json!({
            "id": 7,
            "conversationId": 1,
            "requestId": "req-1",
            "kind": WAIT_FOR_SIGNAL_TASK_KIND,
            "version": 1,
            "input": { "signal": "go", "key": "k" },
            "state": {
                "status": "sleeping",
                "checkpoint": { "waitingFor": { "signal": "go", "key": "k" } },
                "signals": [{ "signal": "go", "key": "k" }],
            },
            "background": false,
            "abortRequested": false,
            "restarts": 0,
            "memos": { "pi.signal.go/k": { "version": 1, "value": true } },
        }))
        .expect("task record")
    }

    /// The typed responses replaced `json!` bodies; they must send the same JSON.
    #[test]
    fn typed_responses_match_the_previous_json_bodies() {
        let task = task_record();
        let admission: DurableTaskAdmissionResponse<TaskRecord, SubmissionRecord, EntryRecord> =
            DurableTaskAdmissionResponse {
                protocol_version: PROTOCOL_VERSION,
                task: task.clone(),
                submission: None,
                entry: None,
            };
        assert_eq!(
            serde_json::to_value(&admission).expect("admission"),
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "task": task,
                "submission": null,
                "entry": null,
            })
        );

        let list = DurableTaskListResponse {
            protocol_version: PROTOCOL_VERSION,
            tasks: vec![task.clone()],
            next_after: None,
        };
        assert_eq!(
            serde_json::to_value(&list).expect("list"),
            json!({ "protocolVersion": PROTOCOL_VERSION, "tasks": [task] })
        );

        let signal = DurableSignalResponse {
            protocol_version: PROTOCOL_VERSION,
            task_id: task.id.get(),
            delivery: RemoteDurableSignalDelivery::Duplicate,
        };
        assert_eq!(
            serde_json::to_value(signal).expect("signal"),
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "taskId": task.id,
                "delivery": SignalDelivery::Duplicate,
            })
        );

        let abort = DurableTaskAbortResponse {
            protocol_version: PROTOCOL_VERSION,
            task_id: task.id.get(),
            affected: 2,
        };
        assert_eq!(
            serde_json::to_value(abort).expect("abort"),
            json!({ "protocolVersion": PROTOCOL_VERSION, "taskId": task.id, "affected": 2 })
        );

        // A client mirror decodes the server's task record and re-encodes it unchanged.
        let mirrored: vanora_protocol::durable::RemoteDurableTask =
            serde_json::from_value(serde_json::to_value(&task).expect("task"))
                .expect("mirror task");
        assert_eq!(
            serde_json::to_value(&mirrored).expect("mirror"),
            serde_json::to_value(&task).expect("task")
        );
    }

    #[test]
    fn page_arguments_parse_like_the_entries_route_always_has() {
        assert_eq!(parse_page_limit(None), Some(DEFAULT_DURABLE_PAGE_LIMIT));
        assert_eq!(parse_page_limit(Some("1")), Some(1));
        assert_eq!(parse_page_limit(Some("200")), Some(200));
        for invalid in ["0", "-1", "abc", "201"] {
            assert_eq!(parse_page_limit(Some(invalid)), None, "{invalid}");
        }
        assert_eq!(parse_page_after(None), Some(None));
        assert_eq!(parse_page_after(Some("7")), Some(Some(7)));
        for invalid in ["0", "-3", "abc"] {
            assert_eq!(parse_page_after(Some(invalid)), None, "{invalid}");
        }
    }
}
