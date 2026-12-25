//! Workflow background orchestration runtime: run registry, step replay/resume,
//! read-only + subagent dispatch, and persistence.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant as StdInstant},
};

use anyhow::{Context, Result, bail};
use futures_util::{
    future::BoxFuture,
    stream::{FuturesUnordered, StreamExt},
};
use serde::Serialize;
use serde_json::Value;
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant as TokioInstant, sleep_until},
};

use crate::runtime::storage::state::WorkflowStorage;

use super::{
    error_result,
    history::{self, WorkflowAgentStepRecord, WorkflowOutcome, WorkflowRecord},
};
use crate::runtime::{
    AgentEvent, AgentQueueHandle, BackgroundInput, CancellationToken, InteractionClient,
    SubagentConfig, ToolCommandExecutor, ToolWorkspace,
    codemode_declarations::to_codemode_identifier,
    js_sandbox::{
        MAX_OUTPUT_CHARS, MAX_OUTPUT_ITEMS, MAX_TOOL_QUEUE, ParsedSource,
        engine::{
            NestedCallFuture, NestedToolCall, ScriptFailure, ScriptRuntimeInput, StopRuntimeOnDrop,
            render_prelude, run_script, stop_runtime,
        },
        hooks::{NestedRefusal, ScriptHooks},
        output::{
            BridgeReply, ScriptNestedCall, ScriptOutputItem, finish_nested_result,
            finish_script_result, preview_json, read_script_response, worker_admission_result,
        },
        parse_source,
        pool::{SCRIPT_WORKER_WAIT, ScriptWorkerPool, WorkerAdmissionError},
        until_deadline,
    },
    mcp::McpClientManager,
    model::{PiInputContent, PiTextContent, ToolCall},
    permissions::{AutoReviewer, SessionPermissions},
    subagent_runtime::{
        BackgroundSubagentManager, BackgroundSubagentStatus, SubagentDeliveryState,
        WorkflowSubagents, now_ms,
    },
    subagent_workspace::delivery,
    tools::{self, ToolOutputEventEmitter, ToolResult},
};

const PRELUDE_SOURCE: &str = include_str!("prelude.js");
const MAX_YIELD_MS: u64 = 120_000;
const WORKFLOW_OUTPUT_WAIT_LIMIT: Duration = Duration::from_secs(1);
const WORKFLOW_RESULT_WAIT_LIMIT: Duration = Duration::from_secs(30);
const WORKFLOW_INITIAL_WAIT: Duration = Duration::from_millis(250);
const MAX_WORKFLOW_RUNS: usize = 64;

const WORKFLOW_TOOLS: &[&str] = &[
    "agent",
    "read",
    "grep",
    "find",
    "ls",
    "web_fetch",
    "web_search",
];

static WORKFLOW_WORKER_POOL: ScriptWorkerPool = ScriptWorkerPool::new("VANORA_WORKFLOW_WORKERS");

type SubagentCallFuture<'a> = BoxFuture<
    'a,
    (
        usize,
        oneshot::Sender<BridgeReply>,
        ToolResult,
        StdInstant,
        HashSet<String>,
    ),
>;

/// Apply the process-wide Workflow worker limit from settings.
pub(crate) fn set_workflow_worker_limit(workers: usize) {
    WORKFLOW_WORKER_POOL.set_limit(workers);
}

#[derive(Serialize)]
struct WorkflowToolManifestEntry {
    name: String,
    js_name: String,
    description: String,
    #[serde(rename = "inputSchema")]
    input_schema: Value,
}

fn render_workflow_source(
    manifest_json_literal: &str,
    args_json_literal: &str,
    code_literal: &str,
) -> String {
    let max_output_chars = MAX_OUTPUT_CHARS.to_string();
    let max_output_items = MAX_OUTPUT_ITEMS.to_string();
    render_prelude(
        PRELUDE_SOURCE,
        &[
            ("__VANORA_MANIFEST__", manifest_json_literal),
            ("__VANORA_ARGS__", args_json_literal),
            ("__VANORA_CODE__", code_literal),
            ("__VANORA_MAX_OUTPUT_CHARS__", &max_output_chars),
            ("__VANORA_MAX_OUTPUT_ITEMS__", &max_output_items),
        ],
    )
}

#[derive(Clone)]
struct WorkflowRunOutcome {
    result: ToolResult,
    session_allowed_tools: HashSet<String>,
    permissions: SessionPermissions,
    events: Vec<AgentEvent>,
}

#[derive(Default)]
struct WorkflowRunShared {
    admitted: bool,
    partial_output: String,
    outcome: Option<Arc<WorkflowRunOutcome>>,
    finished_elapsed_ms: Option<u64>,
    effects_applied: bool,
    delivered: Option<ToolResult>,
}

#[derive(Clone)]
struct WorkflowResumeMeta {
    script: String,
    args: Value,
    prior_agent_steps: Vec<WorkflowAgentStepRecord>,
    prior_subagents: Vec<crate::runtime::subagent_runtime::BackgroundSubagentSnapshot>,
    agent_steps: Arc<Mutex<Vec<WorkflowAgentStepRecord>>>,
    persist_handle: Arc<Mutex<Option<(WorkflowStorage, WorkflowRecord)>>>,
}

impl WorkflowResumeMeta {
    fn new(
        script: String,
        args: Value,
        prior_agent_steps: Vec<WorkflowAgentStepRecord>,
        prior_subagents: Vec<crate::runtime::subagent_runtime::BackgroundSubagentSnapshot>,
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

    fn attach_persistence(&self, directory: WorkflowStorage, record: WorkflowRecord) {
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
    ) -> Option<crate::runtime::subagent_runtime::BackgroundSubagentSnapshot> {
        self.prior_subagents
            .iter()
            .find(|snapshot| snapshot.task_id == task_id)
            .cloned()
    }

    fn record_started(&self, key: String, ordinal: usize, task_id: String, background: bool) {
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
                existing.background = background;
            } else {
                steps.push(WorkflowAgentStepRecord {
                    key,
                    ordinal,
                    task_id,
                    background,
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
                    background: false,
                    completed_output: Some(output),
                    completed_value: value,
                });
            }
            steps.clone()
        };
        self.flush_steps(&updated);
    }

    fn report_background_failure(&self, workflow: &WorkflowSubagents, result: &mut ToolResult) {
        if result.is_error {
            return;
        }
        let steps = self.snapshot_steps();
        if workflow.snapshots().iter().any(|run| {
            run.status != BackgroundSubagentStatus::Completed
                && steps
                    .iter()
                    .any(|step| step.background && step.task_id == run.task_id)
        }) {
            result.is_error = true;
            append_workflow_note(
                result,
                "One or more background subagents failed to complete.",
            );
        }
    }

    fn snapshot_steps(&self) -> Vec<WorkflowAgentStepRecord> {
        let mut combined = self
            .agent_steps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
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
            log::warn!(
                "vanora: could not save workflow progress {}: {error:#}",
                record.id
            );
        }
    }
}

