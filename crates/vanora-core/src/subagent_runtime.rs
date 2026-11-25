//! In-process orchestration for synchronous and background subagent work.
//!
//! Execution is supplied by the caller. The background registry uses the
//! active Tokio runtime and optionally mirrors bounded task metadata to a JSON
//! store so records survive process restarts. Restored tasks are reported as
//! interrupted; execution is never resumed.

use std::{
    collections::BTreeMap,
    fmt::Display,
    future::{Future, pending},
    io::Write,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::Poll,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use tokio::{
    runtime::Handle,
    sync::watch,
    time::{Instant, sleep_until},
};

use crate::{
    AgentQueueHandle, CancellationToken, PromptBehavior,
    subagent_request::{SubagentInvocation, SubagentTask},
};

/// Maximum number of tasks accepted for parallel or chained execution.
pub const MAX_SUBAGENT_TASKS: usize = 8;

/// Maximum number of concurrently polled parallel tasks.
pub const MAX_PARALLEL_SUBAGENTS: usize = 4;

/// Maximum number of background invocation records retained by one session.
pub const MAX_BACKGROUND_SUBAGENT_TASKS: usize = 64;

/// Maximum number of background invocations running at once in one session.
pub const MAX_ACTIVE_BACKGROUND_SUBAGENT_TASKS: usize = 8;

/// Maximum child agents running at once across every run in one session.
pub const MAX_ACTIVE_SUBAGENT_THREADS: usize = 8;

/// Maximum number of characters retained for a persisted prompt.
const MAX_PERSISTED_SUBAGENT_PROMPT_CHARS: usize = 4_000;

/// Maximum number of characters retained for a persisted result or error.
const MAX_PERSISTED_SUBAGENT_RESULT_CHARS: usize = 4_000;

const PERSISTED_SUBAGENT_TASK_VERSION: u32 = 1;

static NEXT_BACKGROUND_SUBAGENT_MANAGER_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_BACKGROUND_SUBAGENT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(1);

/// Current state of one background subagent invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundSubagentStatus {
    Running,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
    /// The process stopped while the task was still running. The record is
    /// retained for inspection, but execution is not resumed.
    Interrupted,
}

impl BackgroundSubagentStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Cancelling => "cancelling",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    pub(crate) fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Interrupted
        )
    }
}

/// Shape of the invocation retained with a background task record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundSubagentKind {
    Single,
    Parallel,
    Chain,
}

impl BackgroundSubagentKind {
    pub fn run_label(self) -> &'static str {
        match self {
            Self::Single | Self::Chain => "delegate",
            Self::Parallel => "batch",
        }
    }
}

/// State of one agent in a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentStepStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Skipped,
    Cancelled,
    Interrupted,
}

impl SubagentStepStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Running)
    }
}

/// One agent or lane in a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentStepSnapshot {
    pub id: String,
    pub agent: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    pub status: SubagentStepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
}

fn steps_from_specs(
    specs: &[BackgroundSubagentTaskSpec],
    status: SubagentStepStatus,
    started_at_ms: u64,
) -> Vec<SubagentStepSnapshot> {
    specs
        .iter()
        .enumerate()
        .map(|(index, task)| SubagentStepSnapshot {
            id: format!("step-{}", index + 1),
            agent: task.agent.clone(),
            prompt: task.prompt.clone(),
            cwd: task.cwd.clone(),
            status,
            model: task.model.clone(),
            model_source: task.model_source.clone(),
            branch: None,
            output: None,
            error: None,
            started_at_ms: Some(started_at_ms),
            ended_at_ms: None,
        })
        .collect()
}

/// One requested child task retained with a background task record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BackgroundSubagentTaskSpec {
    pub agent: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owns: Vec<String>,
    #[serde(default)]
    pub context: crate::SubagentContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<serde_json::Value>,
}

/// Caller-supplied metadata persisted before a background job is spawned.
#[derive(Clone, Debug)]
pub(crate) struct BackgroundSubagentStart {
    pub kind: BackgroundSubagentKind,
    pub tasks: Vec<BackgroundSubagentTaskSpec>,
    pub parent_session_id: Option<String>,
}

