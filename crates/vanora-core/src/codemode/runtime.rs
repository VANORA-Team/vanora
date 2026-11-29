//! CodeMode and Workflow execution: worker admission, background cells, nested call
//! dispatch, timeouts, and cancellation.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant as StdInstant},
};

use anyhow::{Context, Result, bail};
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant as TokioInstant, sleep, sleep_until},
};

use super::{
    CodeModeStore, StoreWrites, apply_store_writes,
    declarations::{ToolManifestEntry, mcp_namespace},
    error_result,
    js::{
        BridgeReply, CodeModeModelRuntime, MAX_TOOL_QUEUE, ModelCall, ModelCallFuture,
        ModelCallOutcome, NestedCallFuture, NestedToolCall, ScriptFailure, SubagentCallFuture,
        merge_provider_usage, run_script, stop_runtime,
    },
    output::{
        CodeModeNestedCall, CodeModeOutputItem, DEFAULT_MAX_OUTPUT_TOKENS, finish_codemode_result,
        finish_nested_result, model_args_preview, preview_json, response_output_items,
        truncate_chars,
    },
    validate_store,
    workflow_history::{self, WorkflowAgentStepRecord, WorkflowOutcome, WorkflowRecord},
};
use crate::{
    AgentEvent, AgentQueueHandle, CancellationToken, GoalState, InteractionClient, InteractionKind,
    InteractionResponse, PermissionDecision, PermissionMode, ProviderUsage, SubagentConfig,
    TodoState, ToolCommandExecutor, ToolWorkspace,
    mcp::McpClientManager,
    model::{PiInputContent, PiTextContent, ToolCall},
    permissions::{
        AutoReviewer, Boundary, DecisionAction, PermissionCall, ReviewDecision, ReviewRequest,
        SessionPermissions, decide,
    },
    subagent_runtime::{
        BackgroundSubagentManager, BackgroundSubagentStatus, WorkflowSubagents, now_ms,
    },
    tools::{self, ToolOutputEventEmitter, ToolResult},
};

const CODEMODE_STORE_PERMISSION_KEY: &str = "codemode_store";

const STALLED_CHECK_INTERVAL: Duration = Duration::from_millis(25);
const STALLED_IDLE_GRACE: Duration = Duration::from_millis(500);

const DEFAULT_SCRIPT_WORKERS: usize = 2;
const MAX_SCRIPT_WORKERS: usize = 16;
const SCRIPT_WORKER_WAIT: Duration = Duration::from_secs(60);
const MAX_TIMEOUT_MS: u64 = 2_147_483_647;

const MAX_YIELD_MS: u64 = 120_000;
const CODEMODE_OUTPUT_WAIT_LIMIT: Duration = Duration::from_secs(1);
const CODEMODE_INITIAL_WAIT: Duration = Duration::from_millis(250);
const MAX_CELLS_PER_KIND: usize = 64;

static CODEMODE_WORKER_LIMIT: AtomicUsize = AtomicUsize::new(0);
static WORKFLOW_WORKER_LIMIT: AtomicUsize = AtomicUsize::new(0);

struct ParsedSource {
    code: String,
    timeout: Option<Duration>,
    max_output_tokens: usize,
}

#[derive(Default)]
struct WorkerPool {
    active: usize,
    waiters: VecDeque<(u64, oneshot::Sender<WorkerSlot>)>,
}

static CODEMODE_WORKER_POOL: LazyLock<Mutex<WorkerPool>> = LazyLock::new(Mutex::default);
static WORKFLOW_WORKER_POOL: LazyLock<Mutex<WorkerPool>> = LazyLock::new(Mutex::default);
static NEXT_WAITER_ID: AtomicU64 = AtomicU64::new(1);

struct WorkerSlot {
    kind: ScriptKind,
    release_on_drop: bool,
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        if self.release_on_drop {
            release_worker(self.kind);
        }
    }
}

struct WaiterGuard {
    kind: ScriptKind,
    id: u64,
    granted: bool,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if !self.granted {
            let mut pool = self
                .kind
                .worker_pool()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pool.waiters.retain(|(id, _)| *id != self.id);
        }
    }
}

pub(crate) fn normalize_script_workers(workers: u64) -> usize {
    workers.clamp(1, MAX_SCRIPT_WORKERS as u64) as usize
}

pub(super) fn parse_script_workers(value: &str) -> Option<usize> {
    value
        .trim()
        .parse::<u64>()
        .ok()
        .map(normalize_script_workers)
}

/// Apply the process-wide CodeMode worker limit from settings.
pub(crate) fn set_codemode_worker_limit(workers: usize) {
    CODEMODE_WORKER_LIMIT.store(workers.clamp(1, MAX_SCRIPT_WORKERS), Ordering::Release);
}

/// Apply the process-wide Workflow worker limit from settings.
pub(crate) fn set_workflow_worker_limit(workers: usize) {
    WORKFLOW_WORKER_LIMIT.store(workers.clamp(1, MAX_SCRIPT_WORKERS), Ordering::Release);
}

enum WorkerAdmissionError {
    Aborted,
    TimedOut,
}

async fn acquire_worker_slot(
    kind: ScriptKind,
    deadline: Option<TokioInstant>,
    cancellation: &CancellationToken,
) -> std::result::Result<WorkerSlot, WorkerAdmissionError> {
    let pool = kind.worker_pool();
    let (sender, receiver) = oneshot::channel();
    let waiter_id = NEXT_WAITER_ID.fetch_add(1, Ordering::Relaxed);
    {
        let mut pool = pool.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if pool.active < kind.worker_limit() {
            pool.active += 1;
            return Ok(WorkerSlot {
                kind,
                release_on_drop: true,
            });
        }
        pool.waiters.push_back((waiter_id, sender));
    }
    let mut waiter = WaiterGuard {
        kind,
        id: waiter_id,
        granted: false,
    };

    let wait_deadline = deadline.map_or_else(
        || TokioInstant::now() + SCRIPT_WORKER_WAIT,
        |deadline| deadline.min(TokioInstant::now() + SCRIPT_WORKER_WAIT),
    );
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(WorkerAdmissionError::Aborted),
        _ = sleep_until(wait_deadline) => Err(WorkerAdmissionError::TimedOut),
        result = receiver => match result {
            Ok(slot) => {
                waiter.granted = true;
                Ok(slot)
            }
            Err(_) => Err(WorkerAdmissionError::TimedOut),
        },
    }
}

fn release_worker(kind: ScriptKind) {
    let mut pool = kind
        .worker_pool()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    pool.active = pool.active.saturating_sub(1);
    while pool.active < kind.worker_limit() {
        let Some((_, waiter)) = pool.waiters.pop_front() else {
            break;
        };
        pool.active += 1;
        // An unread slot is released even if cancellation or timeout wins after the send.
        if let Err(mut slot) = waiter.send(WorkerSlot {
            kind,
            release_on_drop: true,
        }) {
            // A closed receiver returns the slot here while the pool is already locked.
            slot.release_on_drop = false;
            pool.active -= 1;
        }
    }
}

#[derive(Clone)]
struct CellOutcome {
    result: ToolResult,
    store_writes: StoreWrites,
    goal_update: Option<(GoalState, GoalState)>,
    todo_update: Option<(TodoState, TodoState)>,
    session_allowed_tools: HashSet<String>,
    permissions: SessionPermissions,
    cancellation: CancellationToken,
    events: Vec<AgentEvent>,
}

#[derive(Default)]
struct CellShared {
    admitted: bool,
    partial_output: String,
    outcome: Option<Arc<CellOutcome>>,
    effects_applied: bool,
    delivered: Option<ToolResult>,
    workflow_save_failed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScriptKind {
    CodeMode,
    Workflow,
}

impl ScriptKind {
    fn tool_name(self) -> &'static str {
        match self {
            Self::CodeMode => "codemode",
            Self::Workflow => "workflow",
        }
    }

    fn worker_pool(self) -> &'static Mutex<WorkerPool> {
        match self {
            Self::CodeMode => &CODEMODE_WORKER_POOL,
            Self::Workflow => &WORKFLOW_WORKER_POOL,
        }
    }

    fn worker_limit(self) -> usize {
        let (limit, env_key) = match self {
            Self::CodeMode => (&CODEMODE_WORKER_LIMIT, "VANORA_CODEMODE_WORKERS"),
            Self::Workflow => (&WORKFLOW_WORKER_LIMIT, "VANORA_WORKFLOW_WORKERS"),
        };
        let configured = limit.load(Ordering::Acquire);
        if configured != 0 {
            return configured;
        }
        std::env::var(env_key)
            .ok()
            .as_deref()
            .and_then(parse_script_workers)
            .unwrap_or(DEFAULT_SCRIPT_WORKERS)
    }

    fn id_field(self) -> &'static str {
        match self {
            Self::CodeMode => "cell_id",
            Self::Workflow => "run_id",
        }
    }
}

#[cfg(test)]
#[test]
fn codemode_and_workflow_have_distinct_worker_pools() {
    assert!(!std::ptr::eq(
        ScriptKind::CodeMode.worker_pool(),
        ScriptKind::Workflow.worker_pool()
    ));
}

#[cfg(test)]
#[tokio::test]
async fn a_full_cell_registry_leaves_room_for_the_other_script_kind() {
    use ScriptKind::{CodeMode, Workflow};

    for (full_kind, other_kind) in [(CodeMode, Workflow), (Workflow, CodeMode)] {
        let task = tokio::spawn(std::future::pending::<()>());
        let mut registry = CellRegistry::default();
        {
            let mut full_cells = lock_cells(registry.cells(full_kind));
            for index in 0..MAX_CELLS_PER_KIND {
                let id = format!("cell-{index}");
                let record = Arc::new(CellRecord {
                    id: id.clone(),
                    title: None,
                    kind: full_kind,
                    cancellation: CancellationToken::new(),
                    abort: task.abort_handle(),
                    shared: Arc::new(Mutex::new(CellShared::default())),
                    notify: Arc::new(tokio::sync::Notify::new()),
                    started_at: StdInstant::now(),
                    started_at_ms: 0,
                    workflow: None,
                    workflow_history: None,
                    workflow_resume: None,
                });
                full_cells.insert(id, record);
            }
        }
        assert!(!registry.prepare_slot(full_kind));
        assert!(registry.prepare_slot(other_kind));
        assert!(registry.get(other_kind, "cell-0").is_none());
        registry.clear();
        assert!(task.await.unwrap_err().is_cancelled());
    }
}

#[derive(Clone)]
struct WorkflowResumeMeta {
    script: String,
    args: Value,
    prior_agent_steps: Vec<WorkflowAgentStepRecord>,
    prior_subagents: Vec<crate::subagent_runtime::BackgroundSubagentSnapshot>,
    agent_steps: Arc<Mutex<Vec<WorkflowAgentStepRecord>>>,
    persist_handle: Arc<Mutex<Option<(PathBuf, WorkflowRecord)>>>,
}

impl WorkflowResumeMeta {
    fn new(
        script: String,
        args: Value,
        prior_agent_steps: Vec<WorkflowAgentStepRecord>,
        prior_subagents: Vec<crate::subagent_runtime::BackgroundSubagentSnapshot>,
    ) -> Self {
        Self {
            script,
            args,
            prior_agent_steps,
            prior_subagents,
            agent_steps: Arc::new(Mutex::new(Vec::new())),
            persist_handle: Arc::new(Mutex::new(None)),
        }
    }