fn settled_agent_output(
    run: &crate::runtime::subagent_runtime::BackgroundSubagentSnapshot,
) -> Option<(String, Option<Value>)> {
    let output = run.output.clone().or_else(|| {
        run.steps
            .iter()
            .any(|step| step.output.is_some() || step.value.is_some())
            .then(|| tools::format_background_snapshot(run, true))
    })?;
    let value = match run.steps.as_slice() {
        [step] => step.value.clone(),
        _ => None,
    };
    Some((output, value))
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

struct WorkflowRunRecord {
    id: String,
    title: Option<String>,
    cancellation: CancellationToken,
    abort: tokio::task::AbortHandle,
    shared: Arc<Mutex<WorkflowRunShared>>,
    notify: Arc<tokio::sync::Notify>,
    watched: AtomicBool,
    started_at: StdInstant,
    started_at_ms: u64,
    workflow: WorkflowSubagents,
    history: Option<(WorkflowStorage, WorkflowRecord)>,
    resume: WorkflowResumeMeta,
}

type WorkflowRunMap = Arc<Mutex<HashMap<String, Arc<WorkflowRunRecord>>>>;

/// The record of a run that is being resumed, taken out of the registry.
enum PreviousRun {
    Live(Arc<WorkflowRunRecord>),
    Restored(usize, Box<WorkflowRecord>),
}

/// Session-scoped registry of background workflow runs.
#[derive(Default)]
pub(crate) struct WorkflowRegistry {
    runs: WorkflowRunMap,
    workflow_storage: Option<WorkflowStorage>,
    restored: Arc<Mutex<Vec<WorkflowRecord>>>,
}

impl Drop for WorkflowRegistry {
    fn drop(&mut self) {
        self.clear();
    }
}

impl WorkflowRegistry {
    pub(crate) fn restore_history(
        &mut self,
        directory: Option<WorkflowStorage>,
        messages: &[crate::runtime::model::Message],
    ) {
        let mut records = Vec::new();
        if let Some(directory) = directory.as_ref() {
            match history::load(directory, messages, MAX_WORKFLOW_RUNS) {
                Ok(loaded) => records = loaded,
                Err(error) => log::warn!("vanora: could not restore workflow history: {error:#}"),
            }
        }
        self.workflow_storage = directory;
        *self
            .restored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = records;
    }

    pub(crate) fn clear(&mut self) {
        for (_, run) in lock_runs(&self.runs).drain() {
            run.workflow.cancel();
            run.cancellation.cancel();
            run.abort.abort();
        }
        self.restored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn get(&self, id: &str) -> Option<Arc<WorkflowRunRecord>> {
        lock_runs(&self.runs).get(id).cloned()
    }

    fn remove(&self, id: &str) {
        lock_runs(&self.runs).remove(id);
    }

    fn put_back(&self, previous: PreviousRun) {
        match previous {
            PreviousRun::Live(record) => {
                lock_runs(&self.runs).insert(record.id.clone(), record);
            }
            PreviousRun::Restored(position, record) => {
                let mut restored = self
                    .restored
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let position = position.min(restored.len());
                restored.insert(position, *record);
            }
        }
    }

    /// A cloneable handle that reads or stops workflow runs without locking the session.
    pub(crate) fn handle(&self) -> WorkflowRuns {
        WorkflowRuns(Arc::clone(&self.runs), Arc::clone(&self.restored))
    }

    fn prepare_slot(&mut self) -> bool {
        let mut runs = lock_runs(&self.runs);
        {
            let mut restored = self
                .restored
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let discard = (runs.len() + restored.len() + 1)
                .saturating_sub(MAX_WORKFLOW_RUNS)
                .min(restored.len());
            restored.drain(..discard);
        }
        while runs.len() >= MAX_WORKFLOW_RUNS {
            let finished = runs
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
            runs.remove(&id);
        }
        true
    }

    /// Wait until the run `id` ends. One that is not known does not run.
    pub(crate) async fn wait_for_run(&self, id: &str) {
        if let Some(record) = self.get(id) {
            workflow_completion(record).await;
        }
    }

    fn restored_result(&self, id: &str, include_results: bool) -> Option<ToolResult> {
        self.restored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|record| record.id == id)
            .map(|record| restored_workflow_result(record, include_results))
    }
}

fn lock_runs(
    runs: &WorkflowRunMap,
) -> std::sync::MutexGuard<'_, HashMap<String, Arc<WorkflowRunRecord>>> {
    runs.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A cloneable view and control handle over a session's workflow runs.
#[derive(Clone, Default)]
pub struct WorkflowRuns(WorkflowRunMap, Arc<Mutex<Vec<WorkflowRecord>>>);

impl WorkflowRuns {
    /// The workflow runs, newest first.
    pub fn snapshot(&self) -> Vec<WorkflowRunSnapshot> {
        let mut runs = workflow_snapshots(&self.0);
        runs.extend(
            self.1
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|record| {
                    let cancelled = record
                        .outcome
                        .as_ref()
                        .is_some_and(|outcome| outcome.cancelled);
                    let failed = record
                        .outcome
                        .as_ref()
                        .is_none_or(|outcome| !outcome.cancelled && outcome.result.is_error);
                    WorkflowRunSnapshot {
                        id: record.id.clone(),
                        title: record.title.clone(),
                        started_at_ms: record.started_at_ms,
                        queued: false,
                        running: false,
                        failed,
                        cancelled,
                        elapsed_ms: record
                            .outcome
                            .as_ref()
                            .map_or(0, |outcome| outcome.elapsed_ms),
                        output: record.outcome.as_ref().map_or_else(
                            || "Workflow interrupted before its result was saved.".to_owned(),
                            |outcome| outcome.result.content.clone(),
                        ),
                    }
                }),
        );
        runs.sort_by(|left, right| {
            right
                .started_at_ms
                .cmp(&left.started_at_ms)
                .then_with(|| left.id.cmp(&right.id))
        });
        runs
    }

    /// Request cancellation of an active workflow run and its child subagents.
    pub fn stop(&self, run_id: &str) -> Result<bool> {
        let Some(record) = lock_runs(&self.0).get(run_id).cloned() else {
            return Ok(false);
        };
        let active = record
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .outcome
            .is_none();
        if !active {
            return Ok(false);
        }
        record.workflow.cancel();
        record.cancellation.cancel();
        Ok(true)
    }
}

/// One queued, running, or finished background workflow run.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRunSnapshot {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub started_at_ms: u64,
    #[serde(default)]
    pub queued: bool,
    pub running: bool,
    #[serde(default)]
    pub failed: bool,
    #[serde(default)]
    pub cancelled: bool,
    pub elapsed_ms: u64,
    pub output: String,
}

impl WorkflowRunSnapshot {
    pub fn is_active(&self) -> bool {
        self.queued || self.running
    }
}

pub(crate) fn workflow_runs(registry: &WorkflowRegistry) -> Vec<WorkflowRunSnapshot> {
    registry.handle().snapshot()
}

fn workflow_snapshots(runs: &WorkflowRunMap) -> Vec<WorkflowRunSnapshot> {
    lock_runs(runs)
        .values()
        .map(|record| {
            let shared = record
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let settled = shared.outcome.is_some();
            let cancelled = record.cancellation.is_cancelled();
            let failed = !cancelled
                && shared
                    .outcome
                    .as_ref()
                    .is_some_and(|outcome| outcome.result.is_error);
            let elapsed_ms = shared
                .finished_elapsed_ms
                .unwrap_or_else(|| elapsed_ms(record.started_at));
            WorkflowRunSnapshot {
                id: record.id.clone(),
                title: record.title.clone(),
                started_at_ms: record.started_at_ms,
                queued: !settled && !shared.admitted,
                running: !settled && shared.admitted,
                failed,
                cancelled,
                elapsed_ms,
                output: shared.partial_output.clone(),
            }
        })
        .collect()
}

struct WorkflowResumeSeed {
    run_id: String,
    started_at_ms: u64,
    prior_agent_steps: Vec<WorkflowAgentStepRecord>,
    prior_subagents: Vec<crate::runtime::subagent_runtime::BackgroundSubagentSnapshot>,
}

struct WorkflowJob {
    title: Option<String>,
    workflow: WorkflowSubagents,
    resume_meta: WorkflowResumeMeta,
    call_id: String,
    parsed: ParsedSource,
    manifest: Vec<WorkflowToolManifestEntry>,
    args_json_literal: String,
    root: PathBuf,
    workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    permissions: SessionPermissions,
    interaction: Option<InteractionClient>,
    session_allowed_tools: HashSet<String>,
    initial_grants: HashSet<String>,
    mcp: McpClientManager,
    subagent_config: SubagentConfig,
    background_subagents: Option<BackgroundSubagentManager>,
    cancellation: CancellationToken,
    model_image_resize: Option<crate::runtime::ModelImageResizeOptions>,
    hooks: ScriptHooks,
    started_at: StdInstant,
    started_at_ms: u64,
    deadline: Option<TokioInstant>,
}

impl WorkflowJob {
    fn into_outcome(self, result: ToolResult, events: Vec<AgentEvent>) -> WorkflowRunOutcome {
        WorkflowRunOutcome {
            result,
            session_allowed_tools: self
                .session_allowed_tools
                .difference(&self.initial_grants)
                .cloned()
                .collect(),
            permissions: self.permissions,
            events,
        }
    }
}