impl BackgroundSubagentStart {
    pub(crate) fn from_invocation(
        invocation: &SubagentInvocation,
        parent_session_id: Option<String>,
    ) -> Self {
        let (kind, tasks) = match invocation {
            SubagentInvocation::Single(task) => {
                (BackgroundSubagentKind::Single, vec![task.clone()])
            }
            SubagentInvocation::Parallel(tasks) => {
                (BackgroundSubagentKind::Parallel, tasks.clone())
            }
            SubagentInvocation::Chain(tasks) => (BackgroundSubagentKind::Chain, tasks.clone()),
        };
        Self {
            kind,
            tasks: tasks
                .into_iter()
                .map(|task| BackgroundSubagentTaskSpec {
                    agent: task.agent,
                    prompt: task.task,
                    cwd: task.cwd,
                    owns: task.owns,
                    context: task.context,
                    model: None,
                    model_source: None,
                    schema: task.schema,
                })
                .collect(),
            parent_session_id,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedBackgroundSubagentTask {
    task_id: String,
    kind: BackgroundSubagentKind,
    status: BackgroundSubagentStatus,
    tasks: Vec<BackgroundSubagentTaskSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_session_id: Option<String>,
    started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl PersistedBackgroundSubagentTask {
    fn from_start(task_id: String, start: BackgroundSubagentStart, started_at_ms: u64) -> Self {
        Self {
            task_id,
            kind: start.kind,
            status: BackgroundSubagentStatus::Running,
            tasks: start
                .tasks
                .into_iter()
                .map(|task| BackgroundSubagentTaskSpec {
                    agent: task.agent,
                    prompt: truncate_persisted_text(
                        &task.prompt,
                        MAX_PERSISTED_SUBAGENT_PROMPT_CHARS,
                    ),
                    cwd: task.cwd,
                    owns: task.owns,
                    context: task.context,
                    model: task.model,
                    model_source: task.model_source,
                    schema: task.schema,
                })
                .collect(),
            parent_session_id: start.parent_session_id,
            started_at_ms,
            ended_at_ms: None,
            result: None,
            error: None,
        }
    }

    fn snapshot(&self) -> BackgroundSubagentSnapshot {
        let step_status = match self.status {
            BackgroundSubagentStatus::Completed => SubagentStepStatus::Completed,
            BackgroundSubagentStatus::Failed => SubagentStepStatus::Failed,
            BackgroundSubagentStatus::Cancelled => SubagentStepStatus::Cancelled,
            BackgroundSubagentStatus::Interrupted => SubagentStepStatus::Interrupted,
            BackgroundSubagentStatus::Running | BackgroundSubagentStatus::Cancelling => {
                SubagentStepStatus::Interrupted
            }
        };
        let mut steps = steps_from_specs(&self.tasks, step_status, self.started_at_ms);
        for step in &mut steps {
            step.ended_at_ms = self.ended_at_ms;
        }
        BackgroundSubagentSnapshot {
            task_id: self.task_id.clone(),
            parent_session_id: self.parent_session_id.clone(),
            kind: self.kind,
            status: self.status,
            steps,
            output: self.result.clone(),
            error: self.error.clone(),
            started_at_ms: self.started_at_ms,
            ended_at_ms: self.ended_at_ms,
        }
    }

    fn mark_interrupted(&mut self, path: &Path, restored_at_ms: u64) {
        if self.status.is_terminal() {
            return;
        }
        self.status = BackgroundSubagentStatus::Interrupted;
        self.ended_at_ms = Some(restored_at_ms);
        self.error = Some(format!(
            "Background subagent task was interrupted when the previous process stopped; metadata was restored from {} but execution was not resumed.",
            path.display()
        ));
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedBackgroundSubagentFile {
    #[serde(default = "persisted_subagent_task_version")]
    version: u32,
    #[serde(default)]
    tasks: Vec<PersistedBackgroundSubagentTask>,
}

fn persisted_subagent_task_version() -> u32 {
    PERSISTED_SUBAGENT_TASK_VERSION
}

/// In-memory mirror of the on-disk task store. The mutex serializes task
/// starts, terminal updates, and file writes within one manager.
struct BackgroundSubagentPersistence {
    path: PathBuf,
    records: Mutex<BTreeMap<String, PersistedBackgroundSubagentTask>>,
}

impl BackgroundSubagentPersistence {
    fn load(path: PathBuf, restored_at_ms: u64) -> Self {
        let mut records = BTreeMap::new();
        match std::fs::read_to_string(&path) {
            Ok(source) => match serde_json::from_str::<PersistedBackgroundSubagentFile>(&source) {
                Ok(file) if file.version == PERSISTED_SUBAGENT_TASK_VERSION => {
                    for record in file.tasks {
                        if record.task_id.trim().is_empty() {
                            eprintln!(
                                "vanora: warning: ignoring background subagent task with an empty ID in {}",
                                path.display()
                            );
                            continue;
                        }
                        records.insert(record.task_id.clone(), record);
                    }
                }
                Ok(file) => eprintln!(
                    "vanora: warning: ignoring background subagent task store {} with unsupported version {}",
                    path.display(),
                    file.version
                ),
                Err(error) => eprintln!(
                    "vanora: warning: ignoring malformed background subagent task store {}: {error}",
                    path.display()
                ),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!(
                "vanora: warning: could not read background subagent task store {}: {error}",
                path.display()
            ),
        }

        let mut changed = false;
        for record in records.values_mut() {
            if !record.status.is_terminal() {
                record.mark_interrupted(&path, restored_at_ms);
                changed = true;
            }
        }
        changed |= prune_persisted_records(&mut records);

        let persistence = Self {
            path,
            records: Mutex::new(records),
        };
        if changed {
            let records = lock(&persistence.records);
            persistence.persist(&records);
        }
        persistence
    }

    fn upsert(&self, record: PersistedBackgroundSubagentTask) {
        let mut records = lock(&self.records);
        records.insert(record.task_id.clone(), record);
        prune_persisted_records(&mut records);
        self.persist(&records);
    }

    fn settle(&self, task_id: &str, snapshot: &BackgroundSubagentSnapshot, ended_at_ms: u64) {
        let mut records = lock(&self.records);
        let Some(record) = records.get_mut(task_id) else {
            return;
        };
        record.status = snapshot.status;
        record.ended_at_ms = Some(ended_at_ms);
        record.result = snapshot
            .output
            .as_deref()
            .map(|output| truncate_persisted_text(output, MAX_PERSISTED_SUBAGENT_RESULT_CHARS));
        record.error = snapshot
            .error
            .as_deref()
            .map(|error| truncate_persisted_text(error, MAX_PERSISTED_SUBAGENT_RESULT_CHARS));
        prune_persisted_records(&mut records);
        self.persist(&records);
    }

    fn persist(&self, records: &BTreeMap<String, PersistedBackgroundSubagentTask>) {
        let file = PersistedBackgroundSubagentFile {
            version: PERSISTED_SUBAGENT_TASK_VERSION,
            tasks: records.values().cloned().collect(),
        };
        if let Err(error) = write_persisted_file(&self.path, &file) {
            eprintln!(
                "vanora: warning: could not save background subagent task store {}: {error:#}",
                self.path.display()
            );
        }
    }
}

fn prune_persisted_records(
    records: &mut BTreeMap<String, PersistedBackgroundSubagentTask>,
) -> bool {
    let mut changed = false;
    while records.len() > MAX_BACKGROUND_SUBAGENT_TASKS {
        let removable = records
            .iter()
            .filter(|(_, record)| record.status.is_terminal())
            .min_by_key(|(_, record)| record.started_at_ms)
            .map(|(task_id, _)| task_id.clone());
        let Some(task_id) = removable else {
            break;
        };
        records.remove(&task_id);
        changed = true;
    }
    changed
}

fn truncate_persisted_text(text: &str, max_chars: usize) -> String {
    let mut characters = text.chars();
    let retained = characters.by_ref().take(max_chars).collect::<String>();
    if characters.next().is_some() {
        format!("{retained}\n[truncated]")
    } else {
        retained
    }
}

fn write_persisted_file(path: &Path, file: &PersistedBackgroundSubagentFile) -> Result<()> {
    let serialized =
        serde_json::to_vec_pretty(file).context("serialize background subagent task store")?;
    let parent = path
        .parent()
        .context("background subagent task store has no parent directory")?;
    std::fs::create_dir_all(parent).with_context(|| {
        format!(
            "create background subagent task directory {}",
            parent.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).with_context(
            || {
                format!(
                    "restrict permissions on background subagent task directory {}",
                    parent.display()
                )
            },
        )?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("background subagent task store has an invalid file name")?;

    let mut staged = None;
    let mut temporary_path = PathBuf::new();
    for _ in 0..16 {
        let sequence = NEXT_BACKGROUND_SUBAGENT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
        temporary_path = parent.join(format!(
            ".{file_name}.vanora-{}-{sequence}.tmp",
            std::process::id()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temporary_path) {
            Ok(created) => {
                staged = Some(created);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "create temporary background subagent task store {}",
                        temporary_path.display()
                    )
                });
            }
        }
    }
    let mut staged = staged.context("could not allocate a background subagent task store")?;
    let write_result = staged
        .write_all(&serialized)
        .and_then(|()| staged.sync_all())
        .with_context(|| {
            format!(
                "write background subagent task store {}",
                temporary_path.display()
            )
        });
    drop(staged);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temporary_path, path) {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(error)
            .with_context(|| format!("replace background subagent task store {}", path.display()));
    }
    #[cfg(unix)]
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .with_context(|| {
            format!(
                "sync background subagent task directory {}",
                parent.display()
            )
        })?;
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Queryable snapshot retained for a background invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundSubagentSnapshot {
    pub task_id: String,
    /// Ownership for session-scoped runtime views. Some older records have no owner.
    #[serde(skip)]
    pub parent_session_id: Option<String>,
    pub kind: BackgroundSubagentKind,
    pub status: BackgroundSubagentStatus,
    pub steps: Vec<SubagentStepSnapshot>,
    pub output: Option<String>,
    pub error: Option<String>,
    pub started_at_ms: u64,
    pub ended_at_ms: Option<u64>,
}

/// Final output from a background invocation. Per-agent failures are retained
/// as output while setting `is_error`, matching the synchronous tool result.
pub(crate) struct BackgroundSubagentResult {
    pub output: String,
    pub is_error: bool,
}

/// Handles supplied to the spawned job that executes a background task.
///
/// The inbox is an in-memory queue shared with the task registry. The job must
/// pass it to the child agent run so input submitted through
/// [`BackgroundSubagentManager::message`] is drained at the child's turn
/// boundaries.
pub(crate) struct BackgroundSubagentContext {
    cancellation: CancellationToken,
    inbox: AgentQueueHandle,
}

impl BackgroundSubagentContext {
    pub(crate) fn into_parts(self) -> (CancellationToken, AgentQueueHandle) {
        (self.cancellation, self.inbox)
    }
}

/// Result of submitting input to a background task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundSubagentMessageOutcome {
    /// The input was queued for delivery at the child run's next boundary.
    Accepted,
    /// The task was restored from persistence after a restart and is not
    /// executing, so there is no live inbox to receive the input.
    Interrupted,
    /// The task is cancelling or already finished.
    NotRunning(BackgroundSubagentStatus),
}

struct BackgroundSubagentTask {
    cancellation: CancellationToken,
    state: watch::Sender<BackgroundSubagentSnapshot>,
    /// Live inbox for a task started by this process. Restored and settled
    /// tasks have no inbox, so queued input is dropped with the task.
    inbox: Option<AgentQueueHandle>,
}

/// Cloneable handle for updating one run's snapshot as it executes.
#[derive(Clone)]
pub(crate) struct RunHandle {
    task_id: String,
    state: watch::Sender<BackgroundSubagentSnapshot>,
    active_threads: std::sync::Arc<Mutex<usize>>,
    reserved_threads: usize,
    released: std::sync::Arc<AtomicBool>,
}

impl RunHandle {
    pub(crate) fn task_id(&self) -> &str {
        &self.task_id
    }

    /// Build the terminal snapshot without publishing it. The caller persists
    /// this snapshot first, then publishes it, so a waiter never observes a
    /// terminal state whose record has not been written yet.
    fn terminal_snapshot(
        &self,
        status: BackgroundSubagentStatus,
        output: Option<String>,
        error: Option<String>,
    ) -> BackgroundSubagentSnapshot {
        let mut snapshot = self.state.borrow().clone();
        snapshot.status = status;
        snapshot.output = output;
        snapshot.error = error;
        snapshot.ended_at_ms = Some(now_ms());
        for step in &mut snapshot.steps {
            if !step.status.is_terminal() {
                step.status = match status {
                    BackgroundSubagentStatus::Completed => SubagentStepStatus::Completed,
                    BackgroundSubagentStatus::Failed => SubagentStepStatus::Failed,
                    BackgroundSubagentStatus::Cancelled => SubagentStepStatus::Cancelled,
                    BackgroundSubagentStatus::Interrupted => SubagentStepStatus::Interrupted,
                    BackgroundSubagentStatus::Running | BackgroundSubagentStatus::Cancelling => {
                        step.status
                    }
                };
                step.ended_at_ms = snapshot.ended_at_ms;
            }
        }
        snapshot
    }

    fn publish(&self, snapshot: BackgroundSubagentSnapshot) {
        self.state.send_replace(snapshot);
    }

    pub(crate) fn settle(
        &self,
        status: BackgroundSubagentStatus,
        output: Option<String>,
        error: Option<String>,
    ) {
        let snapshot = self.terminal_snapshot(status, output, error);
        self.publish(snapshot);
        self.release_threads();
    }

    /// Release this run's share of the session thread cap exactly once.
    fn release_threads(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut active = lock(&self.active_threads);
        *active = active.saturating_sub(self.reserved_threads);
    }
}

/// A run registered with the session, plus the handles its executor needs.
pub(crate) struct RunRegistration {
    pub run: RunHandle,
    pub cancellation: CancellationToken,
    pub inbox: AgentQueueHandle,
}

/// Session-local task registry. Spawned tasks own only their cancellation and
/// state handles, so dropping the session can request cancellation for every
/// outstanding job.
#[derive(Clone)]
pub(crate) struct BackgroundSubagentManager {
    tasks: std::sync::Arc<Mutex<BTreeMap<String, BackgroundSubagentTask>>>,
    /// Number of child agents reserved by live runs in this session.
    active_threads: std::sync::Arc<Mutex<usize>>,
    runs: watch::Sender<Vec<BackgroundSubagentSnapshot>>,
    persistence: Option<std::sync::Arc<BackgroundSubagentPersistence>>,
    namespace: std::sync::Arc<str>,
    next_id: std::sync::Arc<AtomicU64>,
    handle: Option<Handle>,
}

impl BackgroundSubagentManager {
    /// Create an in-memory manager without restoring persisted task records.
    pub(crate) fn new() -> Self {
        Self::new_with_persistence(None)
    }

    /// Create a manager that restores records from `persistence_path`.
    /// Restored non-terminal records become [`BackgroundSubagentStatus::Interrupted`];
    /// their execution is never resumed.
    pub(crate) fn with_persistence(persistence_path: PathBuf) -> Self {
        Self::new_with_persistence(Some(persistence_path))
    }

    fn new_with_persistence(persistence_path: Option<PathBuf>) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let manager_id = NEXT_BACKGROUND_SUBAGENT_MANAGER_ID.fetch_add(1, Ordering::Relaxed);
        let persistence = persistence_path
            .map(|path| std::sync::Arc::new(BackgroundSubagentPersistence::load(path, now_ms())));
        let mut tasks = BTreeMap::new();
        if let Some(persistence) = &persistence {
            for (task_id, record) in lock(&persistence.records).iter() {
                let (state, _) = watch::channel(record.snapshot());
                tasks.insert(
                    task_id.clone(),
                    BackgroundSubagentTask {
                        cancellation: CancellationToken::new(),
                        state,
                        inbox: None,
                    },
                );
            }
        }
        let manager = Self {
            tasks: std::sync::Arc::new(Mutex::new(tasks)),
            active_threads: std::sync::Arc::new(Mutex::new(0)),
            runs: watch::channel(Vec::new()).0,
            persistence,
            namespace: std::sync::Arc::from(format!(
                "{:x}-{now:x}-{manager_id:x}",
                std::process::id()
            )),
            next_id: std::sync::Arc::new(AtomicU64::new(1)),
            handle: Handle::try_current().ok(),
        };
        manager.publish_runs();
        manager
    }

    fn publish_runs(&self) {
        let runs = lock(&self.tasks)
            .values()
            .map(|task| task.state.borrow().clone())
            .collect();
        self.runs.send_replace(runs);
    }

    pub(crate) fn runs(&self) -> Vec<BackgroundSubagentSnapshot> {
        let mut runs = lock(&self.tasks)
            .values()
            .map(|task| task.state.borrow().clone())
            .collect::<Vec<_>>();
        if let Some(persistence) = &self.persistence {
            for (task_id, record) in lock(&persistence.records).iter() {
                if !runs.iter().any(|run| run.task_id == *task_id) {
                    runs.push(record.snapshot());
                }
            }
        }
        runs
    }

    fn persisted_snapshot(&self, task_id: &str) -> Option<BackgroundSubagentSnapshot> {
        self.persistence.as_ref().and_then(|persistence| {
            lock(&persistence.records)
                .get(task_id)
                .map(PersistedBackgroundSubagentTask::snapshot)
        })
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Vec<BackgroundSubagentSnapshot>> {
        self.runs.subscribe()
    }

    /// Register a run before its executor starts. Background runs are persisted
    /// and count against the background concurrency cap; foreground runs are
    /// in-memory only.
    pub(crate) fn begin_run(
        &self,
        start: BackgroundSubagentStart,
        background: bool,
    ) -> Result<RunRegistration> {
        let number = self.next_id.fetch_add(1, Ordering::Relaxed);
        let task_id = format!("subagent-{}-{number:08}", self.namespace);
        let cancellation = CancellationToken::new();
        let inbox = AgentQueueHandle::new_detached();
        let started_at_ms = now_ms();
        let reserved_threads = start.tasks.len();
        let steps = steps_from_specs(&start.tasks, SubagentStepStatus::Running, started_at_ms);
        let initial = BackgroundSubagentSnapshot {
            task_id: task_id.clone(),
            parent_session_id: start.parent_session_id.clone(),
            kind: start.kind,
            status: BackgroundSubagentStatus::Running,
            steps,
            output: None,
            error: None,
            started_at_ms,
            ended_at_ms: None,
        };
        let (state, _) = watch::channel(initial);

        {
            let mut tasks = lock(&self.tasks);
            if background {
                let active = tasks
                    .values()
                    .filter(|task| !task.state.borrow().status.is_terminal())
                    .count();
                if active >= MAX_ACTIVE_BACKGROUND_SUBAGENT_TASKS {
                    bail!(
                        "this session already has {MAX_ACTIVE_BACKGROUND_SUBAGENT_TASKS} active background subagent tasks"
                    );
                }
            }
            if tasks.len() >= MAX_BACKGROUND_SUBAGENT_TASKS {
                let removable = tasks
                    .iter()
                    .find(|(_, task)| task.state.borrow().status.is_terminal())
                    .map(|(id, _)| id.clone());
                if let Some(id) = removable {
                    if let Some(removed) = tasks.remove(&id)
                        && let Some(inbox) = removed.inbox
                    {
                        inbox.clear_queue();
                    }
                } else {
                    bail!(
                        "this session already retains {MAX_BACKGROUND_SUBAGENT_TASKS} active background subagent tasks"
                    );
                }
            }
            {
                let mut active = lock(&self.active_threads);
                if *active + reserved_threads > MAX_ACTIVE_SUBAGENT_THREADS {
                    bail!(
                        "this session already has {} active subagent threads; at most {MAX_ACTIVE_SUBAGENT_THREADS} run at once",
                        *active
                    );
                }
                *active += reserved_threads;
            }
            tasks.insert(
                task_id.clone(),
                BackgroundSubagentTask {
                    cancellation: cancellation.clone(),
                    state: state.clone(),
                    inbox: Some(inbox.clone()),
                },
            );
        }

        if background && let Some(persistence) = &self.persistence {
            persistence.upsert(PersistedBackgroundSubagentTask::from_start(
                task_id.clone(),
                start,
                started_at_ms,
            ));
        }
        self.publish_runs();

        Ok(RunRegistration {
            run: RunHandle {
                task_id,
                state,
                active_threads: self.active_threads.clone(),
                reserved_threads,
                released: std::sync::Arc::new(AtomicBool::new(false)),
            },
            cancellation,
            inbox,
        })
    }

    /// Start a background job on the active Tokio runtime and retain its result.
    ///
    /// The job future is polled on a Tokio blocking worker. This lets a
    /// background subagent use local callback state without imposing `Send` on
    /// the whole agent/provider future; the task entry point itself still must
    /// be safe to transfer to that worker.
    pub(crate) fn start<F, Fut>(&self, start: BackgroundSubagentStart, job: F) -> Result<String>
    where
        F: FnOnce(BackgroundSubagentContext) -> Fut + Send + 'static,
        Fut: Future<Output = Result<BackgroundSubagentResult>> + 'static,
    {
        let runtime = self
            .handle
            .clone()
            .or_else(|| Handle::try_current().ok())
            .context("background subagents require an active Tokio runtime")?;
        let registration = self.begin_run(start, true)?;
        let task_id = registration.run.task_id().to_owned();
        let run_for_task = registration.run.clone();
        let cancellation = registration.cancellation;
        let inbox = registration.inbox;
        let task_cancel = cancellation.clone();
        let task_id_for_persistence = task_id.clone();
        let task_persistence = self.persistence.clone();
        let task_registry = self.tasks.clone();
        let task_runs = self.runs.clone();
        let context = BackgroundSubagentContext {
            cancellation: cancellation.clone(),
            inbox: inbox.clone(),
        };
        let task_runtime = runtime.clone();
        drop(runtime.spawn_blocking(move || {
            let execution = task_runtime.block_on(AssertUnwindSafe(job(context)).catch_unwind());
            let (status, output, error) = match execution {
                Ok(Ok(result)) if task_cancel.is_cancelled() => (
                    BackgroundSubagentStatus::Cancelled,
                    Some(result.output),
                    None,
                ),
                Ok(Ok(result)) if result.is_error => (
                    BackgroundSubagentStatus::Failed,
                    Some(result.output),
                    Some("one or more subagent tasks failed".to_owned()),
                ),
                Ok(Ok(result)) => (
                    BackgroundSubagentStatus::Completed,
                    Some(result.output),
                    None,
                ),
                Ok(Err(error)) if task_cancel.is_cancelled() => (
                    BackgroundSubagentStatus::Cancelled,
                    None,
                    Some(format!("{error:#}")),
                ),
                Ok(Err(error)) => (
                    BackgroundSubagentStatus::Failed,
                    None,
                    Some(format!("{error:#}")),
                ),
                Err(_) if task_cancel.is_cancelled() => (
                    BackgroundSubagentStatus::Cancelled,
                    None,
                    Some("background subagent task was cancelled".to_owned()),
                ),
                Err(_) => (
                    BackgroundSubagentStatus::Failed,
                    None,
                    Some("background subagent task panicked".to_owned()),
                ),
            };
            let snapshot = run_for_task.terminal_snapshot(status, output, error);
            if let Some(persistence) = &task_persistence {
                persistence.settle(&task_id_for_persistence, &snapshot, now_ms());
            }
            {
                let mut tasks = lock(&task_registry);
                if let Some(task) = tasks.get_mut(&task_id_for_persistence)
                    && let Some(inbox) = task.inbox.take()
                {
                    inbox.clear_queue();
                }
            }
            run_for_task.publish(snapshot);
            run_for_task.release_threads();
            let runs = lock(&task_registry)
                .values()
                .map(|task| task.state.borrow().clone())
                .collect();
            task_runs.send_replace(runs);
        }));

        Ok(task_id)
    }

    pub(crate) fn snapshot(&self, task_id: &str) -> Result<BackgroundSubagentSnapshot> {
        if let Some(snapshot) = self.persisted_snapshot(task_id) {
            return Ok(snapshot);
        }
        let tasks = lock(&self.tasks);
        let task = tasks
            .get(task_id)
            .with_context(|| format!("background subagent task {task_id:?} was not found"))?;
        Ok(task.state.borrow().clone())
    }

    pub(crate) fn active_count(&self) -> usize {
        lock(&self.tasks)
            .values()
            .filter(|task| !task.state.borrow().status.is_terminal())
            .count()
    }

    /// Submit steering or follow-up input to a running background task.
    ///
    /// Delivery happens in the child agent run: steering input is drained at
    /// the run's next turn boundary, and follow-up input is drained when the
    /// run would otherwise stop. Input is never persisted, and a task that is
    /// already cancelling, finished, or restored after a restart has no inbox.
    pub(crate) fn message(
        &self,
        task_id: &str,
        message: impl Into<String>,
        behavior: PromptBehavior,
    ) -> Result<BackgroundSubagentMessageOutcome> {
        let tasks = lock(&self.tasks);
        let task = tasks
            .get(task_id)
            .with_context(|| format!("background subagent task {task_id:?} was not found"))?;
        let status = task.state.borrow().status;
        if status == BackgroundSubagentStatus::Interrupted {
            return Ok(BackgroundSubagentMessageOutcome::Interrupted);
        }
        if status != BackgroundSubagentStatus::Running {
            return Ok(BackgroundSubagentMessageOutcome::NotRunning(status));
        }
        let Some(inbox) = task.inbox.as_ref() else {
            return Ok(BackgroundSubagentMessageOutcome::NotRunning(status));
        };
        match behavior {
            PromptBehavior::Steer => {
                inbox.steer(message);
            }
            PromptBehavior::FollowUp => {
                inbox.follow_up(message);
            }
        }
        Ok(BackgroundSubagentMessageOutcome::Accepted)
    }

    pub(crate) fn cancel(&self, task_id: &str) -> Result<BackgroundSubagentSnapshot> {
        let tasks = lock(&self.tasks);
        let task = tasks
            .get(task_id)
            .with_context(|| format!("background subagent task {task_id:?} was not found"))?;
        task.cancellation.cancel();
        task.state.send_if_modified(|snapshot| {
            if snapshot.status.is_terminal() {
                false
            } else {
                snapshot.status = BackgroundSubagentStatus::Cancelling;
                true
            }
        });
        let snapshot = task.state.borrow().clone();
        if snapshot.status == BackgroundSubagentStatus::Cancelling
            && let Some(inbox) = task.inbox.as_ref()
        {
            inbox.clear_queue();
        }
        Ok(snapshot)
    }

    pub(crate) async fn wait(
        &self,
        task_id: &str,
        cancellation: &CancellationToken,
        timeout: Option<Duration>,
    ) -> Result<Option<BackgroundSubagentSnapshot>> {
        let mut state = {
            let tasks = lock(&self.tasks);
            let task = tasks
                .get(task_id)
                .with_context(|| format!("background subagent task {task_id:?} was not found"))?;
            task.state.subscribe()
        };
        let deadline = timeout.map(|timeout| Instant::now() + timeout);

        loop {
            let snapshot = state.borrow().clone();
            if snapshot.status.is_terminal() {
                return Ok(Some(snapshot));
            }
            let wait_until_deadline = async {
                match deadline {
                    Some(deadline) => sleep_until(deadline).await,
                    None => pending::<()>().await,
                }
            };
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("waiting for background subagent task was cancelled"),
                changed = state.changed() => {
                    if changed.is_err() {
                        bail!("background subagent task state closed before it completed");
                    }
                }
                _ = wait_until_deadline => return Ok(None),
            }
        }
    }

    /// Ask all outstanding jobs to stop through their cancellation tokens.
    /// Do not force-abort them here: child request and process cleanup must be
    /// allowed to observe cancellation and run before each job settles.
    pub(crate) fn cancel_all(&self) {
        let mut tasks = lock(&self.tasks);
        for task in tasks.values_mut() {
            task.cancellation.cancel();
            task.state.send_if_modified(|snapshot| {
                if snapshot.status.is_terminal() {
                    false
                } else {
                    snapshot.status = BackgroundSubagentStatus::Cancelling;
                    true
                }
            });
            if let Some(inbox) = task.inbox.take() {
                inbox.clear_queue();
            }
        }
        tasks.clear();
    }
}

impl Default for BackgroundSubagentManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for BackgroundSubagentManager {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The outcome of running one requested subagent task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentExecutionResult<T> {
    /// The requested agent name.
    pub agent: String,
    /// The requested working directory, if one was supplied.
    pub cwd: Option<std::path::PathBuf>,
    /// The agent's output, or the error returned by the executor.
    pub result: std::result::Result<T, String>,
}

impl<T> SubagentExecutionResult<T> {
    /// Whether the executor completed this task successfully.
    pub fn is_success(&self) -> bool {
        self.result.is_ok()
    }
}

/// Execute an invocation using an async executor supplied by the caller.
///
/// Parallel work runs in batches of at most [`MAX_PARALLEL_SUBAGENTS`], and
/// results remain in request order. Chained work runs sequentially; every
/// `{previous}` occurrence is replaced with the previous output. If a chained
/// task fails, its error text becomes the previous value for the next task.
/// Individual executor errors are captured in their corresponding result;
/// this function returns an outer error only for an invalid invocation.
pub async fn execute_subagent_invocation<F, Fut, T>(
    invocation: &SubagentInvocation,
    executor: F,
) -> Result<Vec<SubagentExecutionResult<T>>>
where
    F: Fn(SubagentTask) -> Fut,
    Fut: Future<Output = Result<T>>,
    T: Display,
{
    match invocation {
        SubagentInvocation::Single(task) => {
            validate_task(task, "single subagent task")?;
            let result = executor(task.clone())
                .await
                .map_err(|error| error.to_string());
            Ok(vec![execution_result(task, result)])
        }
        SubagentInvocation::Parallel(tasks) => {
            validate_tasks(tasks, "parallel subagent tasks")?;

            let mut results = Vec::with_capacity(tasks.len());
            for batch in tasks.chunks(MAX_PARALLEL_SUBAGENTS) {
                let futures = batch.iter().cloned().map(|task| {
                    let future = executor(task.clone());
                    async move { (task, future.await.map_err(|error| error.to_string())) }
                });
                for (task, result) in poll_all(futures.collect()).await {
                    results.push(execution_result(&task, result));
                }
            }

            Ok(results)
        }
        SubagentInvocation::Chain(tasks) => {
            validate_tasks(tasks, "chained subagent tasks")?;

            let mut results = Vec::with_capacity(tasks.len());
            let mut previous = String::new();
            for original_task in tasks {
                let mut task = original_task.clone();
                task.task = task.task.replace("{previous}", &previous);

                let result = executor(task.clone())
                    .await
                    .map_err(|error| error.to_string());
                previous = match &result {
                    Ok(output) => output.to_string(),
                    Err(error) => format!("Subagent {} failed: {error}", task.agent),
                };
                results.push(execution_result(&task, result));
            }

            Ok(results)
        }
    }
}

fn validate_tasks(tasks: &[SubagentTask], context: &str) -> Result<()> {
    if tasks.is_empty() {
        bail!("{context} must contain at least one task");
    }
    if tasks.len() > MAX_SUBAGENT_TASKS {
        bail!("{context} support at most {MAX_SUBAGENT_TASKS} tasks");
    }
    for (index, task) in tasks.iter().enumerate() {
        validate_task(task, &format!("{context}[{index}]"))?;
    }
    Ok(())
}

fn validate_task(task: &SubagentTask, context: &str) -> Result<()> {
    if task.agent.trim().is_empty() {
        bail!("{context} agent must not be empty");
    }
    if task.task.trim().is_empty() {
        bail!("{context} prompt must not be empty");
    }
    Ok(())
}

fn execution_result<T>(
    task: &SubagentTask,
    result: std::result::Result<T, String>,
) -> SubagentExecutionResult<T> {
    SubagentExecutionResult {
        agent: task.agent.clone(),
        cwd: task.cwd.clone(),
        result,
    }
}

/// Poll a homogeneous set of futures concurrently without requiring `'static`
/// futures or an additional runtime dependency.
async fn poll_all<Fut, T>(futures: Vec<Fut>) -> Vec<T>
where
    Fut: Future<Output = T>,
{
    let len = futures.len();
    let mut futures = futures
        .into_iter()
        .map(|future| Some(Box::pin(future)))
        .collect::<Vec<_>>();
    let mut outputs = std::iter::repeat_with(|| None)
        .take(len)
        .collect::<Vec<Option<T>>>();
    let mut remaining = len;

    std::future::poll_fn(|context| {
        for index in 0..len {
            let Some(future) = futures[index].as_mut() else {
                continue;
            };
            if let Poll::Ready(output) = future.as_mut().poll(context) {
                futures[index] = None;
                outputs[index] = Some(output);
                remaining -= 1;
            }
        }

        if remaining == 0 {
            Poll::Ready(
                outputs
                    .iter_mut()
                    .map(|output| output.take().expect("completed future has an output"))
                    .collect(),
            )
        } else {
            Poll::Pending
        }
    })
    .await
}

#[cfg(test)]
mod background_persistence_tests {
    use super::*;
    use serde_json::Value;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::sync::Notify;

    fn test_start(
        kind: BackgroundSubagentKind,
        parent_session_id: Option<&str>,
    ) -> BackgroundSubagentStart {
        BackgroundSubagentStart {
            kind,
            tasks: vec![
                BackgroundSubagentTaskSpec {
                    agent: "reviewer".to_owned(),
                    prompt: "Review the change".to_owned(),
                    cwd: None,
                    owns: Vec::new(),
                    context: crate::SubagentContext::Fresh,
                    model: None,
                    model_source: None,
                    schema: None,
                },
                BackgroundSubagentTaskSpec {
                    agent: "tester".to_owned(),
                    prompt: "Test {previous}".to_owned(),
                    cwd: Some(PathBuf::from("crates/vanora-core")),
                    owns: Vec::new(),
                    context: crate::SubagentContext::Fresh,
                    model: None,
                    model_source: None,
                    schema: None,
                },
            ],
            parent_session_id: parent_session_id.map(str::to_owned),
        }
    }

    fn store_path(directory: &Path) -> PathBuf {
        directory.join(".vanora/subagents/tasks.json")
    }

    fn read_store(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persisted_task_remains_visible_without_a_live_record() {
        let directory = tempdir().unwrap();
        let path = store_path(directory.path());
        let manager = BackgroundSubagentManager::with_persistence(path);
        let task_id = manager
            .start(
                test_start(BackgroundSubagentKind::Single, None),
                move |_| async move {
                    Ok(BackgroundSubagentResult {
                        output: "done".to_owned(),
                        is_error: false,
                    })
                },
            )
            .unwrap();
        manager
            .wait(
                &task_id,
                &CancellationToken::new(),
                Some(std::time::Duration::from_secs(5)),
            )
            .await
            .unwrap();
        lock(&manager.tasks).clear();
        assert_eq!(
            manager.snapshot(&task_id).unwrap().status,
            BackgroundSubagentStatus::Completed
        );
        assert!(manager.runs().iter().any(|run| run.task_id == task_id));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn running_task_is_restored_as_interrupted_with_metadata() {
        let directory = tempdir().unwrap();
        let path = store_path(directory.path());
        let manager = BackgroundSubagentManager::with_persistence(path.clone());
        let notify = Arc::new(Notify::new());
        let job_notify = Arc::clone(&notify);
        let task_id = manager
            .start(
                test_start(BackgroundSubagentKind::Chain, Some("parent-session")),
                move |_| async move {
                    job_notify.notified().await;
                    Ok(BackgroundSubagentResult {
                        output: "finished after the restart check".to_owned(),
                        is_error: false,
                    })
                },
            )
            .unwrap();
        assert_eq!(
            manager.snapshot(&task_id).unwrap().status,
            BackgroundSubagentStatus::Running
        );

        let restored = BackgroundSubagentManager::with_persistence(path.clone());
        let snapshot = restored.snapshot(&task_id).unwrap();
        assert_eq!(snapshot.status, BackgroundSubagentStatus::Interrupted);
        assert_eq!(snapshot.output, None);
        assert!(
            snapshot
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("execution was not resumed")
        );
        assert_eq!(
            restored
                .message(&task_id, "late input", PromptBehavior::Steer)
                .unwrap(),
            BackgroundSubagentMessageOutcome::Interrupted
        );

        let store = read_store(&path);
        let records = store["tasks"].as_array().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["taskId"], task_id);
        assert_eq!(records[0]["kind"], "chain");
        assert_eq!(records[0]["status"], "interrupted");
        assert_eq!(records[0]["parentSessionId"], "parent-session");
        assert_eq!(records[0]["tasks"][0]["agent"], "reviewer");
        assert_eq!(records[0]["tasks"][1]["prompt"], "Test {previous}");
        assert_eq!(records[0]["tasks"][1]["cwd"], "crates/vanora-core");
        assert!(records[0]["startedAtMs"].as_u64().is_some());
        assert!(records[0]["endedAtMs"].as_u64().is_some());

        notify.notify_one();
        let terminal = manager
            .wait(
                &task_id,
                &CancellationToken::new(),
                Some(Duration::from_secs(5)),
            )
            .await
            .unwrap()
            .expect("task should settle");
        assert_eq!(terminal.status, BackgroundSubagentStatus::Completed);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_result_is_restored() {
        let directory = tempdir().unwrap();
        let path = store_path(directory.path());
        let manager = BackgroundSubagentManager::with_persistence(path.clone());
        let task_id = manager
            .start(
                test_start(BackgroundSubagentKind::Single, None),
                |_| async {
                    Ok(BackgroundSubagentResult {
                        output: "persisted result".to_owned(),
                        is_error: false,
                    })
                },
            )
            .unwrap();
        let terminal = manager
            .wait(
                &task_id,
                &CancellationToken::new(),
                Some(Duration::from_secs(5)),
            )
            .await
            .unwrap()
            .expect("task should settle");
        assert_eq!(terminal.status, BackgroundSubagentStatus::Completed);

        let restored = BackgroundSubagentManager::with_persistence(path);
        let snapshot = restored.snapshot(&task_id).unwrap();
        assert_eq!(snapshot.status, BackgroundSubagentStatus::Completed);
        assert_eq!(snapshot.output.as_deref(), Some("persisted result"));
        assert_eq!(snapshot.error, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn messages_are_delivered_at_child_turn_boundaries() {
        let manager = BackgroundSubagentManager::new();
        let ready = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (inbox_tx, inbox_rx) = tokio::sync::oneshot::channel();
        let (delivered_tx, delivered_rx) = tokio::sync::oneshot::channel();
        let job_ready = Arc::clone(&ready);
        let job_release = Arc::clone(&release);
        let task_id = manager
            .start(
                test_start(BackgroundSubagentKind::Single, None),
                move |context| async move {
                    let (cancellation, inbox) = context.into_parts();
                    let _ = inbox_tx.send(inbox.clone());
                    job_ready.notify_one();
                    job_release.notified().await;

                    let steering = inbox
                        .take_inputs_for_turn(false, None, &cancellation)
                        .await?
                        .into_iter()
                        .map(|input| input.text)
                        .collect::<Vec<_>>();
                    let follow_up = inbox
                        .take_inputs_for_turn(true, None, &cancellation)
                        .await?
                        .into_iter()
                        .map(|input| input.text)
                        .collect::<Vec<_>>();
                    let _ = delivered_tx.send((steering, follow_up));
                    Ok(BackgroundSubagentResult {
                        output: "delivered at boundaries".to_owned(),
                        is_error: false,
                    })
                },
            )
            .unwrap();

        let inbox = inbox_rx.await.unwrap();
        ready.notified().await;
        assert_eq!(
            manager
                .message(&task_id, "steer text", PromptBehavior::Steer)
                .unwrap(),
            BackgroundSubagentMessageOutcome::Accepted
        );
        assert_eq!(
            manager
                .message(&task_id, "follow-up text", PromptBehavior::FollowUp)
                .unwrap(),
            BackgroundSubagentMessageOutcome::Accepted
        );
        // Both messages are queued but neither is delivered before the child
        // reaches a turn boundary.
        let pending = inbox.snapshot();
        assert_eq!(pending.steering, vec!["steer text"]);
        assert_eq!(pending.follow_up, vec!["follow-up text"]);

        release.notify_one();
        let (steering, follow_up) = delivered_rx.await.unwrap();
        assert_eq!(steering, vec!["steer text"]);
        assert_eq!(follow_up, vec!["follow-up text"]);

        let terminal = manager
            .wait(
                &task_id,
                &CancellationToken::new(),
                Some(Duration::from_secs(5)),
            )
            .await
            .unwrap()
            .expect("task should settle");
        assert_eq!(terminal.status, BackgroundSubagentStatus::Completed);
        assert_eq!(
            manager
                .message(&task_id, "too late", PromptBehavior::Steer)
                .unwrap(),
            BackgroundSubagentMessageOutcome::NotRunning(BackgroundSubagentStatus::Completed)
        );
        let tasks = lock(&manager.tasks);
        assert!(
            tasks.get(&task_id).unwrap().inbox.is_none(),
            "a settled task must drop its inbox"
        );
    }

    #[test]
    fn begin_run_keeps_resolved_step_models() {
        let manager = BackgroundSubagentManager::new();
        let mut start = test_start(BackgroundSubagentKind::Single, None);
        start.tasks[0].model = Some("worker-model".to_owned());
        start.tasks[0].model_source = Some("project".to_owned());
        let registration = manager.begin_run(start, false).expect("run");
        let snapshot = manager
            .snapshot(registration.run.task_id())
            .expect("snapshot");
        assert_eq!(snapshot.steps[0].model.as_deref(), Some("worker-model"));
        assert_eq!(snapshot.steps[0].model_source.as_deref(), Some("project"));
    }

    #[test]
    fn thread_cap_blocks_new_runs_and_releases_on_settle() {
        let manager = BackgroundSubagentManager::new();
        let mut runs = Vec::new();
        for _ in 0..4 {
            runs.push(
                manager
                    .begin_run(test_start(BackgroundSubagentKind::Parallel, None), false)
                    .expect("run within the cap"),
            );
        }
        assert!(
            manager
                .begin_run(test_start(BackgroundSubagentKind::Parallel, None), false)
                .is_err(),
            "nine child agents exceed the eight-thread cap"
        );
        runs[0]
            .run
            .settle(BackgroundSubagentStatus::Completed, None, None);
        assert!(
            manager
                .begin_run(test_start(BackgroundSubagentKind::Parallel, None), false)
                .is_ok(),
            "settling a run releases its threads"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_drops_the_inbox_and_rejects_messages() {
        let manager = BackgroundSubagentManager::new();
        let ready = Arc::new(Notify::new());
        let (inbox_tx, inbox_rx) = tokio::sync::oneshot::channel();
        let job_ready = Arc::clone(&ready);
        let task_id = manager
            .start(
                test_start(BackgroundSubagentKind::Single, None),
                move |context| async move {
                    let (cancellation, inbox) = context.into_parts();
                    let _ = inbox_tx.send(inbox);
                    job_ready.notify_one();
                    cancellation.cancelled().await;
                    Ok(BackgroundSubagentResult {
                        output: "stopped".to_owned(),
                        is_error: false,
                    })
                },
            )
            .unwrap();

        let inbox = inbox_rx.await.unwrap();
        ready.notified().await;
        assert_eq!(
            manager
                .message(&task_id, "discard me", PromptBehavior::Steer)
                .unwrap(),
            BackgroundSubagentMessageOutcome::Accepted
        );
        assert_eq!(inbox.snapshot().steering, vec!["discard me"]);

        let cancelling = manager.cancel(&task_id).unwrap();
        assert_eq!(cancelling.status, BackgroundSubagentStatus::Cancelling);
        assert!(
            inbox.snapshot().steering.is_empty(),
            "cancelling must drop queued inbox input"
        );
        // The task may finish cancelling before this call lands, so both states mean "not running".
        assert!(matches!(
            manager
                .message(&task_id, "after cancel", PromptBehavior::Steer)
                .unwrap(),
            BackgroundSubagentMessageOutcome::NotRunning(
                BackgroundSubagentStatus::Cancelling | BackgroundSubagentStatus::Cancelled
            )
        ));

        let terminal = manager
            .wait(
                &task_id,
                &CancellationToken::new(),
                Some(Duration::from_secs(5)),
            )
            .await
            .unwrap()
            .expect("task should settle");
        assert_eq!(terminal.status, BackgroundSubagentStatus::Cancelled);
        let tasks = lock(&manager.tasks);
        assert!(
            tasks.get(&task_id).unwrap().inbox.is_none(),
            "a cancelled task must drop its inbox"
        );
    }

    #[test]
    fn unknown_message_target_is_reported() {
        let manager = BackgroundSubagentManager::new();
        let error = manager
            .message("missing", "hello", PromptBehavior::Steer)
            .unwrap_err();
        assert!(error.to_string().contains("was not found"), "{error:#}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cap_prunes_the_oldest_terminal_record() {
        let directory = tempdir().unwrap();
        let path = store_path(directory.path());
        let persistence = BackgroundSubagentPersistence::load(path.clone(), now_ms());
        for index in 0..MAX_BACKGROUND_SUBAGENT_TASKS {
            persistence.upsert(PersistedBackgroundSubagentTask {
                task_id: format!("old-{index:02}"),
                kind: BackgroundSubagentKind::Single,
                status: BackgroundSubagentStatus::Completed,
                tasks: Vec::new(),
                parent_session_id: None,
                started_at_ms: index as u64,
                ended_at_ms: Some(index as u64 + 1),
                result: Some(format!("result {index}")),
                error: None,
            });
        }
        assert_eq!(
            read_store(&path)["tasks"].as_array().unwrap().len(),
            MAX_BACKGROUND_SUBAGENT_TASKS
        );

        let manager = BackgroundSubagentManager::with_persistence(path.clone());
        assert!(manager.snapshot("old-00").is_ok());
        let notify = Arc::new(Notify::new());
        let job_notify = Arc::clone(&notify);
        let task_id = manager
            .start(
                test_start(BackgroundSubagentKind::Single, None),
                move |_| async move {
                    job_notify.notified().await;
                    Ok(BackgroundSubagentResult {
                        output: "new task".to_owned(),
                        is_error: false,
                    })
                },
            )
            .unwrap();

        assert!(manager.snapshot("old-00").is_err());
        assert!(manager.snapshot(&task_id).is_ok());
        let store = read_store(&path);
        let records = store["tasks"].as_array().unwrap();
        assert_eq!(records.len(), MAX_BACKGROUND_SUBAGENT_TASKS);
        assert!(
            records.iter().all(|record| record["taskId"] != "old-00"),
            "oldest terminal record should be pruned"
        );
        assert!(
            records
                .iter()
                .any(|record| record["taskId"] == task_id.as_str())
        );

        notify.notify_one();
        let _ = manager
            .wait(
                &task_id,
                &CancellationToken::new(),
                Some(Duration::from_secs(5)),
            )
            .await
            .unwrap();
    }

    #[test]
    fn malformed_store_is_ignored() {
        let directory = tempdir().unwrap();
        let path = store_path(directory.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ this is not valid JSON").unwrap();

        let manager = BackgroundSubagentManager::with_persistence(path);
        assert_eq!(manager.active_count(), 0);
        assert!(manager.snapshot("missing").is_err());
    }
}