    fn attach_persistence(&self, directory: PathBuf, record: WorkflowRecord) {
        *self
            .persist_handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((directory, record));
    }

    fn find_prior(&self, key: &str, ordinal: usize) -> Option<&WorkflowAgentStepRecord> {
        self.prior_agent_steps
            .iter()
            .find(|step| step.key == key && step.ordinal == ordinal)
    }

    fn find_prior_snapshot(
        &self,
        task_id: &str,
    ) -> Option<crate::subagent_runtime::BackgroundSubagentSnapshot> {
        self.prior_subagents
            .iter()
            .find(|snapshot| snapshot.task_id == task_id)
            .cloned()
    }

    fn record_started(&self, key: String, ordinal: usize, task_id: String) {
        let updated = {
            let mut steps = self
                .agent_steps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = steps
                .iter_mut()
                .find(|step| step.key == key && step.ordinal == ordinal)
            {
                existing.task_id = task_id;
            } else {
                steps.push(WorkflowAgentStepRecord {
                    key,
                    ordinal,
                    task_id,
                    completed_output: None,
                    completed_value: None,
                });
            }
            steps.clone()
        };
        self.flush_steps(&updated);
    }

    fn record_completed(
        &self,
        key: String,
        ordinal: usize,
        task_id: Option<String>,
        output: String,
        value: Option<Value>,
    ) {
        let updated = {
            let mut steps = self
                .agent_steps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = steps
                .iter_mut()
                .find(|step| step.key == key && step.ordinal == ordinal)
            {
                if let Some(task_id) = task_id {
                    existing.task_id = task_id;
                }
                existing.completed_output = Some(output);
                existing.completed_value = value;
            } else {
                steps.push(WorkflowAgentStepRecord {
                    key,
                    ordinal,
                    task_id: task_id.unwrap_or_default(),
                    completed_output: Some(output),
                    completed_value: value,
                });
            }
            steps.clone()
        };
        self.flush_steps(&updated);
    }

    fn snapshot_steps(&self) -> Vec<WorkflowAgentStepRecord> {
        let mut combined = self
            .agent_steps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // Retain prior records for later steps that were not reached before
        // another interruption, so a subsequent resume keeps their progress.
        for prior in &self.prior_agent_steps {
            if !combined
                .iter()
                .any(|step| step.key == prior.key && step.ordinal == prior.ordinal)
            {
                combined.push(prior.clone());
            }
        }
        combined
    }

    fn flush_steps(&self, steps: &[WorkflowAgentStepRecord]) {
        let to_save = {
            let mut guard = self
                .persist_handle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.as_mut().map(|(directory, record)| {
                let mut combined = steps.to_vec();
                for prior in &self.prior_agent_steps {
                    if !combined
                        .iter()
                        .any(|step| step.key == prior.key && step.ordinal == prior.ordinal)
                    {
                        combined.push(prior.clone());
                    }
                }
                record.agent_steps = combined;
                (directory.clone(), record.clone())
            })
        };
        if let Some((directory, record)) = to_save
            && let Err(error) = record.save(&directory)
        {
            eprintln!(
                "vanora: could not save workflow progress {}: {error:#}",
                record.id
            );
        }
    }
}

fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted = serde_json::Map::new();
            let mut keys = map.keys().cloned().collect::<Vec<_>>();
            keys.sort();
            for key in keys {
                sorted.insert(key.clone(), canonicalize_json(&map[&key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

fn canonical_workflow_agent_key(input: &Value) -> String {
    let normalized = match input {
        Value::Object(map) => {
            let mut filtered = serde_json::Map::new();
            for (key, value) in map {
                if matches!(key.as_str(), "background" | "resume") {
                    continue;
                }
                filtered.insert(key.clone(), canonicalize_json(value));
            }
            Value::Object(filtered)
        }
        other => canonicalize_json(other),
    };
    serde_json::to_string(&normalized).unwrap_or_default()
}

struct CellRecord {
    id: String,
    title: Option<String>,
    kind: ScriptKind,
    cancellation: CancellationToken,
    abort: tokio::task::AbortHandle,
    shared: Arc<Mutex<CellShared>>,
    notify: Arc<tokio::sync::Notify>,
    started_at: StdInstant,
    started_at_ms: u64,
    workflow: Option<WorkflowSubagents>,
    workflow_history: Option<(PathBuf, WorkflowRecord)>,
    workflow_resume: Option<WorkflowResumeMeta>,
}

type CellMap = Arc<Mutex<HashMap<String, Arc<CellRecord>>>>;

/// The session's background cells. Frontends can read the workflow map while a turn holds
/// the registry.
#[derive(Default)]
pub(crate) struct CellRegistry {
    codemode: CellMap,
    workflow: CellMap,
    workflow_directory: Option<PathBuf>,
    restored_workflows: Arc<Mutex<Vec<WorkflowRecord>>>,
}

static NEXT_CELL_ID: AtomicU64 = AtomicU64::new(1);

impl Drop for CellRegistry {
    fn drop(&mut self) {
        self.clear();
    }
}

impl CellRegistry {
    pub(crate) fn restore_workflow_history(
        &mut self,
        directory: Option<PathBuf>,
        messages: &[crate::model::Message],
    ) {
        let mut records = Vec::new();
        if let Some(directory) = directory.as_deref() {
            match workflow_history::load(directory, messages, MAX_CELLS_PER_KIND) {
                Ok(loaded) => records = loaded,
                Err(error) => eprintln!("vanora: could not restore workflow history: {error:#}"),
            }
        }
        self.workflow_directory = directory;
        *self
            .restored_workflows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = records;
    }

    fn cells(&self, kind: ScriptKind) -> &CellMap {
        match kind {
            ScriptKind::CodeMode => &self.codemode,
            ScriptKind::Workflow => &self.workflow,
        }
    }

    pub(crate) fn clear(&mut self) {
        for cells in [&self.codemode, &self.workflow] {
            for (_, cell) in lock_cells(cells).drain() {
                if let Some(workflow) = &cell.workflow {
                    workflow.cancel();
                }
                cell.cancellation.cancel();
                cell.abort.abort();
            }
        }
        self.restored_workflows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn get(&self, kind: ScriptKind, id: &str) -> Option<Arc<CellRecord>> {
        lock_cells(self.cells(kind)).get(id).cloned()
    }

    fn remove(&self, kind: ScriptKind, id: &str) {
        lock_cells(self.cells(kind)).remove(id);
    }

    /// A handle that lists the workflow cells at any time, also while a turn runs.
    pub(crate) fn handle(&self) -> WorkflowCells {
        WorkflowCells(
            Arc::clone(&self.workflow),
            Arc::clone(&self.restored_workflows),
        )
    }

    fn prepare_slot(&mut self, kind: ScriptKind) -> bool {
        let mut cells = lock_cells(self.cells(kind));
        if kind == ScriptKind::Workflow {
            let mut restored = self
                .restored_workflows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let discard = (cells.len() + restored.len() + 1)
                .saturating_sub(MAX_CELLS_PER_KIND)
                .min(restored.len());
            restored.drain(..discard);
        }
        while cells.len() >= MAX_CELLS_PER_KIND {
            let finished = cells
                .iter()
                .find(|(_, record)| {
                    record
                        .shared
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .outcome
                        .is_some()
                })
                .map(|(id, _)| id.clone());
            let Some(id) = finished else {
                return false;
            };
            cells.remove(&id);
        }
        true
    }

    fn restored_workflow_result(&self, id: &str, include_results: bool) -> Option<ToolResult> {
        self.restored_workflows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|record| record.id == id)
            .map(|record| restored_workflow_result(record, include_results))
    }
}

fn lock_cells(cells: &CellMap) -> std::sync::MutexGuard<'_, HashMap<String, Arc<CellRecord>>> {
    cells
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A cloneable view of a session's workflow cells, which frontends read without the session.
#[derive(Clone, Default)]
pub struct WorkflowCells(CellMap, Arc<Mutex<Vec<WorkflowRecord>>>);

impl WorkflowCells {
    /// The workflow cells, newest first.
    pub fn snapshot(&self) -> Vec<WorkflowCellSnapshot> {
        let mut cells = workflow_snapshots(&self.0);
        cells.extend(
            self.1
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|record| WorkflowCellSnapshot {
                    id: record.id.clone(),
                    title: record.title.clone(),
                    started_at_ms: record.started_at_ms,
                    queued: false,
                    running: false,
                    elapsed_ms: record
                        .outcome
                        .as_ref()
                        .map_or(0, |outcome| outcome.elapsed_ms),
                    output: record.outcome.as_ref().map_or_else(
                        || "Workflow interrupted before its result was saved.".to_owned(),
                        |outcome| outcome.result.content.clone(),
                    ),
                }),
        );
        cells.sort_by(|left, right| {
            right
                .started_at_ms
                .cmp(&left.started_at_ms)
                .then_with(|| left.id.cmp(&right.id))
        });
        cells
    }
}

/// One queued, running, or finished background workflow cell.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowCellSnapshot {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub started_at_ms: u64,
    #[serde(default)]
    pub queued: bool,
    pub running: bool,
    pub elapsed_ms: u64,
    pub output: String,
}

impl WorkflowCellSnapshot {
    pub fn is_active(&self) -> bool {
        self.queued || self.running
    }
}

pub(crate) fn workflow_cells(registry: &CellRegistry) -> Vec<WorkflowCellSnapshot> {
    registry.handle().snapshot()
}

fn workflow_snapshots(cells: &CellMap) -> Vec<WorkflowCellSnapshot> {
    lock_cells(cells)
        .values()
        .map(|record| {
            let shared = record
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            WorkflowCellSnapshot {
                id: record.id.clone(),
                title: record.title.clone(),
                started_at_ms: record.started_at_ms,
                queued: shared.outcome.is_none() && !shared.admitted,
                running: shared.outcome.is_none() && shared.admitted,
                elapsed_ms: record
                    .started_at
                    .elapsed()
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX),
                output: shared.partial_output.clone(),
            }
        })
        .collect()
}

fn claim_cell_outcome(record: &CellRecord) -> Option<(CellOutcome, bool)> {
    let mut shared = record
        .shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut outcome = shared.outcome.as_ref()?.as_ref().clone();
    let apply_effects = !shared.effects_applied;
    if let Some(delivered) = &shared.delivered {
        outcome.result = delivered.clone();
    }
    shared.effects_applied = true;
    Some((outcome, apply_effects))
}

fn remember_cell_result(record: &CellRecord, result: ToolResult, applied: bool) -> ToolResult {
    if applied {
        record
            .shared
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .delivered = Some(result.clone());
        if let Some((directory, saved)) = &record.workflow_history
            && let Some(workflow) = &record.workflow
        {
            let mut saved = saved.clone();
            if let Some(resume) = &record.workflow_resume {
                saved.agent_steps = resume.snapshot_steps();
            }
            saved.outcome = Some(WorkflowOutcome {
                result: result.clone(),
                subagents: workflow.snapshots(),
                cancelled: record.cancellation.is_cancelled(),
                elapsed_ms: elapsed_ms(record.started_at),
                pending_store_writes: false,
            });
            if let Err(error) = saved.save(directory) {
                eprintln!(
                    "vanora: could not save collected workflow {}: {error:#}",
                    record.id
                );
            }
        }
    }
    result
}

async fn wait_for_cell(record: &CellRecord, timeout: Duration) -> Option<(CellOutcome, bool)> {
    let deadline = TokioInstant::now() + timeout;
    loop {
        if let Some(outcome) = claim_cell_outcome(record) {
            return Some(outcome);
        }
        if timeout.is_zero() {
            return None;
        }
        let notified = record.notify.notified();
        if let Some(outcome) = claim_cell_outcome(record) {
            return Some(outcome);
        }
        tokio::select! {
            _ = notified => {}
            _ = sleep_until(deadline) => return claim_cell_outcome(record),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn authorize_action(
    permission_key: &str,
    tool_name: &str,
    input: Value,
    permissions: &SessionPermissions,
    boundary: Boundary,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    reviewer: Option<&dyn AutoReviewer>,
) -> Result<()> {
    if permissions.approval_lifetime.is_cancelled() {
        bail!("the session's permission settings changed");
    }
    let permission_call = PermissionCall::new(tool_name, &input);
    let decision = decide(&permission_call, &permissions.context(boundary));
    match decision.action {
        DecisionAction::Allow => return Ok(()),
        DecisionAction::Deny => bail!("{}", decision.reason),
        DecisionAction::Ask | DecisionAction::Review => {}
    }
    if permissions.rules.ask_match(&permission_call).is_none()
        && session_allowed_tools.contains(permission_key)
    {
        return Ok(());
    }
    if decision.action == DecisionAction::Review
        && let Some(reviewer) = reviewer
    {
        let request = ReviewRequest::new(&permission_call, boundary, permissions.effective_axes());
        let review = tokio::select! {
            biased;
            _ = permissions.approval_lifetime.cancelled() => {
                bail!("the session's permission settings changed");
            }
            review = reviewer.review(&request) => review,
        };
        match review {
            ReviewDecision::Allow => return Ok(()),
            ReviewDecision::Ask => {}
            ReviewDecision::Deny => bail!("automatic review denied the tool call"),
        }
    }
    let interaction = interaction.ok_or_else(|| {
        anyhow::anyhow!(
            "{tool_name} requires permission ({}), but no interaction frontend is connected",
            decision.reason
        )
    })?;
    let response = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        _ = permissions.approval_lifetime.cancelled() => {
            bail!("the session's permission settings changed");
        }
        response = interaction.request(InteractionKind::Permission {
            tool_name: tool_name.to_owned(),
            input,
            reason: Some(decision.reason),
            prefix_rule: None,
        }) => response,
    }
    .context("permission request failed; refusing to run the action")?;
    match response {
        InteractionResponse::Permission(PermissionDecision::AllowOnce) => Ok(()),
        InteractionResponse::Permission(PermissionDecision::AllowSession) => {
            session_allowed_tools.insert(permission_key.to_owned());
            Ok(())
        }
        InteractionResponse::Permission(PermissionDecision::AllowPrefix) => {
            bail!("this action does not offer a command prefix")
        }
        InteractionResponse::Permission(PermissionDecision::Deny) => {
            bail!("user denied permission to run {tool_name}")
        }
        InteractionResponse::Answer(_) | InteractionResponse::Answers(_) => {
            bail!("{tool_name} permission request received an answer")
        }
        InteractionResponse::Plan(_) => {
            bail!("{tool_name} permission request received a plan decision")
        }
        InteractionResponse::HostCoordination(_) => {
            bail!("{tool_name} permission request received a Host coordination response")
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn authorize_model_call(
    operation: &str,
    arguments: &Value,
    root: &std::path::Path,
    permissions: &SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    reviewer: Option<&dyn AutoReviewer>,
) -> Result<()> {
    let model = arguments
        .as_array()
        .and_then(|arguments| arguments.first())
        .and_then(|model| {
            let provider = model.get("provider").and_then(Value::as_str)?;
            let id = model.get("id").and_then(Value::as_str)?;
            Some(format!("{provider}/{id}"))
        })
        .unwrap_or_else(|| "unknown".to_owned());
    let input = serde_json::json!({
        "operation": operation,
        "model": model,
    });
    let tool = format!("models.{operation}");
    let key = tools::grant_key(
        "exact",
        &tool,
        root,
        permissions,
        Boundary::OutsideSandbox,
        arguments,
    );
    authorize_action(
        &key,
        &tool,
        input,
        permissions,
        Boundary::OutsideSandbox,
        interaction,
        session_allowed_tools,
        cancellation,
        reviewer,
    )
    .await
}

async fn authorize_store_writes(
    writes: &StoreWrites,
    permissions: &SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
) -> Result<()> {
    let input = serde_json::json!({
        "action": "update_session_store",
        "set_keys": writes.set.keys().collect::<Vec<_>>(),
        "delete_keys": writes.deleted,
    });
    authorize_action(
        CODEMODE_STORE_PERMISSION_KEY,
        "CodeMode store",
        input,
        permissions,
        Boundary::InsideSandbox,
        interaction,
        session_allowed_tools,
        cancellation,
        // Store writes stay inside the sandbox, so policy never turns them
        // into review requests.
        None,
    )
    .await
}

struct WorkflowResumeSeed {
    run_id: String,
    started_at_ms: u64,
    prior_agent_steps: Vec<WorkflowAgentStepRecord>,
    prior_subagents: Vec<crate::subagent_runtime::BackgroundSubagentSnapshot>,
}

/// Run a script while servicing each nested call through the built-in tool
/// executor. A live session collects initial output briefly and can continue
/// once a background cell ID is available. A one-shot host without a
/// completion route can still run the script inline.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute(
    cells: &mut CellRegistry,
    kind: ScriptKind,
    call_id: &str,
    input: &Value,
    root: &std::path::Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permissions: &mut SessionPermissions,
    interaction: Option<&InteractionClient>,
    queue: Option<&AgentQueueHandle>,
    session_allowed_tools: &mut HashSet<String>,
    mcp: &mut McpClientManager,
    goal: &mut GoalState,
    todos: &mut TodoState,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    persist_plan: &mut impl FnMut(&crate::permissions::PlanState) -> Result<()>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
    subagent_config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    cancellation: &CancellationToken,
    allowed_tools: Option<&HashSet<String>>,
    model_image_resize: Option<&crate::ModelImageResizeOptions>,
    reviewer: Option<&dyn AutoReviewer>,
) -> ToolResult {
    execute_with_seed(
        cells,
        kind,
        call_id,
        input,
        None,
        root,
        workspace,
        command_executor,
        permissions,
        interaction,
        queue,
        session_allowed_tools,
        mcp,
        goal,
        todos,
        persist_goal,
        persist_todos,
        persist_plan,
        emit_event,
        codemode_store,
        persist_codemode_store,
        subagent_config,
        background_subagents,
        cancellation,
        allowed_tools,
        model_image_resize,
        reviewer,
    )
    .await
}

/// Resume a cancelled, failed, or interrupted workflow under its original
/// `run_id`, reusing outputs from completed `agent()` calls and resuming
/// cancelled/interrupted child subagents from their saved checkpoints.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_resume(
    cells: &mut CellRegistry,
    call_id: &str,
    input: &Value,
    root: &std::path::Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permissions: &mut SessionPermissions,
    interaction: Option<&InteractionClient>,
    queue: Option<&AgentQueueHandle>,
    session_allowed_tools: &mut HashSet<String>,
    mcp: &mut McpClientManager,
    goal: &mut GoalState,
    todos: &mut TodoState,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    persist_plan: &mut impl FnMut(&crate::permissions::PlanState) -> Result<()>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
    subagent_config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    cancellation: &CancellationToken,
    allowed_tools: Option<&HashSet<String>>,
    model_image_resize: Option<&crate::ModelImageResizeOptions>,
    reviewer: Option<&dyn AutoReviewer>,
) -> ToolResult {
    let Some(run_id) = input.get("run_id").and_then(Value::as_str) else {
        return error_result("workflow resume requires a string field `run_id`");
    };
    let (script, args, title, original_call_id, seed) = if let Some(record) =
        cells.get(ScriptKind::Workflow, run_id)
    {
        let (outcome_state, delivered) = {
            let shared = record
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                shared
                    .outcome
                    .as_ref()
                    .map(|outcome| outcome.result.clone()),
                shared.delivered.clone(),
            )
        };
        let Some(existing_result) = delivered.or(outcome_state) else {
            return error_result(format!(
                "Workflow {run_id} is still running. Use workflow status or result instead."
            ));
        };
        if !existing_result.is_error && !record.cancellation.is_cancelled() {
            return workflow_view(&record, existing_result, true);
        }
        let Some(resume_meta) = record.workflow_resume.clone() else {
            return error_result(format!(
                "Workflow {run_id} cannot be resumed because its script source was not retained."
            ));
        };
        let prior_subagents = record
            .workflow
            .as_ref()
            .map(WorkflowSubagents::snapshots)
            .unwrap_or_default();
        let prior_agent_steps = resume_meta.snapshot_steps();
        let original_call_id = record
            .workflow_history
            .as_ref()
            .map(|(_, saved)| saved.call_id.clone())
            .unwrap_or_else(|| call_id.to_owned());
        let title = record.title.clone();
        let started_at_ms = record.started_at_ms;
        cells.remove(ScriptKind::Workflow, run_id);
        (
            resume_meta.script,
            resume_meta.args,
            title,
            original_call_id,
            WorkflowResumeSeed {
                run_id: run_id.to_owned(),
                started_at_ms,
                prior_agent_steps,
                prior_subagents,
            },
        )
    } else {
        let restored_record = {
            let mut restored = cells
                .restored_workflows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(position) = restored.iter().position(|record| record.id == run_id) else {
                return unknown_cell_result(ScriptKind::Workflow, run_id);
            };
            let existing = &restored[position];
            if let Some(outcome) = &existing.outcome
                && !outcome.result.is_error
                && !outcome.cancelled
            {
                return restored_workflow_result(existing, true);
            }
            if existing.script.is_none() {
                return error_result(format!(
                    "Workflow {run_id} cannot be resumed because its saved record does not include script source."
                ));
            }
            restored.remove(position)
        };
        let script = restored_record.script.expect("script checked above");
        let args = if restored_record.args.is_null() {
            serde_json::json!({})
        } else {
            restored_record.args
        };
        let prior_subagents = restored_record
            .outcome
            .map(|outcome| outcome.subagents)
            .unwrap_or_default();
        (
            script,
            args,
            restored_record.title,
            restored_record.call_id,
            WorkflowResumeSeed {
                run_id: run_id.to_owned(),
                started_at_ms: restored_record.started_at_ms,
                prior_agent_steps: restored_record.agent_steps,
                prior_subagents,
            },
        )
    };

    let mut resume_input = serde_json::json!({
        "code": script,
        "args": args,
        "yield_time_ms": 0,
    });
    if let Some(title) = title {
        resume_input["title"] = Value::String(title);
    }
    if let Some(yield_time) = input.get("yield_time_ms") {
        resume_input["yield_time_ms"] = yield_time.clone();
    }
    execute_with_seed(
        cells,
        ScriptKind::Workflow,
        &original_call_id,
        &resume_input,
        Some(seed),
        root,
        workspace,
        command_executor,
        permissions,
        interaction,
        queue,
        session_allowed_tools,
        mcp,
        goal,
        todos,
        persist_goal,
        persist_todos,
        persist_plan,
        emit_event,
        codemode_store,
        persist_codemode_store,
        subagent_config,
        background_subagents,
        cancellation,
        allowed_tools,
        model_image_resize,
        reviewer,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_with_seed(
    cells: &mut CellRegistry,
    kind: ScriptKind,
    call_id: &str,
    input: &Value,
    resume_seed: Option<WorkflowResumeSeed>,
    root: &std::path::Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permissions: &mut SessionPermissions,
    interaction: Option<&InteractionClient>,
    queue: Option<&AgentQueueHandle>,
    session_allowed_tools: &mut HashSet<String>,
    mcp: &mut McpClientManager,
    goal: &mut GoalState,
    todos: &mut TodoState,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    _persist_plan: &mut impl FnMut(&crate::permissions::PlanState) -> Result<()>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
    subagent_config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    cancellation: &CancellationToken,
    allowed_tools: Option<&HashSet<String>>,
    model_image_resize: Option<&crate::ModelImageResizeOptions>,
    reviewer: Option<&dyn AutoReviewer>,
) -> ToolResult {
    let Some(source) = input.get("code").and_then(Value::as_str) else {
        return error_result("codemode requires a string field `code`");
    };
    let background = queue.and_then(AgentQueueHandle::background_sender);
    let yield_time = match parse_yield_time(
        input,
        "yield_time_ms",
        background.as_ref().map(|_| CODEMODE_INITIAL_WAIT),
    ) {
        Ok(yield_time) => yield_time,
        Err(error) => return error_result(format!("{error:#}")),
    };
    let mut parsed = match parse_source(source) {
        Ok(source) => source,
        Err(error) => return error_result(format!("{error:#}")),
    };
    let workflow_args = input
        .get("args")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    if kind == ScriptKind::Workflow {
        parsed.code = format!("const args = {workflow_args};\n{}", parsed.code);
    }

    let mut definitions = match tools::definitions_for(allowed_tools) {
        Ok(definitions) => definitions,
        Err(error) => return error_result(format!("codemode tool setup failed: {error:#}")),
    };
    if !permissions.web_search.enabled() {
        definitions.retain(|tool| tool.name != "web_search");
    }
    if kind == ScriptKind::Workflow {
        const WORKFLOW_TOOLS: &[&str] = &[
            "agent",
            "read",
            "grep",
            "find",
            "ls",
            "web_fetch",
            "web_search",
        ];
        definitions.retain(|tool| WORKFLOW_TOOLS.contains(&tool.name.as_str()));
    } else {
        definitions.extend(
            mcp.definitions()
                .iter()
                .filter(|tool| allowed_tools.is_none_or(|allowed| allowed.contains(&tool.name)))
                .cloned(),
        );
    }
    let manifest = definitions
        .into_iter()
        .filter(|tool| tools::is_script_tool(&tool.name))
        .map(|tool| {
            let namespace = mcp_namespace(&tool.name);
            let description = namespace
                .and_then(|namespace| mcp.namespace_description(namespace))
                .map(str::to_owned);
            let instructions = namespace
                .and_then(|namespace| mcp.namespace_instructions(namespace))
                .map(str::to_owned);
            ToolManifestEntry::from_spec_with_namespace(&tool, description, instructions)
        })
        .collect::<Vec<_>>();
    let available = manifest
        .iter()
        .map(|tool| tool.name.to_owned())
        .collect::<HashSet<_>>();
    let codemode_store_json = match serde_json::to_string(codemode_store) {
        Ok(json) => json,
        Err(error) => return error_result(format!("could not encode CodeMode store: {error}")),
    };

    let title = input
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_owned);
    let started_at = StdInstant::now();
    let (existing_id, started_at_ms, prior_agent_steps, prior_subagents) = match resume_seed {
        Some(seed) => (
            Some(seed.run_id),
            seed.started_at_ms,
            seed.prior_agent_steps,
            seed.prior_subagents,
        ),
        None => (None, now_ms(), Vec::new(), Vec::new()),
    };
    let workflow_resume = (kind == ScriptKind::Workflow).then(|| {
        WorkflowResumeMeta::new(
            source.to_owned(),
            workflow_args,
            prior_agent_steps,
            prior_subagents,
        )
    });
    let deadline = parsed.timeout.map(|timeout| TokioInstant::now() + timeout);
    let job = CellJob {
        kind,
        title,
        workflow: (kind == ScriptKind::Workflow).then(WorkflowSubagents::default),
        workflow_resume,
        call_id: call_id.to_owned(),
        parsed,
        manifest,
        available,
        root: root.to_path_buf(),
        workspace: workspace.clone(),
        command_executor: Arc::clone(command_executor),
        permissions: permissions.clone(),
        interaction: interaction.cloned(),
        queue: queue.cloned(),
        session_allowed_tools: session_allowed_tools.clone(),
        initial_grants: session_allowed_tools.clone(),
        mcp: mcp.clone(),
        goal: goal.clone(),
        initial_goal: goal.clone(),
        todos: todos.clone(),
        initial_todos: todos.clone(),
        codemode_store_json,
        subagent_config: subagent_config.clone(),
        background_subagents: background_subagents.cloned(),
        cancellation: cancellation.clone(),
        model_image_resize: model_image_resize.cloned(),
        started_at,
        started_at_ms,
        deadline,
    };

    if let Some(yield_time) = yield_time {
        if !cells.prepare_slot(kind) {
            return error_result(format!(
                "Too many active {} scripts in this session. Collect or cancel a run first.",
                kind.tool_name()
            ));
        }
        let record = match start_cell(cells, kind, job, existing_id) {
            Ok(record) => record,
            Err(error) => return error_result(format!("Could not save workflow start: {error:#}")),
        };
        match wait_for_cell(&record, yield_time.min(CODEMODE_OUTPUT_WAIT_LIMIT)).await {
            Some((outcome, apply_effects)) => {
                let result = consume_cell_outcome(
                    outcome,
                    apply_effects,
                    crate::tools::permission_mode_for(permissions),
                    interaction,
                    session_allowed_tools,
                    goal,
                    todos,
                    persist_goal,
                    persist_todos,
                    emit_event,
                    codemode_store,
                    persist_codemode_store,
                )
                .await;
                let result = remember_cell_result(&record, result, apply_effects);
                workflow_view(&record, result, true)
            }
            None => {
                let mut result = pending_cell_result(&record);
                if let Some(target) = background
                    && target.watch(cell_completion(Arc::clone(&record)))
                {
                    result.content.push_str("The session will receive a completion notification. Continue independent work instead of polling.\n");
                    if let Some(details) = &mut result.details {
                        details["completionNotification"] = Value::Bool(true);
                    }
                }
                workflow_view(&record, result, false)
            }
        }
    } else {
        let shared = Arc::new(Mutex::new(CellShared::default()));
        let outcome = run_cell(job, shared, LiveCellEvents { sink: emit_event }, reviewer).await;
        consume_cell_outcome(
            outcome,
            true,
            crate::tools::permission_mode_for(permissions),
            interaction,
            session_allowed_tools,
            goal,
            todos,
            persist_goal,
            persist_todos,
            emit_event,
            codemode_store,
            persist_codemode_store,
        )
        .await
    }
}

/// Wait for a background CodeMode cell to finish, up to `yield_time_ms`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_wait(
    cells: &CellRegistry,
    kind: ScriptKind,
    input: &Value,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    goal: &mut GoalState,
    todos: &mut TodoState,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
) -> ToolResult {
    let key = kind.id_field();
    let Some(cell_id) = input.get(key).and_then(Value::as_str) else {
        return error_result(format!(
            "Waiting for a script requires a string field `{key}`"
        ));
    };
    let yield_time = match parse_yield_time(input, "yield_time_ms", Some(Duration::ZERO)) {
        Ok(yield_time) => yield_time
            .unwrap_or_default()
            .min(CODEMODE_OUTPUT_WAIT_LIMIT),
        Err(error) => return error_result(format!("{error:#}")),
    };
    let Some(record) = cells.get(kind, cell_id) else {
        if kind == ScriptKind::Workflow
            && let Some(result) = cells.restored_workflow_result(cell_id, true)
        {
            return result;
        }
        return unknown_cell_result(kind, cell_id);
    };
    let record = record.as_ref();
    let result = match wait_for_cell(record, yield_time).await {
        Some((outcome, apply_effects)) => {
            let result = consume_cell_outcome(
                outcome,
                apply_effects,
                permission_mode,
                interaction,
                session_allowed_tools,
                goal,
                todos,
                persist_goal,
                persist_todos,
                emit_event,
                codemode_store,
                persist_codemode_store,
            )
            .await;
            remember_cell_result(record, result, apply_effects)
        }
        None => pending_cell_result(record),
    };
    workflow_view(record, result, true)
}

/// Cancel a background CodeMode cell and return its partial output.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_terminate(
    cells: &mut CellRegistry,
    kind: ScriptKind,
    input: &Value,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    goal: &mut GoalState,
    todos: &mut TodoState,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
) -> ToolResult {
    let key = kind.id_field();
    let Some(cell_id) = input.get(key).and_then(Value::as_str) else {
        return error_result(format!(
            "Cancelling a script requires a string field `{key}`"
        ));
    };
    let Some(record) = cells.get(kind, cell_id) else {
        if kind == ScriptKind::Workflow
            && let Some(result) = cells.restored_workflow_result(cell_id, true)
        {
            return result;
        }
        return unknown_cell_result(kind, cell_id);
    };
    let record = record.as_ref();
    if let Some(workflow) = &record.workflow
        && record
            .shared
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .outcome
            .is_none()
    {
        workflow.cancel();
        record.cancellation.cancel();
        return workflow_view(record, pending_cell_result(record), true);
    }
    if let Some((outcome, apply_effects)) = claim_cell_outcome(record) {
        let result = consume_cell_outcome(
            outcome,
            apply_effects,
            permission_mode,
            interaction,
            session_allowed_tools,
            goal,
            todos,
            persist_goal,
            persist_todos,
            emit_event,
            codemode_store,
            persist_codemode_store,
        )
        .await;
        let result = remember_cell_result(record, result, apply_effects);
        return workflow_view(record, result, true);
    }
    record.cancellation.cancel();
    record.abort.abort();
    let result = terminated_cell_result(record);
    cells.remove(kind, cell_id);
    result
}

struct CellJob {
    kind: ScriptKind,
    title: Option<String>,
    workflow: Option<WorkflowSubagents>,
    workflow_resume: Option<WorkflowResumeMeta>,
    call_id: String,
    parsed: ParsedSource,
    manifest: Vec<ToolManifestEntry>,
    available: HashSet<String>,
    root: std::path::PathBuf,
    workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    permissions: SessionPermissions,
    interaction: Option<InteractionClient>,
    queue: Option<AgentQueueHandle>,
    session_allowed_tools: HashSet<String>,
    initial_grants: HashSet<String>,
    mcp: McpClientManager,
    goal: GoalState,
    initial_goal: GoalState,
    todos: TodoState,
    initial_todos: TodoState,
    codemode_store_json: String,
    subagent_config: SubagentConfig,
    background_subagents: Option<BackgroundSubagentManager>,
    cancellation: CancellationToken,
    model_image_resize: Option<crate::ModelImageResizeOptions>,
    started_at: StdInstant,
    started_at_ms: u64,
    deadline: Option<TokioInstant>,
}

impl CellJob {
    fn into_outcome(
        self,
        result: ToolResult,
        store_writes: StoreWrites,
        events: Vec<AgentEvent>,
    ) -> CellOutcome {
        CellOutcome {
            result,
            store_writes,
            goal_update: (self.goal != self.initial_goal).then_some((self.initial_goal, self.goal)),
            todo_update: (self.todos != self.initial_todos)
                .then_some((self.initial_todos, self.todos)),
            session_allowed_tools: self
                .session_allowed_tools
                .difference(&self.initial_grants)
                .cloned()
                .collect(),
            permissions: self.permissions,
            cancellation: self.cancellation,
            events,
        }
    }
}

trait CellEventSink {
    fn emit(&mut self, event: AgentEvent) -> Result<()>;
    fn into_events(self) -> Vec<AgentEvent>;
}

#[derive(Default)]
struct BufferedCellEvents {
    events: Vec<AgentEvent>,
}

impl CellEventSink for BufferedCellEvents {
    fn emit(&mut self, event: AgentEvent) -> Result<()> {
        self.events.push(event);
        Ok(())
    }

    fn into_events(self) -> Vec<AgentEvent> {
        self.events
    }
}

struct LiveCellEvents<'a, F: FnMut(AgentEvent) -> Result<()>> {
    sink: &'a mut F,
}

impl<F: FnMut(AgentEvent) -> Result<()>> CellEventSink for LiveCellEvents<'_, F> {
    fn emit(&mut self, event: AgentEvent) -> Result<()> {
        (self.sink)(event)
    }

    fn into_events(self) -> Vec<AgentEvent> {
        Vec::new()
    }
}