trait WorkflowEventSink {
    fn emit(&mut self, event: AgentEvent) -> Result<()>;
    fn into_events(self) -> Vec<AgentEvent>;
}

#[derive(Default)]
struct BufferedWorkflowEvents {
    events: Vec<AgentEvent>,
}

impl WorkflowEventSink for BufferedWorkflowEvents {
    fn emit(&mut self, event: AgentEvent) -> Result<()> {
        self.events.push(event);
        Ok(())
    }

    fn into_events(self) -> Vec<AgentEvent> {
        self.events
    }
}

struct LiveWorkflowEvents<'a, F: FnMut(AgentEvent) -> Result<()>> {
    sink: &'a mut F,
}

impl<F: FnMut(AgentEvent) -> Result<()>> WorkflowEventSink for LiveWorkflowEvents<'_, F> {
    fn emit(&mut self, event: AgentEvent) -> Result<()> {
        (self.sink)(event)
    }

    fn into_events(self) -> Vec<AgentEvent> {
        Vec::new()
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn start(
    registry: &mut WorkflowRegistry,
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
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    subagent_config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    cancellation: &CancellationToken,
    allowed_tools: Option<&HashSet<String>>,
    model_image_resize: Option<&crate::runtime::ModelImageResizeOptions>,
    reviewer: Option<&dyn AutoReviewer>,
    hooks: &ScriptHooks,
) -> ToolResult {
    start_with_seed(
        registry,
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
        emit_event,
        subagent_config,
        background_subagents,
        cancellation,
        allowed_tools,
        model_image_resize,
        reviewer,
        hooks,
    )
    .await
}

/// Resume a cancelled, failed, or interrupted workflow under its original
/// `run_id`, reusing outputs from completed `agent()` calls and resuming
/// cancelled/interrupted child subagents from their saved checkpoints.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resume(
    registry: &mut WorkflowRegistry,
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
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    subagent_config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    cancellation: &CancellationToken,
    allowed_tools: Option<&HashSet<String>>,
    model_image_resize: Option<&crate::runtime::ModelImageResizeOptions>,
    reviewer: Option<&dyn AutoReviewer>,
    hooks: &ScriptHooks,
) -> ToolResult {
    let Some(run_id) = input.get("run_id").and_then(Value::as_str) else {
        return error_result("workflow resume requires a string field `run_id`");
    };
    let previous;
    let (script, args, title, original_call_id, seed) = if let Some(record) = registry.get(run_id) {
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
                "Workflow {run_id} is still running. Status and result are available for this run."
            ));
        };
        if !existing_result.is_error && !record.cancellation.is_cancelled() {
            return workflow_view(&record, existing_result, true);
        }
        let resume_meta = record.resume.clone();
        let prior_subagents = record.workflow.snapshots();
        let prior_agent_steps = resume_meta.snapshot_steps();
        let original_call_id = record
            .history
            .as_ref()
            .map(|(_, saved)| saved.call_id.clone())
            .unwrap_or_else(|| call_id.to_owned());
        let title = record.title.clone();
        let started_at_ms = record.started_at_ms;
        registry.remove(run_id);
        previous = PreviousRun::Live(record);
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
            let mut restored = registry
                .restored
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(position) = restored.iter().position(|record| record.id == run_id) else {
                return unknown_run_result(run_id);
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
            let record = restored.remove(position);
            previous = PreviousRun::Restored(position, Box::new(record.clone()));
            record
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
        "script": script,
        "args": args,
        "yield_time_ms": 0,
    });
    if let Some(title) = title {
        resume_input["title"] = Value::String(title);
    }
    if let Some(yield_time) = input.get("yield_time_ms") {
        resume_input["yield_time_ms"] = yield_time.clone();
    }
    let result = start_with_seed(
        registry,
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
        emit_event,
        subagent_config,
        background_subagents,
        cancellation,
        allowed_tools,
        model_image_resize,
        reviewer,
        hooks,
    )
    .await;
    // Without a new run under this ID, the earlier one can still be read and
    // resumed.
    if registry.get(run_id).is_none() {
        registry.put_back(previous);
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn start_with_seed(
    registry: &mut WorkflowRegistry,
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
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    subagent_config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    cancellation: &CancellationToken,
    allowed_tools: Option<&HashSet<String>>,
    model_image_resize: Option<&crate::runtime::ModelImageResizeOptions>,
    reviewer: Option<&dyn AutoReviewer>,
    hooks: &ScriptHooks,
) -> ToolResult {
    let Some(source) = input
        .get("script")
        .or_else(|| input.get("code"))
        .and_then(Value::as_str)
    else {
        return error_result("workflow start requires a string field `script`");
    };
    let background = queue.and_then(AgentQueueHandle::background_sender);
    let yield_time = match parse_yield_time(
        input,
        "yield_time_ms",
        background.as_ref().map(|_| WORKFLOW_INITIAL_WAIT),
    ) {
        Ok(yield_time) => yield_time,
        Err(error) => return error_result(format!("{error:#}")),
    };
    let parsed = match parse_source(source) {
        Ok(source) => source,
        Err(error) => return error_result(format!("{error:#}")),
    };
    let workflow_args = input
        .get("args")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let args_json = match serde_json::to_string(&workflow_args) {
        Ok(json) => json,
        Err(error) => return error_result(format!("could not encode workflow args: {error}")),
    };
    let args_json_literal = match serde_json::to_string(&args_json) {
        Ok(json) => json,
        Err(error) => return error_result(format!("could not serialize workflow args: {error}")),
    };

    let mut definitions = match tools::definitions_for(allowed_tools) {
        Ok(definitions) => definitions,
        Err(error) => return error_result(format!("workflow tool setup failed: {error:#}")),
    };
    if !permissions.web_search.enabled() {
        definitions.retain(|tool| tool.name != "web_search");
    }
    definitions.retain(|tool| WORKFLOW_TOOLS.contains(&tool.name.as_str()));
    let manifest = definitions
        .into_iter()
        .map(|mut tool| {
            if tool.name == "agent" {
                // A workflow can use a child result to compute a later step.
                tool.input_schema["properties"]["background"] = serde_json::json!({
                    "type": "boolean",
                    "description": "true returns a launch receipt. false waits for the result, as the agent helper does by default."
                });
                tool.description.push_str(" In a workflow, use `await agent(input)` to wait for the result.");
            }
            WorkflowToolManifestEntry {
                js_name: to_codemode_identifier(&tool.name),
                name: tool.name,
                description: tool.description,
                input_schema: tool.input_schema,
            }
        })
        .collect::<Vec<_>>();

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
    let resume_meta = WorkflowResumeMeta::new(
        source.to_owned(),
        workflow_args,
        prior_agent_steps,
        prior_subagents,
    );
    let deadline = parsed.timeout.map(|timeout| TokioInstant::now() + timeout);
    let job = WorkflowJob {
        title,
        workflow: WorkflowSubagents::default(),
        resume_meta,
        call_id: call_id.to_owned(),
        parsed,
        manifest,
        args_json_literal,
        root: root.to_path_buf(),
        workspace: workspace.clone(),
        command_executor: Arc::clone(command_executor),
        permissions: permissions.clone(),
        interaction: interaction.map(InteractionClient::for_background),
        session_allowed_tools: session_allowed_tools.clone(),
        initial_grants: session_allowed_tools.clone(),
        mcp: mcp.clone(),
        subagent_config: subagent_config.clone(),
        background_subagents: background_subagents.cloned(),
        cancellation: cancellation.clone(),
        model_image_resize: model_image_resize.cloned(),
        hooks: hooks.clone(),
        started_at,
        started_at_ms,
        deadline,
    };

    if let Some(yield_time) = yield_time {
        if !registry.prepare_slot() {
            return error_result(
                "Too many active workflow runs in this session. Collect or cancel a run first.",
            );
        }
        let record = match spawn_workflow_run(registry, job, existing_id) {
            Ok(record) => record,
            Err(error) => return error_result(format!("Could not save workflow start: {error:#}")),
        };
        match wait_for_run(&record, yield_time.min(WORKFLOW_OUTPUT_WAIT_LIMIT)).await {
            Some((outcome, apply_effects)) => {
                let result =
                    consume_run_outcome(outcome, apply_effects, session_allowed_tools, emit_event);
                let result = remember_run_result(&record, result, apply_effects);
                workflow_view(&record, result, true)
            }
            None => {
                if let Some(target) = background
                    && target.watch(workflow_completion(Arc::clone(&record)))
                {
                    record.watched.store(true, Ordering::Release);
                }
                let result = pending_run_result(&record);
                workflow_view(&record, result, false)
            }
        }
    } else {
        let shared = Arc::new(Mutex::new(WorkflowRunShared::default()));
        let workflow = job.workflow.clone();
        let resume_meta = job.resume_meta.clone();
        let mut outcome = run_workflow_job(
            job,
            shared,
            LiveWorkflowEvents { sink: emit_event },
            reviewer,
        )
        .await;
        workflow.close();
        if outcome.result.is_error || cancellation.is_cancelled() {
            workflow.cancel();
            workflow.wait_for_exit().await;
        } else {
            let shutdown = tokio::select! {
                biased;
                () = cancellation.cancelled() => Some("Script aborted while waiting for subagents."),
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
        resume_meta.report_background_failure(&workflow, &mut outcome.result);
        if !outcome.result.is_error && !cancellation.is_cancelled() {
            release_held_changes(&workflow, background_subagents, &mut outcome.result).await;
        }
        let result = consume_run_outcome(outcome, true, session_allowed_tools, emit_event);
        let id = format!("wf-{}", uuid::Uuid::new_v4());
        format_workflow_result(
            &id,
            cancellation.is_cancelled(),
            &workflow.snapshots(),
            result,
            true,
        )
    }
}

/// Wait for a background workflow run to finish, up to `yield_time_ms`.
pub(crate) async fn result(
    registry: &WorkflowRegistry,
    input: &Value,
    session_allowed_tools: &mut HashSet<String>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> ToolResult {
    let Some(run_id) = input.get("run_id").and_then(Value::as_str) else {
        return error_result("workflow result requires a string field `run_id`");
    };
    let yield_time = match parse_yield_time(input, "yield_time_ms", Some(Duration::ZERO)) {
        Ok(yield_time) => yield_time
            .unwrap_or_default()
            .min(WORKFLOW_RESULT_WAIT_LIMIT),
        Err(error) => return error_result(format!("{error:#}")),
    };
    let Some(record) = registry.get(run_id) else {
        if let Some(result) = registry.restored_result(run_id, true) {
            return result;
        }
        return unknown_run_result(run_id);
    };
    let record = record.as_ref();
    let result = match wait_for_run(record, yield_time).await {
        Some((outcome, apply_effects)) => {
            let result =
                consume_run_outcome(outcome, apply_effects, session_allowed_tools, emit_event);
            remember_run_result(record, result, apply_effects)
        }
        None => pending_run_result(record),
    };
    workflow_view(record, result, true)
}

/// Cancel a background workflow run and return its partial output and subagent state.
pub(crate) async fn cancel(
    registry: &mut WorkflowRegistry,
    input: &Value,
    session_allowed_tools: &mut HashSet<String>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> ToolResult {
    let Some(run_id) = input.get("run_id").and_then(Value::as_str) else {
        return error_result("workflow cancel requires a string field `run_id`");
    };
    let Some(record) = registry.get(run_id) else {
        if let Some(result) = registry.restored_result(run_id, true) {
            return result;
        }
        return unknown_run_result(run_id);
    };
    let record = record.as_ref();
    if record
        .shared
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .outcome
        .is_none()
    {
        record.workflow.cancel();
        record.cancellation.cancel();
        return workflow_view(record, pending_run_result(record), true);
    }
    if let Some((outcome, apply_effects)) = claim_run_outcome(record) {
        let result = consume_run_outcome(outcome, apply_effects, session_allowed_tools, emit_event);
        let result = remember_run_result(record, result, apply_effects);
        return workflow_view(record, result, true);
    }
    record.workflow.cancel();
    record.cancellation.cancel();
    record.abort.abort();
    let result = terminated_run_result(record);
    registry.remove(run_id);
    result
}

/// Return a progress fingerprint for an active, watched workflow run so
/// repeated status/result polls without forward progress can be throttled.
///
/// Returns `None` when the run is unknown, unwatched, or already terminal so
/// fetching completed results or unwatched runs is never short-circuited.
pub(crate) fn poll_fingerprint(registry: &WorkflowRegistry, run_id: &str) -> Option<String> {
    let record = registry.get(run_id)?;
    if !record.watched.load(Ordering::Acquire) {
        return None;
    }
    let (admitted, output_len, finished) = {
        let shared = record
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            shared.admitted,
            shared.partial_output.len(),
            shared.outcome.is_some(),
        )
    };
    if finished {
        return None;
    }
    let cancelling = record.cancellation.is_cancelled();
    let runs = record.workflow.snapshots();
    let mut completed_steps = 0usize;
    let mut active_steps = 0usize;
    let mut turns = 0u64;
    let mut tool_calls = 0u64;
    let mut log_entries = 0usize;
    let mut last_progress_ms = 0u64;
    for run in &runs {
        for step in &run.steps {
            if step.status.is_terminal() {
                completed_steps += 1;
            } else {
                active_steps += 1;
            }
            turns += u64::from(step.turns);
            tool_calls += u64::from(step.tool_calls);
            log_entries += step.log.len();
            last_progress_ms = last_progress_ms.max(step.last_progress_at_ms.unwrap_or(0));
        }
    }
    let status = if cancelling {
        "cancelling"
    } else if admitted {
        "running"
    } else {
        "queued"
    };
    Some(format!(
        "{status}:{admitted}:{output_len}:{}:{completed_steps}:{active_steps}:{turns}:{tool_calls}:{log_entries}:{last_progress_ms}",
        runs.len()
    ))
}

/// Read a workflow run's status without claiming its outcome or applying effects.
pub(crate) fn status(registry: &WorkflowRegistry, input: &Value) -> ToolResult {
    let Some(run_id) = input.get("run_id").and_then(Value::as_str) else {
        return error_result("workflow status requires a string field `run_id`");
    };
    let Some(record) = registry.get(run_id) else {
        return registry
            .restored_result(run_id, false)
            .unwrap_or_else(|| unknown_run_result(run_id));
    };
    let outcome = record
        .shared
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .outcome
        .clone();
    let result = match outcome {
        Some(outcome) => outcome.result.clone(),
        None => pending_run_result(&record),
    };
    workflow_view(&record, result, false)
}

fn spawn_workflow_run(
    registry: &mut WorkflowRegistry,
    mut job: WorkflowJob,
    existing_id: Option<String>,
) -> Result<Arc<WorkflowRunRecord>> {
    let id = existing_id.unwrap_or_else(|| format!("wf-{}", uuid::Uuid::new_v4()));
    let title = job.title.clone();
    let started_at_ms = job.started_at_ms;
    let resume_meta = job.resume_meta.clone();
    let history = if let Some(directory) = &registry.workflow_storage {
        let saved = WorkflowRecord {
            id: id.clone(),
            title: title.clone(),
            call_id: job.call_id.clone(),
            started_at_ms,
            script: Some(resume_meta.script.clone()),
            args: resume_meta.args.clone(),
            agent_steps: resume_meta.snapshot_steps(),
            outcome: None,
        };
        saved.save(directory)?;
        resume_meta.attach_persistence(directory.clone(), saved.clone());
        Some((directory.clone(), saved))
    } else {
        None
    };

    job.subagent_config.origin = Some(id.clone());
    let started_at = job.started_at;
    let deadline = job.deadline;
    let cancellation = CancellationToken::new();
    let parent_cancellation = std::mem::replace(&mut job.cancellation, cancellation.clone());
    let task_cancellation = cancellation.clone();
    let shared = Arc::new(Mutex::new(WorkflowRunShared::default()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let task_shared = Arc::clone(&shared);
    let task_notify = Arc::clone(&notify);
    let workflow = job.workflow.clone();
    let task_workflow = workflow.clone();
    let task_subagents = job.background_subagents.clone();
    let task_resume = resume_meta.clone();
    let task_history = history.clone();

    let handle = tokio::spawn(async move {
        let mut run = Box::pin(run_workflow_job(
            job,
            Arc::clone(&task_shared),
            BufferedWorkflowEvents::default(),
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

        task_workflow.close();
        if outcome.result.is_error || task_cancellation.is_cancelled() {
            task_workflow.cancel();
            task_workflow.wait_for_exit().await;
        } else {
            let shutdown = tokio::select! {
                biased;
                () = task_cancellation.cancelled() => Some("Script aborted while waiting for subagents."),
                () = parent_cancellation.cancelled() => {
                    task_cancellation.cancel();
                    Some("Script aborted while waiting for subagents.")
                }
                () = task_workflow.wait_for_exit() => None,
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
                task_workflow.cancel();
                task_workflow.wait_for_exit().await;
            }
        }
        task_resume.report_background_failure(&task_workflow, &mut outcome.result);
        let settled_elapsed = elapsed_ms(started_at);
        let mut completed = !outcome.result.is_error && !task_cancellation.is_cancelled();
        if let Some((directory, mut saved)) = task_history {
            saved.agent_steps = task_resume.snapshot_steps();
            saved.outcome = Some(WorkflowOutcome {
                result: outcome.result.clone(),
                subagents: task_workflow.snapshots(),
                cancelled: task_cancellation.is_cancelled(),
                elapsed_ms: settled_elapsed,
            });
            let saved = tokio::task::spawn_blocking(move || saved.save(&directory)).await;
            if let Err(error) = saved
                .context("workflow save task failed")
                .and_then(|result| result)
            {
                log::warn!("vanora: could not save workflow result: {error:#}");
                completed = false;
                append_workflow_note(
                    &mut outcome.result,
                    "The result could not be saved and is available only in this session.",
                );
            }
        }
        // A run not recorded as completed can be resumed. Its finished steps
        // then replay their results, which name these checkouts.
        if completed {
            release_held_changes(&task_workflow, task_subagents.as_ref(), &mut outcome.result)
                .await;
        }
        let mut state = task_shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.finished_elapsed_ms = Some(settled_elapsed);
        state.outcome = Some(Arc::new(outcome));
        drop(state);
        task_notify.notify_waiters();
    });

    let record = Arc::new(WorkflowRunRecord {
        id: id.clone(),
        title,
        cancellation,
        abort: handle.abort_handle(),
        shared,
        notify,
        watched: AtomicBool::new(false),
        started_at,
        started_at_ms,
        workflow,
        history,
        resume: resume_meta,
    });
    lock_runs(&registry.runs).insert(id, Arc::clone(&record));
    Ok(record)
}

async fn run_workflow_job<S: WorkflowEventSink>(
    mut job: WorkflowJob,
    shared: Arc<Mutex<WorkflowRunShared>>,
    mut sink: S,
    reviewer: Option<&dyn AutoReviewer>,
) -> WorkflowRunOutcome {
    let started_at = job.started_at;
    let deadline = job.deadline;
    let worker = match WORKFLOW_WORKER_POOL
        .acquire(deadline, &job.cancellation)
        .await
    {
        Ok(worker) => worker,
        Err(WorkerAdmissionError::Aborted) => {
            return job.into_outcome(
                worker_admission_result(started_at, "Script aborted: Execution aborted".to_owned()),
                sink.into_events(),
            );
        }
        Err(WorkerAdmissionError::TimedOut) => {
            let message = match job.parsed.timeout {
                Some(timeout) if timeout <= SCRIPT_WORKER_WAIT => format!(
                    "Script timed out: Execution timed out after {} ms while waiting for a free workflow worker",
                    timeout.as_millis()
                ),
                _ => format!(
                    "No workflow worker became free within {} seconds. All {} workflow workers in this process are busy. Capacity becomes available as runs finish.",
                    SCRIPT_WORKER_WAIT.as_secs(),
                    WORKFLOW_WORKER_POOL.limit()
                ),
            };
            return job.into_outcome(
                worker_admission_result(started_at, message),
                sink.into_events(),
            );
        }
    };

    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .admitted = true;

    let manifest_json_literal =
        match serde_json::to_string(&job.manifest).and_then(|json| serde_json::to_string(&json)) {
            Ok(json) => json,
            Err(error) => {
                return job.into_outcome(
                    error_result(format!("serialize workflow tool list: {error}")),
                    sink.into_events(),
                );
            }
        };
    let code_literal = match serde_json::to_string(&job.parsed.code) {
        Ok(json) => json,
        Err(error) => {
            return job.into_outcome(
                error_result(format!("serialize workflow source: {error}")),
                sink.into_events(),
            );
        }
    };
    let rendered_source = render_workflow_source(
        &manifest_json_literal,
        &job.args_json_literal,
        &code_literal,
    );

    let (sender, mut receiver) = mpsc::channel::<NestedToolCall>(MAX_TOOL_QUEUE);
    let (output_sender, mut output_receiver) = mpsc::unbounded_channel::<String>();
    let call_ids = Arc::new(AtomicUsize::new(0));
    let runtime_stopped = Arc::new(AtomicBool::new(false));
    let (stop_sender, stop_receiver) = oneshot::channel();
    let _stop_on_drop = StopRuntimeOnDrop(Arc::clone(&runtime_stopped));
    let script_cancellation = CancellationToken::new();
    if job.cancellation.is_cancelled() {
        script_cancellation.cancel();
    }
    let runtime_input = ScriptRuntimeInput {
        source: rendered_source,
        call_id_prefix: "workflow",
        sender,
        model_sender: None,
        discovery: None,
        output_sender,
        call_ids: Arc::clone(&call_ids),
        cancellation: script_cancellation.clone(),
        deadline,
        runtime_stopped: Arc::clone(&runtime_stopped),
        stop_receiver,
    };

    let (script_tx, script) = oneshot::channel();
    let spawn_result = std::thread::Builder::new()
        .name("vanora-workflow-js".to_owned())
        .spawn(move || {
            let _worker = worker;
            let outcome = match tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
            {
                Ok(runtime) => runtime.block_on(run_script(runtime_input)),
                Err(error) => Err(ScriptFailure::Sandbox(format!(
                    "create isolated workflow runtime: {error}"
                ))),
            };
            let _ = script_tx.send(outcome);
        });
    if let Err(error) = spawn_result {
        return job.into_outcome(
            error_result(format!("could not spawn workflow worker thread: {error}")),
            sink.into_events(),
        );
    }
    tokio::pin!(script);
    let mut stop_sender = Some(stop_sender);
    let mut output_events = ToolOutputEventEmitter::new(&job.call_id);
    let mut output_receiver_open = true;
    let mut streamed_output = String::new();
    let mut calls: Vec<ScriptNestedCall> = Vec::new();
    let mcp_snapshot = Arc::new(job.mcp.clone());
    let (nested_event_sender, mut nested_event_receiver) = mpsc::unbounded_channel::<AgentEvent>();
    let mut nested_event_receiver_open = true;
    let mut running: FuturesUnordered<NestedCallFuture<'_>> = FuturesUnordered::new();
    let mut subagent_running: FuturesUnordered<SubagentCallFuture<'_>> = FuturesUnordered::new();
    let mut tool_receiver_open = true;
    let approval_lifetime = job.permissions.approval_lifetime.clone();
    let mut agent_call_ordinals: HashMap<String, usize> = HashMap::new();

    let response = loop {
        tokio::select! {
            biased;
            _ = approval_lifetime.cancelled() => {
                script_cancellation.cancel();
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
                                "could not emit workflow output: {error:#}"
                            )));
                        }
                    }
                    None => output_receiver_open = false,
                }
            }
            event = nested_event_receiver.recv(), if nested_event_receiver_open => {
                match event {
                    Some(event) => {
                        if let Err(error) = sink.emit(event) {
                            stop_runtime(&runtime_stopped, &mut stop_sender);
                            break Err(ScriptFailure::Sandbox(format!(
                                "could not emit workflow output: {error:#}"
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
                        script_cancellation.is_cancelled(),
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
                        script_cancellation.is_cancelled(),
                    );
                    for grant in grants {
                        job.session_allowed_tools.insert(grant);
                    }
                    let _ = reply_sender.send(reply);
                }
            }
            // A script may end without waiting for its calls. Those that have
            // ended by then are recorded above.
            result = &mut script => {
                break match result {
                    Ok(result) => result,
                    Err(error) => Err(ScriptFailure::Sandbox(format!(
                        "isolated workflow task failed: {error}"
                    ))),
                };
            }
            nested = receiver.recv(), if tool_receiver_open => {
                let Some(nested) = nested else {
                    tool_receiver_open = false;
                    continue;
                };
                let Some(tool) = job.manifest.iter().find(|tool| tool.name == nested.name) else {
                    let _ = nested.reply.send(BridgeReply {
                        ok: false,
                        value: None,
                        error: Some(format!(
                            "tool {:?} is not available inside workflow",
                            nested.name
                        )),
                    });
                    continue;
                };

                let record_index = calls.len();
                let nested_started_at = StdInstant::now();
                calls.push(ScriptNestedCall {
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
                let authorized = tokio::select! {
                    biased;
                    _ = approval_lifetime.cancelled() => {
                        script_cancellation.cancel();
                        stop_runtime(&runtime_stopped, &mut stop_sender);
                        break Err(ScriptFailure::Sandbox("the session's permission settings changed".to_owned()));
                    }
                    _ = job.cancellation.cancelled() => {
                        script_cancellation.cancel();
                        stop_runtime(&runtime_stopped, &mut stop_sender);
                        break Err(ScriptFailure::Aborted);
                    }
                    _ = until_deadline(deadline) => {
                        script_cancellation.cancel();
                        stop_runtime(&runtime_stopped, &mut stop_sender);
                        break Err(ScriptFailure::Timeout);
                    }
                    result = async {
                        job.hooks.prepare_call(&mut nested_call, &tool.input_schema, &job.root).await?;
                        tools::authorize(
                            &nested_call,
                            &job.root,
                            &mut job.permissions,
                            job.interaction.as_ref(),
                            &mut job.session_allowed_tools,
                            &script_cancellation,
                            reviewer,
                        ).await.map_err(|error| NestedRefusal::permission(&error))
                    } => result,
                };
                let hooks = job.hooks.clone();
                let hooked_call = nested_call.clone();
                let reply_sender = nested.reply;
                let root = job.root.clone();
                let authorized = match authorized {
                    Ok(authorized) => authorized,
                    Err(refusal) => {
                        running.push(Box::pin(async move {
                            let mut result = ToolResult::text(refusal.message, true);
                            if refusal.after_hooks {
                                result = hooks.finish_call(&hooked_call, &root, result).await;
                            }
                            (record_index, reply_sender, result, nested_started_at)
                        }));
                        continue;
                    }
                };
                if nested_call.name == "agent" {
                    let mut call = authorized.into_call();
                    let step_key = canonical_workflow_agent_key(&call.input);
                    let ordinal = {
                        let counter = agent_call_ordinals.entry(step_key.clone()).or_insert(0);
                        let current = *counter;
                        *counter += 1;
                        current
                    };
                    if let Some(prior) = job.resume_meta.find_prior(&step_key, ordinal) {
                        let live = job.background_subagents.as_ref()
                            .and_then(|manager| manager.snapshot(&prior.task_id).ok());
                        let snapshot = live.clone()
                            .or_else(|| job.resume_meta.find_prior_snapshot(&prior.task_id));
                        let previously_background = prior.background || call.input.get("background")
                            .and_then(Value::as_bool).unwrap_or(true);
                        let cached = if previously_background {
                            // Older records could cache the launch receipt. Only the
                            // settled child supplies the result of a background call.
                            snapshot.as_ref().filter(|run| run.status == BackgroundSubagentStatus::Completed)
                                .and_then(settled_agent_output)
                        } else if snapshot.as_ref().is_none_or(|run| run.status == BackgroundSubagentStatus::Completed) {
                            prior.completed_output.clone().map(|output| (output, prior.completed_value.clone()))
                                .or_else(|| snapshot.as_ref().and_then(settled_agent_output))
                        } else {
                            None
                        };
                        if let Some((output, value)) = cached {
                            if let Some(snapshot) = snapshot {
                                job.workflow.attach_settled(snapshot);
                            }
                            // The earlier attempt left this step's checkout
                            // for the steps that now follow.
                            if let Some(saved) = job.background_subagents.as_ref()
                                .and_then(|manager| manager.recovery_checkpoint(&prior.task_id))
                            {
                                for container in saved.worktree_containers() {
                                    job.workflow.hold_checkout(container.clone());
                                }
                            }
                            job.resume_meta.record_completed(
                                step_key.clone(),
                                ordinal,
                                (!prior.task_id.is_empty()).then(|| prior.task_id.clone()),
                                output.clone(),
                                value.clone(),
                            );
                            let mut cached = ToolResult::text(output, false);
                            cached.codemode_value = value;
                            running.push(Box::pin(async move {
                                let result = hooks.finish_call(&hooked_call, &root, cached).await;
                                (record_index, reply_sender, result, nested_started_at)
                            }));
                            continue;
                        }
                        if live.is_some() {
                            call.input = serde_json::json!({
                                "resume": prior.task_id,
                                "background": false,
                            });
                        }
                    }
                    let background_call = call.input.get("background").and_then(Value::as_bool).unwrap_or(true);
                    let workspace = job.workspace.clone();
                    let command_executor = Arc::clone(&job.command_executor);
                    let interaction = job.interaction.clone();
                    let allowed_snapshot = job.session_allowed_tools.clone();
                    let config = job.subagent_config.clone();
                    let background = job.background_subagents.clone();
                    let cancellation = script_cancellation.clone();
                    let resume_meta = job.resume_meta.clone();
                    let mut subagent_permission = crate::runtime::tools::ChildPermission::inherit(&job.permissions);
                    subagent_permission.workflow = Some(job.workflow.clone());
                    let step_key_for_start = step_key.clone();
                    let meta_for_start = resume_meta.clone();
                    subagent_permission.on_task_started = Some(Arc::new(move |task_id: &str| {
                        meta_for_start.record_started(
                            step_key_for_start.clone(),
                            ordinal,
                            task_id.to_owned(),
                            background_call,
                        );
                    }));
                    subagent_running.push(Box::pin(async move {
                        // Workflow manages its own completion notification; nested child
                        // subagents must not push individual notifications to the parent queue.
                        let (result, grants) = tools::execute_subagent_nested(
                            "start".to_owned(),
                            call,
                            root.clone(),
                            workspace,
                            command_executor,
                            subagent_permission,
                            interaction,
                            allowed_snapshot,
                            config,
                            background,
                            None,
                            cancellation.clone(),
                        )
                        .await;
                        if !background_call && !result.is_error && !cancellation.is_cancelled() {
                            let task_id = result
                                .details
                                .as_ref()
                                .and_then(|details| details.get("taskId"))
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            resume_meta.record_completed(
                                step_key,
                                ordinal,
                                task_id,
                                result.content.clone(),
                                result.codemode_value.clone(),
                            );
                        }
                        // A replayed step passes these hooks again, so the
                        // record above keeps the result as it was.
                        let result = hooks.finish_call(&hooked_call, &root, result).await;
                        (record_index, reply_sender, result, nested_started_at, grants)
                    }));
                    continue;
                }

                let event_sender = nested_event_sender.clone();
                let mcp_snapshot = Arc::clone(&mcp_snapshot);
                let workspace = job.workspace.clone();
                let command_executor = Arc::clone(&job.command_executor);
                let interaction = job.interaction.clone();
                let cancellation = script_cancellation.clone();
                let model_image_resize = job.model_image_resize.clone();
                running.push(Box::pin(async move {
                    let mut nested_emit_event = |event| {
                        event_sender.send(event).map_err(|_| {
                            anyhow::anyhow!("workflow event receiver closed")
                        })
                    };
                    let result = tools::execute_parallel_tool(
                        authorized,
                        &root,
                        &workspace,
                        &command_executor,
                        interaction.as_ref(),
                        None,
                        mcp_snapshot.as_ref(),
                        &cancellation,
                        model_image_resize.as_ref(),
                        &mut nested_emit_event,
                    )
                    .await;
                    let result = hooks.finish_call(&hooked_call, &root, result).await;
                    (record_index, reply_sender, result, nested_started_at)
                }));
            }
            _ = job.cancellation.cancelled() => {
                script_cancellation.cancel();
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(ScriptFailure::Aborted);
            }
            _ = until_deadline(deadline) => {
                script_cancellation.cancel();
                stop_runtime(&runtime_stopped, &mut stop_sender);
                break Err(ScriptFailure::Timeout);
            }
        }
    };
    script_cancellation.cancel();
    drop(running);
    drop(subagent_running);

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
    let error;

    match response {
        Ok(raw) => match read_script_response(&raw, "workflow") {
            Ok((response, items)) => {
                succeeded = response.get("ok").and_then(Value::as_bool) == Some(true);
                output_items = items;
                error = response
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if succeeded && let Some(value) = response.get("value") {
                    let rendered = match value {
                        Value::String(text) => text.clone(),
                        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
                    };
                    output_items.push(ScriptOutputItem::Text {
                        text: rendered.clone(),
                        console: false,
                    });
                    shared
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .partial_output
                        .push_str(&format!("{rendered}\n"));
                    if let Err(error) =
                        output_events.push(&format!("{rendered}\n"), &mut |event| sink.emit(event))
                    {
                        return job.into_outcome(
                            error_result(format!("could not emit workflow output: {error:#}")),
                            sink.into_events(),
                        );
                    }
                }
            }
            Err(message) => error = Some(message),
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
        output_items.push(ScriptOutputItem::Text {
            text: streamed_output,
            console: false,
        });
    }

    if let Err(error) = output_events.finish(&mut |event| sink.emit(event)) {
        return job.into_outcome(
            error_result(format!("could not emit workflow output: {error:#}")),
            sink.into_events(),
        );
    }

    let max_output_tokens = job.parsed.max_output_tokens;
    job.into_outcome(
        finish_script_result(
            succeeded,
            wall_time,
            output_items,
            error,
            None,
            &calls,
            max_output_tokens,
        ),
        sink.into_events(),
    )
}

fn claim_run_outcome(record: &WorkflowRunRecord) -> Option<(WorkflowRunOutcome, bool)> {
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

fn remember_run_result(
    record: &WorkflowRunRecord,
    result: ToolResult,
    applied: bool,
) -> ToolResult {
    if applied {
        record
            .shared
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .delivered = Some(result.clone());
        if let Some((directory, saved)) = &record.history {
            let mut saved = saved.clone();
            saved.agent_steps = record.resume.snapshot_steps();
            saved.outcome = Some(WorkflowOutcome {
                result: result.clone(),
                subagents: record.workflow.snapshots(),
                cancelled: record.cancellation.is_cancelled(),
                elapsed_ms: elapsed_ms(record.started_at),
            });
            if let Err(error) = saved.save(directory) {
                log::warn!(
                    "vanora: could not save collected workflow {}: {error:#}",
                    record.id
                );
            }
        }
    }
    result
}

async fn wait_for_run(
    record: &WorkflowRunRecord,
    timeout: Duration,
) -> Option<(WorkflowRunOutcome, bool)> {
    let deadline = TokioInstant::now() + timeout;
    loop {
        if let Some(outcome) = claim_run_outcome(record) {
            return Some(outcome);
        }
        if timeout.is_zero() {
            return None;
        }
        let notified = record.notify.notified();
        if let Some(outcome) = claim_run_outcome(record) {
            return Some(outcome);
        }
        tokio::select! {
            _ = notified => {}
            _ = sleep_until(deadline) => return claim_run_outcome(record),
        }
    }
}

fn consume_run_outcome(
    outcome: WorkflowRunOutcome,
    apply_effects: bool,
    session_allowed_tools: &mut HashSet<String>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> ToolResult {
    let WorkflowRunOutcome {
        result,
        session_allowed_tools: grants,
        permissions,
        events,
    } = outcome;
    if !apply_effects {
        return result;
    }
    for event in events {
        if let Err(error) = emit_event(event) {
            return error_result(format!("could not emit workflow output: {error:#}"));
        }
    }
    if permissions.approval_lifetime.is_cancelled() {
        return result;
    }
    session_allowed_tools.extend(grants);
    result
}

fn elapsed_ms(started_at: StdInstant) -> u64 {
    started_at
        .elapsed()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Use the same result and one-time effects as an explicit result read. Calls
/// made after a manual collection have no further model input to deliver.
pub(crate) fn collect_completion(
    registry: &WorkflowRegistry,
    run_id: &str,
    session_allowed_tools: &mut HashSet<String>,
    mut emit_event: impl FnMut(AgentEvent) -> Result<()>,
) -> Option<String> {
    let record = registry.get(run_id)?;
    let (outcome, apply_effects) = claim_run_outcome(&record)?;
    if !apply_effects {
        return None;
    }
    let result = consume_run_outcome(outcome, true, session_allowed_tools, &mut emit_event);
    let result = tools::finalize_tool_result(remember_run_result(&record, result, true));
    let status = if result.is_error {
        "failed"
    } else {
        "finished"
    };
    let mut content = format!("Workflow {run_id} {status}.\n\n{}", result.content);
    if let Some(path) = result
        .details
        .as_ref()
        .and_then(|details| details["fullOutputPath"].as_str())
    {
        content.push_str(&format!("\nFull output: {path}"));
    }
    if result
        .ordered_content
        .iter()
        .flatten()
        .chain(result.content_blocks.iter())
        .any(|block| matches!(block, crate::runtime::model::PiInputContent::Image(_)))
    {
        content.push_str("\nUse workflow result to retrieve the images from this completed run.");
    }
    Some(content)
}

async fn workflow_completion(record: Arc<WorkflowRunRecord>) -> Option<BackgroundInput> {
    loop {
        let notified = record.notify.notified();
        let completed = {
            let state = record
                .shared
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.outcome.is_some()
        };
        if completed {
            return Some(BackgroundInput::WorkflowCompleted(record.id.clone()));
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
        format!("workflow field `{field}` must be an integer from 0 to {MAX_YIELD_MS}")
    })?;
    if milliseconds > MAX_YIELD_MS {
        bail!("workflow field `{field}` must be an integer from 0 to {MAX_YIELD_MS}");
    }
    Ok(Some(Duration::from_millis(milliseconds)))
}

fn unknown_run_result(run_id: &str) -> ToolResult {
    error_result(format!(
        "tool error: unknown or expired workflow run {run_id:?} in this session."
    ))
}

fn workflow_view(
    record: &WorkflowRunRecord,
    result: ToolResult,
    include_results: bool,
) -> ToolResult {
    format_workflow_result(
        &record.id,
        record.cancellation.is_cancelled(),
        &record.workflow.snapshots(),
        result,
        include_results,
    )
}

fn restored_workflow_result(record: &WorkflowRecord, include_results: bool) -> ToolResult {
    let Some(outcome) = &record.outcome else {
        let mut result = error_result(format!(
            "Workflow {} was interrupted before its result was saved. Saved progress is available through workflow action \"resume\" and run_id \"{}\".",
            record.id, record.id,
        ));
        result.details = Some(serde_json::json!({"run_id": record.id, "status": "interrupted"}));
        return result;
    };
    format_workflow_result(
        &record.id,
        outcome.cancelled,
        &outcome.subagents,
        outcome.result.clone(),
        include_results,
    )
}

/// Let go of the worktrees that the steps of a completed workflow left for
/// later steps, and tell the parent which changes it now has to settle.
async fn release_held_changes(
    workflow: &WorkflowSubagents,
    background_subagents: Option<&BackgroundSubagentManager>,
    result: &mut ToolResult,
) {
    let containers = workflow.take_checkouts();
    if containers.is_empty() {
        return;
    }
    let released = tokio::task::spawn_blocking(move || {
        delivery::release_held(&containers)
            .iter()
            .map(|changes| (changes.reference(), changes.describe()))
            .collect::<Vec<_>>()
    })
    .await;
    let released = match released {
        Ok(released) if released.is_empty() => return,
        Ok(released) => released,
        Err(error) => {
            log::warn!("vanora: could not release the worktrees of a workflow: {error}");
            return;
        }
    };
    let mut note = "Changes of this workflow that are not integrated:".to_owned();
    for (reference, line) in released {
        if let Some(manager) = background_subagents {
            manager.set_delivery(&reference, SubagentDeliveryState::Pending);
        }
        note.push('\n');
        note.push_str(&line);
    }
    note.push('\n');
    note.push_str(delivery::SETTLE_GUIDANCE);
    append_workflow_note(result, &note);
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
    runs: &[crate::runtime::subagent_runtime::BackgroundSubagentSnapshot],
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
                " Saved progress is available through workflow action \"resume\" and run_id \"{id}\"."
            ));
        }
    }
    let mut steps = Vec::new();
    for run in runs {
        for (index, step) in run.steps.iter().enumerate() {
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
            let reference = if run.steps.len() == 1 {
                run.task_id.clone()
            } else {
                run.subagent_ref(index)
            };
            result
                .content
                .push_str(&format!("\n- {reference} · {summary}"));
            let mut item = serde_json::json!({
                "taskId": run.task_id,
                "stepId": step.id,
                "agentRef": reference,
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

fn pending_run_result(record: &WorkflowRunRecord) -> ToolResult {
    let (admitted, mut output) = {
        let shared = record
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (shared.admitted, shared.partial_output.clone())
    };
    let watched = record.watched.load(Ordering::Acquire);
    let (status, heading) = if admitted {
        ("running", "Script running")
    } else {
        ("queued", "Script queued (waiting for a workflow worker)")
    };
    let wall_time = record.started_at.elapsed().as_secs_f64();
    let id = &record.id;
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    let next_step = if watched {
        tools::BACKGROUND_COMPLETION_GUIDANCE
    } else {
        "Status reports progress, result returns output, and cancel requests cancellation."
    };
    let mut details = serde_json::json!({
        "status": status,
        "run_id": id,
        "calls": [],
    });
    if watched {
        details["completionNotification"] = serde_json::json!(true);
    }
    ToolResult {
        content: format!(
            "{heading}\nrun_id: {id}\nWall time {wall_time:.1} seconds\nOutput:\n{output}{next_step}\n"
        ),
        is_error: false,
        content_blocks: Vec::new(),
        details: Some(details),
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

fn terminated_run_result(record: &WorkflowRunRecord) -> ToolResult {
    let mut output = record
        .shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .partial_output
        .clone();
    let wall_time = record.started_at.elapsed().as_secs_f64();
    let id = &record.id;
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    ToolResult {
        content: format!(
            "Script terminated\nrun_id: {id}\nWall time {wall_time:.1} seconds\nOutput:\n{output}"
        ),
        is_error: true,
        content_blocks: Vec::new(),
        details: Some(serde_json::json!({
            "status": "terminated",
            "run_id": id,
            "calls": [],
        })),
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::runtime::{PermissionMode, permissions::PermissionRules};

    use super::*;

    fn insert_synthetic_run(
        registry: &WorkflowRegistry,
        id: &str,
        watched: bool,
    ) -> Arc<tokio::sync::Notify> {
        let notify = Arc::new(tokio::sync::Notify::new());
        let shared = Arc::new(Mutex::new(WorkflowRunShared::default()));
        let handle = tokio::spawn(std::future::pending::<()>());
        let record = Arc::new(WorkflowRunRecord {
            id: id.to_owned(),
            title: None,
            cancellation: CancellationToken::new(),
            abort: handle.abort_handle(),
            shared,
            notify: Arc::clone(&notify),
            watched: AtomicBool::new(watched),
            started_at: StdInstant::now(),
            started_at_ms: now_ms(),
            workflow: WorkflowSubagents::default(),
            history: None,
            resume: WorkflowResumeMeta::new(String::new(), Value::Null, Vec::new(), Vec::new()),
        });
        lock_runs(&registry.runs).insert(id.to_owned(), record);
        notify
    }

    fn finished_outcome(text: &str) -> Arc<WorkflowRunOutcome> {
        let permissions = SessionPermissions::new(
            crate::runtime::legacy_permission_preset(PermissionMode::Allow),
            PermissionRules::empty(),
            false,
        );
        Arc::new(WorkflowRunOutcome {
            result: ToolResult::text(text.to_owned(), false),
            session_allowed_tools: HashSet::new(),
            permissions,
            events: Vec::new(),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn result_waits_past_one_second_and_caps_at_thirty_seconds() {
        let registry = WorkflowRegistry::default();
        let id = "wf-wait-cap";
        let notify = insert_synthetic_run(&registry, id, true);
        let runs = Arc::clone(&registry.runs);
        let record_id = id.to_owned();
        let finish = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let record = lock_runs(&runs).get(&record_id).cloned().unwrap();
            record
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .outcome = Some(finished_outcome("done after 1.5s"));
            notify.notify_waiters();
        });
        let mut allowed = HashSet::new();
        let mut emit_event = |_event: AgentEvent| Ok(());
        let completed = result(
            &registry,
            &json!({"run_id": id, "yield_time_ms": 5_000}),
            &mut allowed,
            &mut emit_event,
        )
        .await;
        finish.await.unwrap();
        assert!(!completed.is_error, "{}", completed.content);
        assert!(completed.content.contains("done after 1.5s"));
        assert_eq!(completed.details.as_ref().unwrap()["status"], "completed");

        let slow_id = "wf-wait-30s-cap";
        let _slow_notify = insert_synthetic_run(&registry, slow_id, true);
        let started = TokioInstant::now();
        let pending = result(
            &registry,
            &json!({"run_id": slow_id, "yield_time_ms": 60_000}),
            &mut allowed,
            &mut emit_event,
        )
        .await;
        assert_eq!(started.elapsed(), WORKFLOW_RESULT_WAIT_LIMIT);
        assert_eq!(pending.details.as_ref().unwrap()["status"], "queued");
    }

    #[tokio::test]
    async fn watched_pending_receipt_omits_polling_bait_and_sets_completion_notification() {
        let registry = WorkflowRegistry::default();
        insert_synthetic_run(&registry, "wf-watched", true);
        insert_synthetic_run(&registry, "wf-unwatched", false);

        let watched = status(&registry, &json!({"run_id": "wf-watched"}));
        assert!(
            watched
                .content
                .contains(tools::BACKGROUND_COMPLETION_GUIDANCE),
            "{}",
            watched.content
        );
        assert!(
            !watched.content.contains("Status reports progress"),
            "{}",
            watched.content
        );
        assert_eq!(
            watched.details.as_ref().unwrap()["completionNotification"],
            json!(true)
        );

        let unwatched = status(&registry, &json!({"run_id": "wf-unwatched"}));
        assert!(
            unwatched.content.contains("Status reports progress"),
            "{}",
            unwatched.content
        );
        assert!(
            unwatched
                .details
                .as_ref()
                .unwrap()
                .get("completionNotification")
                .is_none()
        );
    }

    #[tokio::test]
    async fn poll_fingerprint_tracks_active_watched_progress_only() {
        let registry = WorkflowRegistry::default();
        assert_eq!(poll_fingerprint(&registry, "missing"), None);

        insert_synthetic_run(&registry, "wf-unwatched", false);
        assert_eq!(poll_fingerprint(&registry, "wf-unwatched"), None);

        insert_synthetic_run(&registry, "wf-watched", true);
        let queued = poll_fingerprint(&registry, "wf-watched")
            .expect("watched active run returns a fingerprint");
        assert_eq!(
            poll_fingerprint(&registry, "wf-watched").as_deref(),
            Some(queued.as_str())
        );

        let record = registry.get("wf-watched").unwrap();
        record
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .admitted = true;
        let running = poll_fingerprint(&registry, "wf-watched")
            .expect("running watched run returns a fingerprint");
        assert_ne!(queued, running);

        record
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .partial_output
            .push_str("step 1 complete\n");
        let progressed = poll_fingerprint(&registry, "wf-watched")
            .expect("progressing watched run returns a fingerprint");
        assert_ne!(running, progressed);

        record
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .outcome = Some(finished_outcome("done"));
        assert_eq!(poll_fingerprint(&registry, "wf-watched"), None);
    }
}