fn start_cell(
    cells: &mut CellRegistry,
    kind: ScriptKind,
    mut job: CellJob,
    existing_id: Option<String>,
) -> Result<Arc<CellRecord>> {
    let id = existing_id.unwrap_or_else(|| match kind {
        ScriptKind::CodeMode => format!("cell-{}", NEXT_CELL_ID.fetch_add(1, Ordering::Relaxed)),
        ScriptKind::Workflow => format!("cell-{}", uuid::Uuid::new_v4()),
    });
    let title = job.title.clone();
    let started_at_ms = job.started_at_ms;
    let workflow_resume = job.workflow_resume.clone();
    let history = if kind == ScriptKind::Workflow
        && let Some(directory) = &cells.workflow_directory
    {
        let saved = WorkflowRecord {
            id: id.clone(),
            title: title.clone(),
            call_id: job.call_id.clone(),
            started_at_ms,
            script: workflow_resume.as_ref().map(|meta| meta.script.clone()),
            args: workflow_resume
                .as_ref()
                .map_or(Value::Null, |meta| meta.args.clone()),
            agent_steps: workflow_resume
                .as_ref()
                .map_or_else(Vec::new, WorkflowResumeMeta::snapshot_steps),
            outcome: None,
        };
        saved.save(directory)?;
        if let Some(meta) = &workflow_resume {
            meta.attach_persistence(directory.clone(), saved.clone());
        }
        Some((directory.clone(), saved))
    } else {
        None
    };
    // The agents the cell's script delegates to are listed under it.
    job.subagent_config.origin = Some(id.clone());
    let started_at = job.started_at;
    let deadline = job.deadline;
    let cancellation = CancellationToken::new();
    let parent_cancellation = std::mem::replace(&mut job.cancellation, cancellation.clone());
    let task_cancellation = cancellation.clone();
    let shared = Arc::new(Mutex::new(CellShared::default()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let task_shared = Arc::clone(&shared);
    let task_notify = Arc::clone(&notify);
    let workflow = job.workflow.clone();
    let task_workflow = workflow.clone();
    let task_resume = workflow_resume.clone();
    let task_history = history.clone();
    let handle = tokio::spawn(async move {
        // A background cell task is `'static` and cannot borrow the session's
        // reviewer. Review requests in a background cell therefore fall back to
        // human approval (and fail closed when no frontend is connected).
        let mut run = Box::pin(run_cell(
            job,
            Arc::clone(&task_shared),
            BufferedCellEvents::default(),
            None,
        ));
        let mut outcome = tokio::select! {
            result = &mut run => result,
            _ = parent_cancellation.cancelled() => {
                task_cancellation.cancel();
                run.as_mut().await
            }
        };
        drop(run);
        let mut workflow_save_failed = false;
        if let Some(workflow) = task_workflow {
            workflow.close();
            if outcome.result.is_error || task_cancellation.is_cancelled() {
                workflow.cancel();
                workflow.wait_for_exit().await;
            } else {
                let shutdown = tokio::select! {
                    biased;
                    () = task_cancellation.cancelled() => Some("Script aborted while waiting for subagents."),
                    () = parent_cancellation.cancelled() => {
                        task_cancellation.cancel();
                        Some("Script aborted while waiting for subagents.")
                    }
                    () = workflow.wait_for_exit() => None,
                    () = until_deadline(deadline) => Some("Script timed out while waiting for subagents."),
                };
                if let Some(message) = shutdown {
                    outcome.result.is_error = true;
                    outcome.result.content.push_str(&format!("\n{message}\n"));
                    if let Some(ordered) = &mut outcome.result.ordered_content {
                        ordered.push(PiInputContent::Text(PiTextContent {
                            text: message.to_owned(),
                            text_signature: None,
                        }));
                    }
                    workflow.cancel();
                    workflow.wait_for_exit().await;
                }
            }
            if let Some((directory, mut saved)) = task_history {
                if let Some(meta) = &task_resume {
                    saved.agent_steps = meta.snapshot_steps();
                }
                saved.outcome = Some(WorkflowOutcome {
                    result: outcome.result.clone(),
                    subagents: workflow.snapshots(),
                    cancelled: task_cancellation.is_cancelled(),
                    elapsed_ms: elapsed_ms(started_at),
                    pending_store_writes: !outcome.store_writes.is_empty(),
                });
                let saved = tokio::task::spawn_blocking(move || saved.save(&directory)).await;
                if let Err(error) = saved
                    .context("workflow save task failed")
                    .and_then(|result| result)
                {
                    workflow_save_failed = true;
                    eprintln!("vanora: could not save workflow result: {error:#}");
                    append_workflow_note(
                        &mut outcome.result,
                        "The result could not be saved. Collect it before leaving this session.",
                    );
                }
            }
        }
        let mut state = task_shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.outcome = Some(Arc::new(outcome));
        state.workflow_save_failed = workflow_save_failed;
        drop(state);
        task_notify.notify_waiters();
    });
    let record = Arc::new(CellRecord {
        id: id.clone(),
        title,
        kind,
        cancellation,
        abort: handle.abort_handle(),
        shared,
        notify,
        started_at,
        started_at_ms,
        workflow,
        workflow_history: history,
        workflow_resume,
    });
    lock_cells(cells.cells(kind)).insert(id, Arc::clone(&record));
    Ok(record)
}

fn elapsed_ms(started_at: StdInstant) -> u64 {
    started_at
        .elapsed()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

async fn cell_completion(record: Arc<CellRecord>) -> Option<String> {
    loop {
        let notified = record.notify.notified();
        let completion = {
            let state = record
                .shared
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state
                .outcome
                .as_ref()
                .map(|outcome| (outcome.result.is_error, state.workflow_save_failed))
        };
        if let Some((is_error, save_failed)) = completion {
            let (kind, collector) = match record.kind {
                ScriptKind::CodeMode => ("CodeMode script", "codemode_wait"),
                ScriptKind::Workflow => ("Workflow", "workflow result"),
            };
            let status = if is_error { "failed" } else { "finished" };
            let notice = if save_failed {
                " Its result could not be saved and is available in this live session."
            } else {
                ""
            };
            return Some(format!(
                "{kind} {} {status}.{notice} Use {collector} to collect its result.",
                record.id
            ));
        }
        tokio::select! {
            _ = record.cancellation.cancelled() => return None,
            _ = notified => {}
        }
    }
}

fn parse_yield_time(
    input: &Value,
    field: &str,
    default: Option<Duration>,
) -> Result<Option<Duration>> {
    let Some(value) = input.get(field) else {
        return Ok(default);
    };
    let milliseconds = value.as_u64().with_context(|| {
        format!("codemode field `{field}` must be an integer from 0 to {MAX_YIELD_MS}")
    })?;
    if milliseconds > MAX_YIELD_MS {
        bail!("codemode field `{field}` must be an integer from 0 to {MAX_YIELD_MS}");
    }
    Ok(Some(Duration::from_millis(milliseconds)))
}

fn unknown_cell_result(kind: ScriptKind, cell_id: &str) -> ToolResult {
    let target = match kind {
        ScriptKind::CodeMode => "CodeMode cell",
        ScriptKind::Workflow => "workflow run",
    };
    error_result(format!(
        "tool error: unknown or expired {target} {cell_id:?} in this session."
    ))
}

/// Read a cell's status without claiming its outcome or applying effects.
pub(crate) fn workflow_status(cells: &CellRegistry, input: &Value) -> ToolResult {
    let kind = ScriptKind::Workflow;
    let Some(run_id) = input.get(kind.id_field()).and_then(Value::as_str) else {
        return error_result("workflow status requires a string field `run_id`");
    };
    let Some(record) = cells.get(kind, run_id) else {
        return cells
            .restored_workflow_result(run_id, false)
            .unwrap_or_else(|| unknown_cell_result(kind, run_id));
    };
    let outcome = record
        .shared
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .outcome
        .clone();
    let result = match outcome {
        Some(outcome) => outcome.result.clone(),
        None => pending_cell_result(&record),
    };
    workflow_view(&record, result, false)
}

fn workflow_view(record: &CellRecord, result: ToolResult, include_results: bool) -> ToolResult {
    let Some(workflow) = &record.workflow else {
        return result;
    };
    format_workflow_result(
        &record.id,
        record.cancellation.is_cancelled(),
        &workflow.snapshots(),
        result,
        include_results,
    )
}

fn restored_workflow_result(record: &WorkflowRecord, include_results: bool) -> ToolResult {
    let Some(outcome) = &record.outcome else {
        let mut result = error_result(format!(
            "Workflow {} was interrupted before its result was saved. Use workflow with action \"resume\" and run_id \"{}\" to resume from saved progress.",
            record.id, record.id,
        ));
        result.details = Some(serde_json::json!({"run_id": record.id, "status": "interrupted"}));
        return result;
    };
    let mut result = outcome.result.clone();
    if include_results && outcome.pending_store_writes {
        append_workflow_note(
            &mut result,
            "Any pending CodeMode store writes from this run require the original live session.",
        );
    }
    format_workflow_result(
        &record.id,
        outcome.cancelled,
        &outcome.subagents,
        result,
        include_results,
    )
}

fn append_workflow_note(result: &mut ToolResult, note: &str) {
    result.content.push_str(&format!("\n{note}"));
    if let Some(ordered) = &mut result.ordered_content {
        ordered.push(PiInputContent::Text(PiTextContent {
            text: note.to_owned(),
            text_signature: None,
        }));
    }
}

fn format_workflow_result(
    id: &str,
    cancelled: bool,
    runs: &[crate::subagent_runtime::BackgroundSubagentSnapshot],
    mut result: ToolResult,
    include_results: bool,
) -> ToolResult {
    let now = now_ms();
    let details = result.details.get_or_insert_with(|| serde_json::json!({}));
    details["run_id"] = id.into();
    let pending = matches!(details["status"].as_str(), Some("queued" | "running"));
    if !pending {
        details["status"] = if result.is_error {
            "failed"
        } else {
            "completed"
        }
        .into();
    }
    if cancelled {
        if pending {
            details["status"] = "cancelling".into();
            if let Some((_, body)) = result.content.split_once('\n') {
                result.content = format!("Workflow cancelling\n{body}");
            }
        } else {
            details["status"] = "cancelled".into();
        }
    }
    let script_output_end = result.content.len();
    if !pending && let Some(status) = details["status"].as_str() {
        result
            .content
            .push_str(&format!("\nWorkflow {id} {status}."));
        if status == "cancelled" {
            result.content.push_str(&format!(
                " Use workflow with action \"resume\" and run_id \"{id}\" to resume from saved progress."
            ));
        }
    }
    let mut steps = Vec::new();
    for run in runs {
        for step in &run.steps {
            if steps.is_empty() {
                result.content.push_str("\nSubagents:");
            }
            let stopping =
                run.status == BackgroundSubagentStatus::Cancelling && !step.status.is_terminal();
            let status = if stopping {
                "cancelling"
            } else {
                step.status.as_str()
            };
            let summary = tools::format_subagent_step_progress(step, run.status);
            result
                .content
                .push_str(&format!("\n- {} / {} · {summary}", run.task_id, step.id));
            let mut item = serde_json::json!({
                "taskId": run.task_id,
                "stepId": step.id,
                "agent": step.agent,
                "cwd": step.cwd,
                "status": status,
                "activity": step.activity,
                "turns": step.turns,
                "toolCalls": step.tool_calls,
                "lastEvent": step.log.last(),
                "lastProgressAtMs": step.last_progress_at_ms,
                "idleMs": step.last_progress_at_ms.filter(|_| !step.status.is_terminal()).map(|at| now.saturating_sub(at)),
                "error": step.error,
            });
            if include_results && step.status.is_terminal() {
                if let Some(value) = &step.value {
                    item["value"] = value.clone();
                    result.content.push_str(&format!("\n  Result: {value}"));
                } else if let Some(output) = &step.output {
                    item["output"] = output.as_str().into();
                    result.content.push_str(&format!("\n  Result: {output}"));
                }
            }
            if let Some(error) = &step.error {
                result.content.push_str(&format!("\n  Error: {error}"));
            }
            steps.push(item);
        }
    }
    details["subagents"] = steps.into();
    let mut result = tools::finalize_tool_result(result);
    // CodeMode output can interleave text and images. Preserve that ordering
    // and append the workflow report to the model-visible tool result as well.
    if let Some(ordered) = &mut result.ordered_content
        && let Some(report) = result
            .content
            .get(script_output_end..)
            .filter(|report| !report.is_empty())
    {
        ordered.push(PiInputContent::Text(PiTextContent {
            text: report.to_owned(),
            text_signature: None,
        }));
    }
    result
}

fn pending_cell_result(record: &CellRecord) -> ToolResult {
    let (admitted, mut output) = {
        let shared = record
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (shared.admitted, shared.partial_output.clone())
    };
    let (status, heading) = if admitted {
        ("running", "Script running".to_owned())
    } else {
        (
            "queued",
            format!(
                "Script queued (waiting for a {} worker)",
                record.kind.tool_name()
            ),
        )
    };
    let wall_time = record.started_at.elapsed().as_secs_f64();
    let id = &record.id;
    let key = record.kind.id_field();
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    let next_step = match record.kind {
        ScriptKind::CodeMode => {
            "Use codemode_wait to collect the result, or codemode_terminate to stop the script."
        }
        ScriptKind::Workflow => {
            "Use workflow status to check progress, result to collect the result, or cancel to stop the run."
        }
    };
    ToolResult {
        content: format!(
            "{heading}\n{key}: {id}\nWall time {wall_time:.1} seconds\nOutput:\n{output}{next_step}\n"
        ),
        is_error: false,
        content_blocks: Vec::new(),
        details: Some(serde_json::json!({
            "status": status,
            key: id,
            "calls": [],
        })),
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

fn terminated_cell_result(record: &CellRecord) -> ToolResult {
    let output = record
        .shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .partial_output
        .clone();
    let wall_time = record.started_at.elapsed().as_secs_f64();
    let id = &record.id;
    let key = record.kind.id_field();
    let mut output = output;
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    ToolResult {
        content: format!(
            "Script terminated\n{key}: {id}\nWall time {wall_time:.1} seconds\nOutput:\n{output}"
        ),
        is_error: true,
        content_blocks: Vec::new(),
        details: Some(serde_json::json!({
            "status": "terminated",
            key: id,
            "calls": [],
        })),
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn consume_cell_outcome(
    outcome: CellOutcome,
    apply_effects: bool,
    _permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    goal: &mut GoalState,
    todos: &mut TodoState,
    persist_goal: &mut impl FnMut(&GoalState) -> Result<()>,
    persist_todos: &mut impl FnMut(&TodoState) -> Result<()>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    codemode_store: &mut CodeModeStore,
    persist_codemode_store: &mut impl FnMut(&StoreWrites) -> Result<()>,
) -> ToolResult {
    let CellOutcome {
        result,
        store_writes,
        goal_update,
        todo_update,
        session_allowed_tools: grants,
        permissions,
        cancellation,
        events,
    } = outcome;
    if !apply_effects {
        return result;
    }

    for event in events {
        if let Err(error) = emit_event(event) {
            return error_result(format!("could not emit CodeMode output: {error:#}"));
        }
    }
    if permissions.approval_lifetime.is_cancelled() {
        return result;
    }
    session_allowed_tools.extend(grants);

    let next_goal = match goal_update {
        Some((original, updated)) => match goal.reconcile_script_update(&original, updated) {
            Ok(updated) => Some(updated),
            Err(error) => {
                return error_result(format!(
                    "Script finished, but its Goal/TODO updates were discarded: {error:#}."
                ));
            }
        },
        None => None,
    };
    let next_todos = match todo_update {
        Some((original, updated)) if original == *todos => Some(updated),
        Some(_) => {
            return error_result(
                "Script finished, but its Goal/TODO updates were discarded because the checklist changed.",
            );
        }
        None => None,
    };
    let mut persisted_state_changed = false;
    if let Some(next_goal) = next_goal {
        if let Err(error) = persist_goal(&next_goal) {
            return error_result(format!(
                "tool error: could not persist goal state: {error:#}"
            ));
        }
        *goal = next_goal;
        persisted_state_changed = true;
    }
    if let Some(next_todos) = next_todos {
        if let Err(error) = persist_todos(&next_todos) {
            return error_result(format!(
                "tool error: could not persist TODO state: {error:#}"
            ));
        }
        *todos = next_todos;
        persisted_state_changed = true;
    }
    if persisted_state_changed
        && let Err(error) = emit_event(AgentEvent::GoalTodoStateChanged {
            goal: goal.clone(),
            todos: todos.clone(),
        })
    {
        return error_result(format!("could not emit goal/TODO state change: {error:#}"));
    }

    if !store_writes.is_empty() {
        let mut updated_store = codemode_store.clone();
        apply_store_writes(&mut updated_store, &store_writes);
        if let Err(error) = validate_store(&updated_store) {
            return error_result(format!("codemode store update was rejected: {error:#}"));
        }
        if let Err(error) = authorize_store_writes(
            &store_writes,
            &permissions,
            interaction,
            session_allowed_tools,
            &cancellation,
        )
        .await
        {
            return error_result(format!(
                "codemode store update was not authorized: {error:#}"
            ));
        }
        if let Err(error) = persist_codemode_store(&store_writes) {
            return error_result(format!("could not persist CodeMode store: {error:#}"));
        }
        *codemode_store = updated_store;
    }

    result
}

async fn run_cell<S: CellEventSink>(
    mut job: CellJob,
    shared: Arc<Mutex<CellShared>>,
    mut sink: S,
    reviewer: Option<&dyn AutoReviewer>,
) -> CellOutcome {
    let started_at = job.started_at;
    let deadline = job.deadline;
    let kind = job.kind;
    let worker = match acquire_worker_slot(kind, deadline, &job.cancellation).await {
        Ok(worker) => worker,
        Err(WorkerAdmissionError::Aborted) => {
            return job.into_outcome(
                worker_admission_result(started_at, "Script aborted: Execution aborted".to_owned()),
                StoreWrites::default(),
                sink.into_events(),
            );
        }
        Err(WorkerAdmissionError::TimedOut) => {
            let tool = kind.tool_name();
            let message = match job.parsed.timeout {
                Some(timeout) if timeout <= SCRIPT_WORKER_WAIT => format!(
                    "Script timed out: Execution timed out after {} ms while waiting for a free {tool} worker",
                    timeout.as_millis()
                ),
                _ => format!(
                    "No {tool} worker became free within {} seconds. All {} {tool} workers in this process are busy. Retry after they finish.",
                    SCRIPT_WORKER_WAIT.as_secs(),
                    kind.worker_limit()
                ),
            };
            return job.into_outcome(
                worker_admission_result(started_at, message),
                StoreWrites::default(),
                sink.into_events(),
            );
        }
    };

    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .admitted = true;

    let (sender, mut receiver) = mpsc::channel::<NestedToolCall>(MAX_TOOL_QUEUE);
    let (model_sender, mut model_receiver) = mpsc::channel::<ModelCall>(MAX_TOOL_QUEUE);
    let (output_sender, mut output_receiver) = mpsc::unbounded_channel::<String>();
    let pending_calls = Arc::new(AtomicUsize::new(0));
    let call_ids = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(AtomicBool::new(false));
    let last_activity = Arc::new(AtomicU64::new(0));
    let activity_epoch = StdInstant::now();
    let runtime_stopped = Arc::new(AtomicBool::new(false));
    let (stop_sender, stop_receiver) = oneshot::channel();
    let started_for_worker = Arc::clone(&started);
    let last_activity_for_worker = Arc::clone(&last_activity);
    let pending_calls_for_worker = Arc::clone(&pending_calls);
    let call_ids_for_worker = Arc::clone(&call_ids);
    let runtime_stopped_for_worker = Arc::clone(&runtime_stopped);
    let worker_cancellation = job.cancellation.clone();
    let code = job.parsed.code.clone();
    let workflow = job.kind == ScriptKind::Workflow;
    let manifest = std::mem::take(&mut job.manifest);
    let codemode_store_json = job.codemode_store_json.clone();
    struct StopRuntimeOnDrop(Arc<AtomicBool>);
    impl Drop for StopRuntimeOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let _stop_on_drop = StopRuntimeOnDrop(Arc::clone(&runtime_stopped));
    // Run QuickJS on a dedicated OS thread with its own single-threaded Tokio
    // runtime so synchronous bytecode evaluation (such as tight loops) can
    // never starve the caller's Tokio worker threads.
    let (script_tx, script) = oneshot::channel();
    let spawn_result = std::thread::Builder::new()
        .name("vanora-codemode-js".to_owned())
        .spawn(move || {
            let _worker = worker;
            let outcome = match tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
            {
                Ok(runtime) => runtime.block_on(run_script(
                    code,
                    workflow,
                    manifest,
                    codemode_store_json,
                    sender,
                    model_sender,
                    output_sender,
                    pending_calls_for_worker,
                    call_ids_for_worker,
                    started_for_worker,
                    last_activity_for_worker,
                    activity_epoch,
                    worker_cancellation,
                    deadline,
                    runtime_stopped_for_worker,
                    stop_receiver,
                )),
                Err(error) => Err(ScriptFailure::Sandbox(format!(
                    "create isolated script runtime: {error}"
                ))),
            };
            let _ = script_tx.send(outcome);
        });
    if let Err(error) = spawn_result {
        return job.into_outcome(
            error_result(format!("could not spawn CodeMode worker thread: {error}")),
            StoreWrites::default(),
            sink.into_events(),
        );
    }
    tokio::pin!(script);
    let mut stop_sender = Some(stop_sender);
    let mut output_events = ToolOutputEventEmitter::new(&job.call_id);
    let mut output_receiver_open = true;
    let mut streamed_output = String::new();
    let mut calls: Vec<CodeModeNestedCall> = Vec::new();
    let mcp_snapshot = Arc::new(job.mcp.clone());
    let (nested_event_sender, mut nested_event_receiver) = mpsc::unbounded_channel::<AgentEvent>();
    let mut nested_event_receiver_open = true;
    let mut running: FuturesUnordered<NestedCallFuture<'_>> = FuturesUnordered::new();
    let mut subagent_running: FuturesUnordered<SubagentCallFuture<'_>> = FuturesUnordered::new();
    let model_runtime = Arc::new(CodeModeModelRuntime::new(
        &job.cancellation,
        &job.subagent_config,
    ));
    let mut model_running: FuturesUnordered<ModelCallFuture<'_>> = FuturesUnordered::new();
    let mut model_receiver_open = true;
    let mut tool_receiver_open = true;
    let mut model_call_count = 0usize;
    let mut model_usage: Option<ProviderUsage> = None;
    let approval_lifetime = job.permissions.approval_lifetime.clone();
    let mut agent_call_ordinals: HashMap<String, usize> = HashMap::new();

    let response = loop {
        tokio::select! {
            biased;
            _ = approval_lifetime.cancelled() => {
                job.cancellation.cancel();
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(ScriptFailure::Sandbox("the session's permission settings changed".to_owned()));
            }
            output = output_receiver.recv(), if output_receiver_open => {
                match output {
                    Some(output) => {
                        streamed_output.push_str(&output);
                        shared
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .partial_output
                            .push_str(&output);
                        if let Err(error) =
                            output_events.push(&output, &mut |event| sink.emit(event))
                        {
                            stop_runtime(&runtime_stopped, &mut stop_sender);
                            break Err(ScriptFailure::Sandbox(format!(
                                "could not emit CodeMode output: {error:#}"
                            )));
                        }
                    }
                    None => output_receiver_open = false,
                }
            }
            result = &mut script => {
                break match result {
                    Ok(result) => result,
                    Err(error) => Err(ScriptFailure::Sandbox(format!(
                        "isolated script task failed: {error}"
                    ))),
                };
            }
            event = nested_event_receiver.recv(), if nested_event_receiver_open => {
                match event {
                    Some(event) => {
                        if let Err(error) = sink.emit(event) {
                            stop_runtime(&runtime_stopped, &mut stop_sender);
                            break Err(ScriptFailure::Sandbox(format!(
                                "could not emit CodeMode output: {error:#}"
                            )));
                        }
                    }
                    None => nested_event_receiver_open = false,
                }
            }
            completed = running.next(), if !running.is_empty() => {
                if let Some((record_index, reply_sender, result, nested_started_at)) = completed {
                    let reply = finish_nested_result(
                        &mut calls[record_index],
                        result,
                        nested_started_at,
                        job.cancellation.is_cancelled(),
                    );
                    let _ = reply_sender.send(reply);
                }
            }
            subagent_completed = subagent_running.next(), if !subagent_running.is_empty() => {
                if let Some((
                    record_index,
                    reply_sender,
                    result,
                    nested_started_at,
                    grants,
                )) = subagent_completed
                {
                    let reply = finish_nested_result(
                        &mut calls[record_index],
                        result,
                        nested_started_at,
                        job.cancellation.is_cancelled(),
                    );
                    for grant in grants {
                        job.session_allowed_tools.insert(grant);
                    }
                    let _ = reply_sender.send(reply);
                }
            }
            model = model_receiver.recv(), if model_receiver_open => {
                let Some(model) = model else {
                    // The JavaScript context can release its bridge before its task publishes the result.
                    model_receiver_open = false;
                    continue;
                };
                let record_index = if matches!(model.operation.as_str(), "classify" | "generateImages") {
                    let name = format!("models.{}", model.operation);
                    let started_at = StdInstant::now();
                    let index = calls.len();
                    calls.push(CodeModeNestedCall {
                        id: format!("{}/{name}/{model_call_count}", job.call_id),
                        name,
                        args: model_args_preview(&model.arguments),
                        status: "running".to_owned(),
                        duration_ms: None,
                        error: None,
                        cost: None,
                        started_at,
                    });
                    model_call_count += 1;
                    if let Err(error) = authorize_model_call(
                        &model.operation,
                        &model.arguments,
                        &job.root,
                        &job.permissions,
                        job.interaction.as_ref(),
                        &mut job.session_allowed_tools,
                        &job.cancellation,
                        reviewer,
                    )
                    .await
                    {
                        let result = ToolResult::text(
                            format!("model permission error: {error:#}"),
                            true,
                        );
                        let reply = finish_nested_result(
                            &mut calls[index],
                            result,
                            started_at,
                            job.cancellation.is_cancelled(),
                        );
                        let _ = model.reply.send(reply);
                        continue;
                    }
                    Some(index)
                } else {
                    None
                };
                let runtime = Arc::clone(&model_runtime);
                model_running.push(Box::pin(async move {
                    let outcome = runtime
                        .handle(&model.operation, &model.arguments)
                        .await
                        .unwrap_or_else(ModelCallOutcome::error);
                    (record_index, model.reply, outcome)
                }));
            }
            model_completed = model_running.next(), if !model_running.is_empty() => {
                if let Some((record_index, reply_sender, outcome)) = model_completed {
                    if let Some(index) = record_index {
                        let record = &mut calls[index];
                        record.duration_ms = Some(
                            record
                                .started_at
                                .elapsed()
                                .as_millis()
                                .min(u128::from(u64::MAX)) as u64,
                        );
                        record.status = outcome.status.to_owned();
                        record.error = outcome.error.map(|error| truncate_chars(&error, 500));
                        record.cost = outcome.cost;
                    }
                    if let Some(usage) = outcome.usage {
                        model_usage = Some(merge_provider_usage(model_usage, usage));
                    }
                    let _ = reply_sender.send(outcome.reply);
                }
            }
            nested = receiver.recv(), if tool_receiver_open => {
                let Some(nested) = nested else {
                    tool_receiver_open = false;
                    continue;
                };
                if !job.available.contains(&nested.name) {
                    let _ = nested.reply.send(BridgeReply {
                        ok: false,
                        value: None,
                        error: Some(format!(
                            "tool {:?} is not available inside codemode",
                            nested.name
                        )),
                    });
                    continue;
                }

                let record_index = calls.len();
                let nested_started_at = StdInstant::now();
                calls.push(CodeModeNestedCall {
                    id: nested.id.clone(),
                    name: nested.name.clone(),
                    args: preview_json(&nested.input),
                    status: "running".to_owned(),
                    duration_ms: None,
                    error: None,
                    cost: None,
                    started_at: nested_started_at,
                });
                let mut nested_call = ToolCall {
                    id: nested.id,
                    name: nested.name,
                    input: nested.input,
                    arguments_error: None,
                };
                tools::coerce_call_for_known_tool(&mut nested_call, &mcp_snapshot, None);

                let authorized = tokio::select! {
                    biased;
                    _ = job.cancellation.cancelled() => {
                        stop_runtime(&runtime_stopped, &mut stop_sender);
                        break Err(ScriptFailure::Aborted);
                    }
                    _ = until_deadline(deadline) => {
                        stop_runtime(&runtime_stopped, &mut stop_sender);
                        break Err(ScriptFailure::Timeout);
                    }
                    result = tools::authorize(
                        &nested_call,
                        &job.root,
                        &mut job.permissions,
                        job.interaction.as_ref(),
                        &mut job.session_allowed_tools,
                        &job.cancellation,
                        reviewer,
                    ) => result,
                };
                let authorized = match authorized {
                    Ok(authorized) => authorized,
                    Err(error) => {
                        let result = ToolResult::text(format!("tool permission error: {error:#}"), true);
                        let reply = finish_nested_result(
                            &mut calls[record_index],
                            result,
                            nested_started_at,
                            job.cancellation.is_cancelled(),
                        );
                        let _ = nested.reply.send(reply);
                        continue;
                    }
                };
                if tools::is_stateless_tool(&nested_call.name) || nested_call.name == "agent" {
                    if nested_call.name == "agent" {
                        let reply_sender = nested.reply;
                        let mut call = authorized.into_call();
                        let step_key = canonical_workflow_agent_key(&call.input);
                        let ordinal = {
                            let counter = agent_call_ordinals.entry(step_key.clone()).or_insert(0);
                            let current = *counter;
                            *counter += 1;
                            current
                        };
                        if let Some(resume_meta) = &job.workflow_resume
                            && let Some(prior) = resume_meta.find_prior(&step_key, ordinal)
                        {
                            if let Some(output) = &prior.completed_output {
                                if let Some(workflow) = &job.workflow {
                                    let snapshot = job
                                        .background_subagents
                                        .as_ref()
                                        .and_then(|manager| manager.snapshot(&prior.task_id).ok())
                                        .or_else(|| resume_meta.find_prior_snapshot(&prior.task_id));
                                    if let Some(snapshot) = snapshot {
                                        workflow.attach_settled(snapshot);
                                    }
                                }
                                resume_meta.record_completed(
                                    step_key.clone(),
                                    ordinal,
                                    (!prior.task_id.is_empty()).then(|| prior.task_id.clone()),
                                    output.clone(),
                                    prior.completed_value.clone(),
                                );
                                let mut cached = ToolResult::text(output.clone(), false);
                                cached.codemode_value = prior.completed_value.clone();
                                let reply = finish_nested_result(
                                    &mut calls[record_index],
                                    cached,
                                    nested_started_at,
                                    false,
                                );
                                let _ = reply_sender.send(reply);
                                continue;
                            }
                            if !prior.task_id.is_empty()
                                && job
                                    .background_subagents
                                    .as_ref()
                                    .is_some_and(|manager| manager.snapshot(&prior.task_id).is_ok())
                            {
                                call.input = serde_json::json!({
                                    "resume": prior.task_id,
                                    "background": false,
                                });
                            }
                        }
                        let root = job.root.clone();
                        let workspace = job.workspace.clone();
                        let command_executor = Arc::clone(&job.command_executor);
                        let interaction = job.interaction.clone();
                        let allowed_snapshot = job.session_allowed_tools.clone();
                        let config = job.subagent_config.clone();
                        let background = job.background_subagents.clone();
                        let queue = job.queue.clone();
                        let cancellation = job.cancellation.clone();
                        let workflow_resume = job.workflow_resume.clone();
                        let mut subagent_permission = crate::tools::ChildPermission::inherit(&job.permissions);
                        subagent_permission.workflow = job.workflow.clone();
                        if let Some(meta) = workflow_resume.clone() {
                            let key = step_key.clone();
                            subagent_permission.on_task_started = Some(Arc::new(move |task_id: &str| {
                                meta.record_started(key.clone(), ordinal, task_id.to_owned());
                            }));
                        }
                        subagent_running.push(Box::pin(async move {
                            let (result, grants) = tools::execute_subagent_nested(
                                call,
                                root,
                                workspace,
                                command_executor,
                                subagent_permission,
                                interaction,
                                allowed_snapshot,
                                config,
                                background,
                                queue,
                                cancellation.clone(),
                            )
                            .await;
                            if let Some(meta) = &workflow_resume
                                && !result.is_error
                                && !cancellation.is_cancelled()
                            {
                                let task_id = result
                                    .details
                                    .as_ref()
                                    .and_then(|details| details.get("taskId"))
                                    .and_then(Value::as_str)
                                    .map(str::to_owned);
                                meta.record_completed(
                                    step_key,
                                    ordinal,
                                    task_id,
                                    result.content.clone(),
                                    result.codemode_value.clone(),
                                );
                            }
                            (record_index, reply_sender, result, nested_started_at, grants)
                        }));
                        continue;
                    }
                    let event_sender = nested_event_sender.clone();
                    let mcp_snapshot = Arc::clone(&mcp_snapshot);
                    let reply_sender = nested.reply;
                    let root = job.root.clone();
                    let workspace = job.workspace.clone();
                    let command_executor = Arc::clone(&job.command_executor);
                    let interaction = job.interaction.clone();
                    let queue = job.queue.clone();
                    let cancellation = job.cancellation.clone();
                    let model_image_resize = job.model_image_resize.clone();
                    running.push(Box::pin(async move {
                        let mut nested_emit_event = |event| {
                            event_sender.send(event).map_err(|_| {
                                anyhow::anyhow!("CodeMode event receiver closed")
                            })
                        };
                        let result = tools::execute_parallel_tool(
                            authorized,
                            &root,
                            &workspace,
                            &command_executor,
                            interaction.as_ref(),
                            queue.as_ref(),
                            mcp_snapshot.as_ref(),
                            &cancellation,
                            model_image_resize.as_ref(),
                            &mut nested_emit_event,
                        )
                        .await;
                        (record_index, reply_sender, result, nested_started_at)
                    }));
                    continue;
                }

                let call = authorized.call();
                let result = match call.name.as_str() {
                    "goal" => match tools::execute_goal_action(&mut job.goal, &call.input) {
                        Ok(content) => ToolResult::text(content, false),
                        Err(error) => error_result(format!("tool error: {error:#}")),
                    },
                    "todo" => match job.todos.execute(&call.input) {
                        Ok(content) => ToolResult::text(content, false),
                        Err(error) => error_result(format!("tool error: {error:#}")),
                    },
                    name => error_result(format!("tool error: unknown tool: {name}")),
                };
                let reply = finish_nested_result(
                    &mut calls[record_index],
                    result,
                    nested_started_at,
                    job.cancellation.is_cancelled(),
                );
                let _ = nested.reply.send(reply);
            }
            _ = job.cancellation.cancelled() => {
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(ScriptFailure::Aborted);
            }
            _ = until_deadline(deadline) => {
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(ScriptFailure::Timeout);
            }
            _ = sleep(STALLED_CHECK_INTERVAL), if pending_calls.load(Ordering::Acquire) == 0 => {
                if started.load(Ordering::Acquire) {
                    let idle = activity_epoch
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64;
                    let last = last_activity.load(Ordering::Acquire);
                    if idle.saturating_sub(last) >= STALLED_IDLE_GRACE.as_millis() as u64 {
                        stop_runtime(&runtime_stopped, &mut stop_sender);
                        break Err(ScriptFailure::Script(
                            "The script is waiting on a promise that can never settle: no tool call is pending, and timers do not exist here.".to_owned(),
                        ));
                    }
                }
            }
        }
    };

    for call in &mut calls {
        if call.status == "running" {
            call.status = "cancelled".to_owned();
            call.duration_ms = Some(
                call.started_at
                    .elapsed()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            );
        }
    }

    let wall_time = started_at.elapsed().as_secs_f64();
    let mut succeeded = false;
    let mut output_items = Vec::new();
    let mut store_writes = StoreWrites::default();
    let error;

    match response {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(response) => {
                succeeded = response.get("ok").and_then(Value::as_bool) == Some(true);
                output_items = match response_output_items(&response) {
                    Ok(items) => items,
                    Err(message) => {
                        return job.into_outcome(
                            error_result(message),
                            StoreWrites::default(),
                            sink.into_events(),
                        );
                    }
                };
                error = response
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if succeeded && let Some(value) = response.get("value") {
                    let rendered = match value {
                        Value::String(text) => text.clone(),
                        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
                    };
                    output_items.push(CodeModeOutputItem::Text {
                        text: rendered.clone(),
                        console: false,
                    });
                    if let Err(error) =
                        output_events.push(&format!("{rendered}\n"), &mut |event| sink.emit(event))
                    {
                        return job.into_outcome(
                            error_result(format!("could not emit CodeMode output: {error:#}")),
                            StoreWrites::default(),
                            sink.into_events(),
                        );
                    }
                }
                if succeeded && let Some(raw_writes) = response.get("storeWrites") {
                    let writes = match serde_json::from_value::<StoreWrites>(raw_writes.clone()) {
                        Ok(writes) => writes,
                        Err(error) => {
                            return job.into_outcome(
                                error_result(format!(
                                    "codemode returned invalid store updates: {error}"
                                )),
                                StoreWrites::default(),
                                sink.into_events(),
                            );
                        }
                    };
                    if !writes.is_empty() {
                        store_writes = writes;
                    }
                }
            }
            Err(error) => {
                return job.into_outcome(
                    error_result(format!(
                        "codemode returned an invalid runtime result: {error}"
                    )),
                    StoreWrites::default(),
                    sink.into_events(),
                );
            }
        },
        Err(ScriptFailure::Script(message)) => {
            error = Some(message);
        }
        Err(ScriptFailure::Timeout) => {
            error = Some(match job.parsed.timeout {
                Some(timeout) => format!(
                    "Script timed out: Execution timed out after {} ms",
                    timeout.as_millis()
                ),
                None => "Script timed out: Execution timed out".to_owned(),
            });
        }
        Err(ScriptFailure::Aborted) => {
            error = Some("Script aborted: Execution aborted".to_owned());
        }
        Err(ScriptFailure::Sandbox(message)) => {
            error = Some(format!("Script sandbox failed: {message}"));
        }
    }

    if !succeeded && output_items.is_empty() && !streamed_output.is_empty() {
        output_items.push(CodeModeOutputItem::Text {
            text: streamed_output,
            console: false,
        });
    }

    if let Err(error) = output_events.finish(&mut |event| sink.emit(event)) {
        return job.into_outcome(
            error_result(format!("could not emit CodeMode output: {error:#}")),
            StoreWrites::default(),
            sink.into_events(),
        );
    }

    let max_output_tokens = job.parsed.max_output_tokens;
    job.into_outcome(
        finish_codemode_result(
            succeeded,
            wall_time,
            output_items,
            error,
            model_usage,
            &calls,
            max_output_tokens,
        ),
        store_writes,
        sink.into_events(),
    )
}

fn worker_admission_result(started_at: StdInstant, error: String) -> ToolResult {
    let wall_time = started_at.elapsed().as_secs_f64();
    ToolResult {
        content: format!(
            "Script failed\nWall time {wall_time:.1} seconds\nOutput:\nScript error:\n{error}\n\nThe script did not start.\n"
        ),
        is_error: true,
        content_blocks: Vec::new(),
        details: Some(serde_json::json!({"calls": [], "failureStage": "worker_admission"})),
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

async fn until_deadline(deadline: Option<TokioInstant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn parse_source(source: &str) -> Result<ParsedSource> {
    if source.trim().is_empty() {
        bail!(
            "Expected JavaScript source text (non-empty). Provide JS only, optionally with a first line `// @options: {{\"max_output_tokens\": 1000}}`."
        );
    }
    let lines = source.split('\n').collect::<Vec<_>>();
    if let Some(line) = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.trim_start().starts_with("// @options:"))
        .map(|(index, _)| index + 1)
    {
        bail!(
            "The // @options: line must be the first line of the input; found one on line {line}"
        );
    }

    let first_line = lines[0].trim_end_matches('\r').trim_start();
    let Some(directive) = first_line.strip_prefix("// @options:") else {
        return Ok(ParsedSource {
            code: source.to_owned(),
            timeout: None,
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
        });
    };
    let newline = source
        .find('\n')
        .context("The @options line must be followed by JavaScript source on subsequent lines")?;
    let code = &source[newline..];
    if code.trim().is_empty() {
        bail!("The @options line must be followed by JavaScript source on subsequent lines");
    }

    let directive = directive.trim();
    if directive.is_empty() {
        bail!(
            "@options must be a JSON object with supported fields `max_output_tokens` and `timeout_ms`"
        );
    }
    let options: Value = serde_json::from_str(directive).map_err(|error| {
        anyhow::anyhow!(
            "@options must be valid JSON with supported fields `max_output_tokens` and `timeout_ms`: {error}"
        )
    })?;
    let fields = options.as_object().context(
        "@options must be a JSON object with supported fields `max_output_tokens` and `timeout_ms`",
    )?;
    for name in fields.keys() {
        if !matches!(name.as_str(), "max_output_tokens" | "timeout_ms") {
            bail!("@options only supports `max_output_tokens` and `timeout_ms`; got `{name}`");
        }
    }
    let max_output_tokens = match fields.get("max_output_tokens") {
        None => DEFAULT_MAX_OUTPUT_TOKENS,
        Some(value) => {
            let value = value
                .as_u64()
                .filter(|value| *value <= 9_007_199_254_740_991)
                .context(
                    "@options field `max_output_tokens` must be a non-negative safe integer",
                )?;
            usize::try_from(value).unwrap_or(usize::MAX)
        }
    };
    let timeout = match fields.get("timeout_ms") {
        None => None,
        Some(value) => {
            let millis = value
                .as_u64()
                .filter(|millis| *millis > 0 && *millis <= MAX_TIMEOUT_MS)
                .context(format!(
                    "@options field `timeout_ms` must be a positive integer up to {MAX_TIMEOUT_MS}"
                ))?;
            Some(Duration::from_millis(millis))
        }
    };

    Ok(ParsedSource {
        code: code.to_owned(),
        timeout,
        max_output_tokens,
    })
}
