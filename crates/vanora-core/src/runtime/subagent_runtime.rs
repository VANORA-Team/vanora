//! In-process orchestration for synchronous and background subagent work.
//!
//! Execution is supplied by the caller. The background registry uses the
//! active Tokio runtime and optionally mirrors bounded task metadata to a JSON
//! store so records survive process restarts. Loading the registry never
//! launches work. The owning session can recover interrupted background jobs.

use std::{
    collections::{BTreeMap, HashSet},
    fmt::Display,
    future::{Future, pending},
    io::Write,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{
        Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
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

use crate::runtime::{
    AgentQueueHandle, CancellationToken, PromptBehavior, SessionCacheUsage,
    subagent_history::{Recorded, StepHistory, SubagentHistoryPage},
    subagent_request::{SubagentInvocation, SubagentTask},
};

/// Maximum number of tasks accepted for parallel or chained execution.
pub const MAX_SUBAGENT_TASKS: usize = 16;

/// Maximum number of concurrently polled parallel tasks.
pub const MAX_PARALLEL_SUBAGENTS: usize = 8;

/// Maximum number of background invocation records retained by one session.
pub const MAX_BACKGROUND_SUBAGENT_TASKS: usize = 64;

/// Maximum number of background invocations running at once in one session.
pub const MAX_ACTIVE_BACKGROUND_SUBAGENT_TASKS: usize = 16;

/// Maximum child agents running at once across every run in one session.
pub const MAX_ACTIVE_SUBAGENT_THREADS: usize = 32;

/// Maximum number of characters retained for a persisted prompt.
const MAX_PERSISTED_SUBAGENT_PROMPT_CHARS: usize = 4_000;

/// Maximum number of characters retained for a persisted result or error.
const MAX_PERSISTED_SUBAGENT_RESULT_CHARS: usize = 4_000;

const PERSISTED_SUBAGENT_TASK_VERSION: u32 = 1;

pub(crate) const MISSING_SUBAGENT_RESULT: &str =
    "subagent finished without a final assistant response";

static NEXT_BACKGROUND_SUBAGENT_MANAGER_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_BACKGROUND_SUBAGENT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(1);
/// Persisted background task IDs currently owned by a live manager in this
/// process, so opening another session against the same shared `tasks.json`
/// never marks an active sibling session's run as interrupted.
static LIVE_PERSISTED_TASKS: OnceLock<Mutex<BTreeMap<String, usize>>> = OnceLock::new();

fn live_persisted_tasks() -> &'static Mutex<BTreeMap<String, usize>> {
    LIVE_PERSISTED_TASKS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn register_live_persisted_task(task_id: &str) {
    *lock(live_persisted_tasks())
        .entry(task_id.to_owned())
        .or_default() += 1;
}

fn unregister_live_persisted_task(task_id: &str) {
    let mut tasks = lock(live_persisted_tasks());
    if let Some(attempts) = tasks.get_mut(task_id) {
        *attempts -= 1;
        if *attempts == 0 {
            tasks.remove(task_id);
        }
    }
}

fn is_live_persisted_task(task_id: &str) -> bool {
    lock(live_persisted_tasks()).contains_key(task_id)
}

/// Current state of one background subagent invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundSubagentStatus {
    Running,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
    /// The owner went away before the task finished.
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
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Running)
    }

    pub(crate) fn run_status(self) -> BackgroundSubagentStatus {
        match self {
            Self::Pending | Self::Running => BackgroundSubagentStatus::Running,
            Self::Completed => BackgroundSubagentStatus::Completed,
            Self::Failed | Self::Skipped => BackgroundSubagentStatus::Failed,
            Self::Cancelled => BackgroundSubagentStatus::Cancelled,
            Self::Interrupted => BackgroundSubagentStatus::Interrupted,
        }
    }
}

/// One agent or lane in a run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentStepSnapshot {
    pub id: String,
    pub agent: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owns: Vec<String>,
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
    pub value: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
    /// What the agent is doing now: the tool it runs, or that it is waiting for the model.
    /// Cleared once the step ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_progress_at_ms: Option<u64>,
    /// The agent's recent activity, oldest first: the tools it called and the
    /// first line of what it wrote, at most [`MAX_SUBAGENT_STEP_LOG`] entries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log: Vec<String>,
    /// Model turns the agent has started.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub turns: u32,
    /// Tool calls the agent has made.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tool_calls: u32,
    /// Tokens the agent's model requests have used.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub tokens: u64,
    /// Prompt cache usage of the agent's model requests.
    #[serde(default)]
    pub cache: SessionCacheUsage,
    /// Estimated spend of the agent's model requests, in USD.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub cost: f64,
    /// Prompt tokens of the agent's latest model request.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub context_tokens: u64,
    /// Context window of the agent's model, when known.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub context_window: u64,
    /// The revision of the agent's detailed history, which
    /// [`SubagentControl::history`] reads. It moves whenever the history
    /// changes, so a frontend showing the history knows when to read it again.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub history_revision: u64,
    /// What became of the changes the agent delivered from its own worktree.
    /// An agent that worked in place or changed nothing has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<SubagentDeliveryState>,
}

/// What became of the changes an agent delivered from its own worktree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentDeliveryState {
    /// Later steps of the workflow may still use them.
    Held,
    /// The agent stopped early. It can resume, or the parent can settle the
    /// changes it made so far.
    Resumable,
    /// The parent has not settled them.
    Pending,
    /// The parent left them for later, with a reason.
    Deferred,
    /// The parent's files contain them.
    Integrated,
    /// The parent dropped them.
    Discarded,
}

impl SubagentDeliveryState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Resumable => "resumable",
            Self::Pending => "pending",
            Self::Deferred => "deferred",
            Self::Integrated => "integrated",
            Self::Discarded => "discarded",
        }
    }

    /// Whether nothing needs the changes, their branch or their worktree.
    pub fn is_settled(self) -> bool {
        matches!(self, Self::Integrated | Self::Discarded)
    }
}

/// Most entries a step keeps in its activity log.
pub const MAX_SUBAGENT_STEP_LOG: usize = 40;

/// Most characters one activity entry keeps.
const MAX_SUBAGENT_ACTIVITY_CHARS: usize = 160;

/// Most characters a step keeps of its agent's output or error.
const MAX_SUBAGENT_STEP_OUTPUT_CHARS: usize = 16_000;

fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

/// The steps of a run built from its task specs. A pending step has not
/// started, so it has no start time.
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
            owns: task.owns.clone(),
            status,
            model: task.model.clone(),
            model_source: task.model_source.clone(),
            branch: None,
            output: None,
            value: None,
            error: None,
            started_at_ms: (status != SubagentStepStatus::Pending).then_some(started_at_ms),
            ended_at_ms: None,
            activity: None,
            last_progress_at_ms: Some(started_at_ms),
            log: Vec::new(),
            turns: 0,
            tool_calls: 0,
            tokens: 0,
            cache: SessionCacheUsage::default(),
            cost: 0.0,
            context_tokens: 0,
            context_window: 0,
            history_revision: 0,
            delivery: None,
        })
        .collect()
}

/// `text` on one line, cut to `limit` characters with an ellipsis.
fn activity_line(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        return line;
    }
    let mut cut = line
        .chars()
        .take(limit.saturating_sub(1))
        .collect::<String>();
    cut.push('…');
    cut
}

/// A short description of a tool call for the activity line: the tool name
/// and its most telling argument, such as a command, path or pattern.
fn tool_activity(name: &str, input: &serde_json::Value) -> String {
    let argument = [
        "command",
        "path",
        "pattern",
        "url",
        "query",
        "question",
        "file_path",
    ]
    .iter()
    .find_map(|key| input.get(*key).and_then(serde_json::Value::as_str))
    .or_else(|| {
        input
            .get("questions")
            .and_then(|questions| questions.get(0))
            .and_then(|question| question.get("question"))
            .and_then(serde_json::Value::as_str)
    });
    match argument {
        Some(argument) => activity_line(&format!("{name} {argument}"), MAX_SUBAGENT_ACTIVITY_CHARS),
        None => name.to_owned(),
    }
}

/// One requested child task retained with a background task record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BackgroundSubagentTaskSpec {
    pub agent: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<crate::runtime::subagent_request::SubagentExecutionMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owns: Vec<String>,
    #[serde(default)]
    pub context: crate::runtime::SubagentContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<serde_json::Value>,
}

/// Resumable state for one step inside a subagent run.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SubagentStepCheckpoint {
    #[serde(default)]
    pub messages: Vec<crate::runtime::model::Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_container: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_value: Option<serde_json::Value>,
    /// The permissions `messages` was told about, so a resumed step notices a change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announced_permissions: Option<crate::runtime::agent::AnnouncedPermissions>,
}

/// Full resumable checkpoint for a subagent run, kept in memory and mirrored to
/// disk beside `tasks.json` when persistence is configured.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SubagentRunCheckpoint {
    pub task_id: String,
    pub kind: BackgroundSubagentKind,
    pub tasks: Vec<BackgroundSubagentTaskSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_worktree_container: Option<PathBuf>,
    #[serde(default)]
    pub step_snapshots: Vec<SubagentStepSnapshot>,
    #[serde(default)]
    pub steps: Vec<SubagentStepCheckpoint>,
}

impl SubagentRunCheckpoint {
    // Progress can still arrive while a worker is draining. Only a new
    // attempt may clear the stop decision already saved for this step.
    fn record_progress(&mut self, index: usize, step: &SubagentStepSnapshot) {
        let saved = &mut self.step_snapshots[index];
        let status = saved.status;
        saved.clone_from(step);
        if !step.status.is_terminal()
            && matches!(
                status,
                SubagentStepStatus::Cancelled | SubagentStepStatus::Interrupted
            )
        {
            saved.status = status;
            saved.activity = None;
        }
    }

    fn from_start(
        task_id: String,
        start: &BackgroundSubagentStart,
        step_snapshots: Vec<SubagentStepSnapshot>,
    ) -> Self {
        let steps = start
            .tasks
            .iter()
            .map(|_| SubagentStepCheckpoint::default())
            .collect();
        Self {
            task_id,
            kind: start.kind,
            tasks: start.tasks.clone(),
            shared_worktree_container: None,
            step_snapshots,
            steps,
        }
    }

    fn from_snapshot(snapshot: &BackgroundSubagentSnapshot) -> Self {
        let tasks = snapshot
            .steps
            .iter()
            .map(|step| BackgroundSubagentTaskSpec {
                agent: step.agent.clone(),
                prompt: step.prompt.clone(),
                cwd: step.cwd.clone(),
                isolation: None,
                owns: step.owns.clone(),
                context: crate::runtime::SubagentContext::Fresh,
                model: step.model.clone(),
                model_source: step.model_source.clone(),
                schema: None,
            })
            .collect();
        let steps = snapshot
            .steps
            .iter()
            .map(|_| SubagentStepCheckpoint::default())
            .collect();
        Self {
            task_id: snapshot.task_id.clone(),
            kind: snapshot.kind,
            tasks,
            shared_worktree_container: None,
            step_snapshots: snapshot.steps.clone(),
            steps,
        }
    }

    /// The containers of the isolated worktrees this run's agents worked in.
    pub(crate) fn worktree_containers(&self) -> impl Iterator<Item = &PathBuf> {
        self.shared_worktree_container.iter().chain(
            self.steps
                .iter()
                .filter_map(|step| step.worktree_container.as_ref()),
        )
    }

    pub(crate) fn invocation(&self) -> SubagentInvocation {
        let has_shared_worktree = self.shared_worktree_container.is_some();
        let mut tasks = self
            .tasks
            .iter()
            .enumerate()
            .map(|(index, spec)| SubagentTask {
                agent: spec.agent.clone(),
                task: spec.prompt.clone(),
                cwd: spec.cwd.clone(),
                isolation: spec.isolation.unwrap_or_else(|| {
                    if has_shared_worktree
                        || self
                            .steps
                            .get(index)
                            .is_some_and(|step| step.worktree_container.is_some())
                    {
                        crate::runtime::subagent_request::SubagentExecutionMode::Worktree
                    } else {
                        crate::runtime::subagent_request::SubagentExecutionMode::Direct
                    }
                }),
                owns: spec.owns.clone(),
                context: spec.context,
                schema: spec.schema.clone(),
                model: None,
            })
            .collect::<Vec<_>>();
        match self.kind {
            BackgroundSubagentKind::Single => {
                if let Some(task) = tasks.drain(..).next() {
                    SubagentInvocation::Single(task)
                } else {
                    SubagentInvocation::Parallel(Vec::new())
                }
            }
            BackgroundSubagentKind::Parallel => SubagentInvocation::Parallel(tasks),
            BackgroundSubagentKind::Chain => SubagentInvocation::Chain(tasks),
        }
    }
}

/// Ensure any `Assistant` turn with tool calls in a recovered checkpoint is
/// followed by a `ToolResult` for every call ID so providers accept the
/// resumed transcript cleanly.
pub(crate) fn sanitize_checkpoint_messages(messages: &mut Vec<crate::runtime::model::Message>) {
    let mut sanitized = Vec::with_capacity(messages.len());
    let mut index = 0;
    while index < messages.len() {
        let message = messages[index].clone();
        match &message {
            crate::runtime::model::Message::Assistant { tool_calls, .. }
                if !tool_calls.is_empty() =>
            {
                let calls = tool_calls.clone();
                sanitized.push(message);
                index += 1;
                let mut seen = HashSet::new();
                while index < messages.len() {
                    let crate::runtime::model::Message::ToolResult { id, .. } = &messages[index]
                    else {
                        break;
                    };
                    seen.insert(id.clone());
                    sanitized.push(messages[index].clone());
                    index += 1;
                }
                for call in &calls {
                    if !seen.contains(&call.id) {
                        sanitized.push(crate::runtime::agent::synthetic_interrupted_tool_result(
                            call,
                            "tool execution interrupted before completion".to_owned(),
                        ));
                    }
                }
            }
            _ => {
                sanitized.push(message);
                index += 1;
            }
        }
    }
    *messages = sanitized;
}

/// Caller-supplied metadata persisted before a background job is spawned.
#[derive(Clone, Debug)]
pub(crate) struct BackgroundSubagentStart {
    pub kind: BackgroundSubagentKind,
    pub tasks: Vec<BackgroundSubagentTaskSpec>,
    pub parent_session_id: Option<String>,
    /// The background workflow or code-mode cell that started the run.
    pub origin: Option<String>,
    /// The parent is promised the outcome in a later turn, so a session that
    /// closes before then has to report it when it reopens.
    pub report_due: bool,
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
                    isolation: Some(task.isolation),
                    owns: task.owns,
                    context: task.context,
                    model: None,
                    model_source: None,
                    schema: task.schema,
                })
                .collect(),
            parent_session_id,
            origin: None,
            report_due: false,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_pid: Option<u32>,
    /// The lease, beside the store, that the owning process holds for as long
    /// as it can still work on the run. Records of older versions have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_lease: Option<String>,
    started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// The parent was promised this run's outcome and its conversation does
    /// not contain it yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    report_due: bool,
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
                    isolation: task.isolation,
                    owns: task.owns,
                    context: task.context,
                    model: task.model,
                    model_source: task.model_source,
                    schema: task.schema,
                })
                .collect(),
            parent_session_id: start.parent_session_id,
            owner_pid: Some(std::process::id()),
            // The run is registered on the caller's thread. Writing its first
            // record, off that thread, takes the lease and adds its name.
            owner_lease: None,
            started_at_ms,
            ended_at_ms: None,
            result: None,
            error: None,
            report_due: start.report_due,
        }
    }

    /// Whether a process may still be working on the run recorded in `store`.
    fn has_live_owner(&self, store: &Path) -> bool {
        if is_live_persisted_task(&self.task_id) {
            return true;
        }
        if let Some(lease) = &self.owner_lease {
            return lease_path(store, lease)
                .is_some_and(|path| crate::runtime::lease::Lease::is_held(&path));
        }
        self.owner_pid.is_some_and(|pid| {
            pid != std::process::id() && crate::runtime::daemon::endpoint_is_live(pid)
        })
    }

    fn snapshot(&self, checkpoint: Option<&SubagentRunCheckpoint>) -> BackgroundSubagentSnapshot {
        let step_status = match self.status {
            BackgroundSubagentStatus::Completed => SubagentStepStatus::Completed,
            BackgroundSubagentStatus::Failed => SubagentStepStatus::Failed,
            BackgroundSubagentStatus::Cancelled => SubagentStepStatus::Cancelled,
            BackgroundSubagentStatus::Interrupted => SubagentStepStatus::Interrupted,
            BackgroundSubagentStatus::Running | BackgroundSubagentStatus::Cancelling => {
                SubagentStepStatus::Running
            }
        };
        let mut steps = steps_from_specs(&self.tasks, step_status, self.started_at_ms);
        let saved_steps = checkpoint.filter(|saved| saved.step_snapshots.len() == steps.len());
        for (index, step) in steps.iter_mut().enumerate() {
            if let Some(saved) = saved_steps {
                *step = saved.step_snapshots[index].clone();
                if self.status.is_terminal() && !step.status.is_terminal() {
                    step.status = step_status;
                    step.activity = None;
                }
                if step.status == SubagentStepStatus::Completed
                    && step
                        .output
                        .as_deref()
                        .is_none_or(|text| text.trim().is_empty())
                    && step.value.is_none()
                {
                    // Before final responses were validated, a tool-only or
                    // blank turn could leave a completed step with no result.
                    step.status = SubagentStepStatus::Failed;
                    step.output = None;
                    step.error = Some(MISSING_SUBAGENT_RESULT.to_owned());
                }
            }
            step.ended_at_ms = step.ended_at_ms.or(self.ended_at_ms);
        }
        let mut snapshot = BackgroundSubagentSnapshot {
            task_id: self.task_id.clone(),
            parent_session_id: self.parent_session_id.clone(),
            kind: self.kind,
            status: self.status,
            steps,
            output: self.result.clone(),
            error: self.error.clone(),
            started_at_ms: self.started_at_ms,
            ended_at_ms: self.ended_at_ms,
            origin: None,
        };
        snapshot.validate_completion();
        snapshot
    }

    fn mark_interrupted(&mut self, path: &Path, restored_at_ms: u64) {
        if self.status.is_terminal() {
            return;
        }
        self.ended_at_ms = Some(restored_at_ms);
        if self.status == BackgroundSubagentStatus::Cancelling
            || read_checkpoint(path, &self.task_id).is_some_and(|saved| {
                saved.step_snapshots.len() == self.tasks.len()
                    && saved
                        .step_snapshots
                        .iter()
                        .all(|step| step.status.is_terminal())
                    && saved
                        .step_snapshots
                        .iter()
                        .any(|step| step.status == SubagentStepStatus::Cancelled)
                    && !saved
                        .step_snapshots
                        .iter()
                        .any(|step| step.status == SubagentStepStatus::Interrupted)
            })
        {
            self.status = BackgroundSubagentStatus::Cancelled;
            return;
        }
        self.status = BackgroundSubagentStatus::Interrupted;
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

/// Advisory lock serializing concurrent reads and writes to a shared `tasks.json`.
struct StoreFileLock(std::fs::File);

impl Drop for StoreFileLock {
    fn drop(&mut self) {
        // Concurrent child processes may retain this file description until exec.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

impl StoreFileLock {
    fn acquire(store_path: &Path) -> Option<Self> {
        let file = Self::open(store_path).ok()?;
        fs2::FileExt::lock_exclusive(&file).ok()?;
        Some(Self(file))
    }

    fn try_acquire(store_path: &Path) -> Result<Self> {
        let file = Self::open(store_path)?;
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(Self(file)),
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                bail!("subagent task store is busy; retry the resume")
            }
            Err(error) => Err(error).context("could not lock subagent task store"),
        }
    }

    fn open(store_path: &Path) -> Result<std::fs::File> {
        let parent = store_path
            .parent()
            .context("missing subagent task store directory")?;
        create_private_dir(parent, "background subagent task store")?;
        let mut lock_name = store_path.as_os_str().to_os_string();
        lock_name.push(".lock");
        let lock_path = PathBuf::from(lock_name);
        let mut options = std::fs::OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(lock_path)
            .context("could not open subagent task store lock")
    }
}

fn read_persisted_records(path: &Path) -> BTreeMap<String, PersistedBackgroundSubagentTask> {
    let mut records = BTreeMap::new();
    match std::fs::read_to_string(path) {
        Ok(source) => match serde_json::from_str::<PersistedBackgroundSubagentFile>(&source) {
            Ok(file) if file.version == PERSISTED_SUBAGENT_TASK_VERSION => {
                for record in file.tasks {
                    if record.task_id.trim().is_empty() {
                        log::warn!(
                            "vanora: warning: ignoring background subagent task with an empty ID in {}",
                            path.display()
                        );
                        continue;
                    }
                    records.insert(record.task_id.clone(), record);
                }
            }
            Ok(file) => log::warn!(
                "vanora: warning: ignoring background subagent task store {} with unsupported version {}",
                path.display(),
                file.version
            ),
            Err(error) => log::warn!(
                "vanora: warning: ignoring malformed background subagent task store {}: {error}",
                path.display()
            ),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => log::warn!(
            "vanora: warning: could not read background subagent task store {}: {error}",
            path.display()
        ),
    }
    records
}

/// Mark every unfinished run in `records` that no process works on any more.
fn interrupt_orphans(
    store: &Path,
    records: &mut BTreeMap<String, PersistedBackgroundSubagentTask>,
    at_ms: u64,
) -> bool {
    let mut changed = false;
    for record in records.values_mut() {
        if !record.status.is_terminal() && !record.has_live_owner(store) {
            record.mark_interrupted(store, at_ms);
            changed = true;
        }
    }
    changed
}

/// In-memory mirror of the on-disk task store. The file lock serializes writes;
/// readers of the mirror can continue using it while a write is in progress.
struct BackgroundSubagentPersistence {
    path: PathBuf,
    records: Mutex<BTreeMap<String, PersistedBackgroundSubagentTask>>,
    /// Names this manager's lease, which no other manager uses.
    lease_name: String,
    /// Held from the first run this manager starts until the last user of
    /// this store is gone, which is after its last run has settled.
    lease: OnceLock<Option<crate::runtime::lease::Lease>>,
}

/// Where the lease `name` of the store at `path` is.
fn lease_path(store: &Path, name: &str) -> Option<PathBuf> {
    if !safe_task_file_id(name) {
        return None;
    }
    Some(store.parent()?.join("leases").join(format!("{name}.lock")))
}

impl BackgroundSubagentPersistence {
    fn load(path: PathBuf, restored_at_ms: u64, lease_name: String) -> Self {
        let has_existing_state = path.exists()
            || path.parent().is_some_and(|parent| {
                parent.join("history").is_dir() || parent.join("checkpoints").is_dir()
            });
        let _file_lock = has_existing_state.then(|| StoreFileLock::acquire(&path));
        let mut records = if has_existing_state {
            read_persisted_records(&path)
        } else {
            BTreeMap::new()
        };

        let mut changed = interrupt_orphans(&path, &mut records, restored_at_ms);
        let pruned = prune_persisted_records(&mut records);
        changed |= !pruned.is_empty();

        let persistence = Self {
            path,
            records: Mutex::new(records),
            lease_name,
            lease: OnceLock::new(),
        };
        if changed {
            let records = lock(&persistence.records);
            persistence.persist(&records);
        }
        if has_existing_state {
            persistence.remove_orphan_histories();
            persistence.remove_unused_leases();
        }
        persistence
    }

    /// Take this manager's lease, once, and return its name for the records
    /// of the runs it starts.
    fn hold_lease(&self) -> Option<String> {
        self.lease
            .get_or_init(|| {
                let path = lease_path(&self.path, &self.lease_name)?;
                let lease = create_private_dir(path.parent()?, "subagent lease")
                    .and_then(|()| crate::runtime::lease::Lease::acquire(&path));
                match lease {
                    Ok(lease) => lease,
                    Err(error) => {
                        // The process ID still identifies the owner.
                        log::warn!("vanora: could not take the subagent lease: {error:#}");
                        None
                    }
                }
            })
            .as_ref()
            .map(|_| self.lease_name.clone())
    }

    /// Notice runs whose owner died after this store was loaded.
    fn reconcile(&self) {
        let orphaned = |records: &BTreeMap<String, PersistedBackgroundSubagentTask>| {
            records
                .values()
                .any(|record| !record.status.is_terminal() && !record.has_live_owner(&self.path))
        };
        // Other processes write the store too, so what matters is on disk.
        if self.path.exists() && orphaned(&read_persisted_records(&self.path)) {
            self.edit_records(|records| {
                interrupt_orphans(&self.path, records, now_ms());
            });
        }
    }

    /// Delete the leases of managers that are gone, unless a record that no
    /// session has reconciled yet still names them.
    fn remove_unused_leases(&self) {
        let Some(directory) = self.path.parent().map(|parent| parent.join("leases")) else {
            return;
        };
        let Ok(files) = std::fs::read_dir(&directory) else {
            return;
        };
        let records = lock(&self.records);
        for file in files.flatten() {
            let path = file.path();
            let named = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|name| {
                    records.values().any(|record| {
                        !record.status.is_terminal() && record.owner_lease.as_deref() == Some(name)
                    })
                });
            // Its owner creates a lease and locks it at once. A lease that is
            // neither named nor recent has no owner that could still lock it.
            let recent = file
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| {
                    modified
                        .elapsed()
                        .is_ok_and(|age| age < Duration::from_secs(60))
                });
            if !named && !recent && !crate::runtime::lease::Lease::is_held(&path) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Record whether the parent still has to be told how `task_id` ended.
    fn set_report_due(&self, task_id: &str, due: bool) {
        let changes = lock(&self.records)
            .get(task_id)
            .is_some_and(|record| record.report_due != due);
        if changes {
            self.edit_records(|records| {
                if let Some(record) = records.get_mut(task_id) {
                    record.report_due = due;
                }
            });
        }
    }

    fn upsert(&self, record: PersistedBackgroundSubagentTask) {
        self.edit_records(|records| {
            records.insert(record.task_id.clone(), record);
        });
    }

    fn edit_records(
        &self,
        edit: impl FnOnce(&mut BTreeMap<String, PersistedBackgroundSubagentTask>),
    ) {
        let Some(_file_lock) = StoreFileLock::acquire(&self.path) else {
            log::warn!(
                "vanora: could not lock background subagent task store {}",
                self.path.display()
            );
            let mut records = lock(&self.records);
            edit(&mut records);
            prune_persisted_records(&mut records);
            return;
        };
        let mut records = if self.path.exists() {
            read_persisted_records(&self.path)
        } else {
            lock(&self.records).clone()
        };
        edit(&mut records);
        let pruned = prune_persisted_records(&mut records);
        self.persist(&records);
        *lock(&self.records) = records;
        self.remove_histories(&pruned);
    }

    /// Where the history of run `task_id` is kept, when its ID is safe as a file name.
    fn history_path(&self, task_id: &str) -> Option<PathBuf> {
        if !safe_task_file_id(task_id) {
            return None;
        }
        Some(self.history_dir()?.join(format!("{task_id}.jsonl")))
    }

    fn history_dir(&self) -> Option<PathBuf> {
        Some(self.path.parent()?.join("history"))
    }

    fn checkpoint_dir(&self) -> Option<PathBuf> {
        Some(self.path.parent()?.join("checkpoints"))
    }

    fn checkpoint_path(&self, task_id: &str) -> Option<PathBuf> {
        checkpoint_path(&self.path, task_id)
    }

    fn write_checkpoint(&self, checkpoint: &SubagentRunCheckpoint) -> Result<()> {
        let path = self
            .checkpoint_path(&checkpoint.task_id)
            .context("invalid subagent checkpoint path")?;
        write_private_file(
            &path,
            &serde_json::to_vec(checkpoint)?,
            "subagent checkpoint",
        )
    }

    fn save_checkpoint(&self, checkpoint: &SubagentRunCheckpoint) {
        if let Err(error) = self.write_checkpoint(checkpoint) {
            log::warn!("vanora: could not save subagent checkpoint: {error:#}");
        }
    }

    fn load_checkpoint(&self, task_id: &str) -> Option<SubagentRunCheckpoint> {
        read_checkpoint(&self.path, task_id)
    }

    fn snapshot(&self, record: &PersistedBackgroundSubagentTask) -> BackgroundSubagentSnapshot {
        let checkpoint = record
            .status
            .is_terminal()
            .then(|| self.load_checkpoint(&record.task_id))
            .flatten();
        record.snapshot(checkpoint.as_ref())
    }

    /// What the agents of the persisted run `task_id` did, as its journal recorded it.
    fn load_history(
        &self,
        task_id: &str,
        steps: usize,
        interrupted_at_ms: Option<u64>,
    ) -> Option<Vec<StepHistory>> {
        read_journal(&self.history_path(task_id)?, steps, interrupted_at_ms)
    }

    fn remove_histories(&self, task_ids: &[String]) {
        for task_id in task_ids {
            if let Some(path) = self.history_path(task_id) {
                let _ = std::fs::remove_file(path);
            }
            if let Some(path) = self.checkpoint_path(task_id) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Delete the histories and checkpoints of runs the store no longer keeps, such as runs
    /// pruned while another process held the store. Never removes files for live tasks.
    fn remove_orphan_histories(&self) {
        let records = lock(&self.records);
        let live_tasks = lock(live_persisted_tasks()).clone();
        for (directory, expected_ext) in [
            (self.history_dir(), "jsonl"),
            (self.checkpoint_dir(), "json"),
        ] {
            let Some(directory) = directory else {
                continue;
            };
            let Ok(files) = std::fs::read_dir(&directory) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                let kept = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|task_id| {
                        records.contains_key(task_id) || live_tasks.contains_key(task_id)
                    });
                if !kept
                    && path
                        .extension()
                        .is_some_and(|extension| extension == expected_ext)
                {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }

    // Two windows can both have loaded the same terminal snapshot. Claim it
    // under the store lock before changing any in-memory controls or history.
    fn claim(&self, prior: &BackgroundSubagentSnapshot, exclusive: bool) -> Result<()> {
        // A resume must claim the saved run before acknowledging it. Report
        // contention to the caller without waiting while holding the registry.
        let _file_lock = StoreFileLock::try_acquire(&self.path)?;
        let mut records = read_persisted_records(&self.path);
        if exclusive && records.values().any(|other| !other.status.is_terminal()) {
            bail!("another worker may still be writing in this workspace");
        }
        let record = records
            .get_mut(&prior.task_id)
            .context("subagent record no longer available")?;
        if record.parent_session_id != prior.parent_session_id
            || record.ended_at_ms != prior.ended_at_ms
            || record.status != prior.status
            || (!record.status.is_terminal() && record.owner_pid != Some(std::process::id()))
        {
            bail!("subagent changed in another session, refresh before resuming");
        }
        record.status = BackgroundSubagentStatus::Running;
        record.owner_pid = Some(std::process::id());
        record.owner_lease = self.hold_lease();
        record.report_due = false;
        record.ended_at_ms = None;
        record.result = None;
        record.error = None;
        write_persisted_file(
            &self.path,
            &PersistedBackgroundSubagentFile {
                version: PERSISTED_SUBAGENT_TASK_VERSION,
                tasks: records.values().cloned().collect(),
            },
        )?;
        register_live_persisted_task(&prior.task_id);
        *lock(&self.records) = records;
        Ok(())
    }

    fn settle(&self, task_id: &str, snapshot: &BackgroundSubagentSnapshot, ended_at_ms: u64) {
        let prior = lock(&self.records).get(task_id).cloned();
        self.edit_records(|records| {
            if !records.contains_key(task_id)
                && let Some(record) = prior
            {
                records.insert(task_id.to_owned(), record);
            }
            if let Some(record) = records.get_mut(task_id) {
                record.status = snapshot.status;
                record.ended_at_ms = Some(ended_at_ms);
                record.result = snapshot.output.as_deref().map(|output| {
                    truncate_persisted_text(output, MAX_PERSISTED_SUBAGENT_RESULT_CHARS)
                });
                record.error = snapshot.error.as_deref().map(|error| {
                    truncate_persisted_text(error, MAX_PERSISTED_SUBAGENT_RESULT_CHARS)
                });
            }
        });
    }

    fn persist(&self, records: &BTreeMap<String, PersistedBackgroundSubagentTask>) {
        let file = PersistedBackgroundSubagentFile {
            version: PERSISTED_SUBAGENT_TASK_VERSION,
            tasks: records.values().cloned().collect(),
        };
        if let Err(error) = write_persisted_file(&self.path, &file) {
            log::warn!(
                "vanora: warning: could not save background subagent task store {}: {error:#}",
                self.path.display()
            );
        }
    }
}

fn checkpoint_path(store: &Path, task_id: &str) -> Option<PathBuf> {
    if !safe_task_file_id(task_id) {
        return None;
    }
    Some(
        store
            .parent()?
            .join("checkpoints")
            .join(format!("{task_id}.json")),
    )
}

fn read_checkpoint(store: &Path, task_id: &str) -> Option<SubagentRunCheckpoint> {
    let bytes = std::fs::read(checkpoint_path(store, task_id)?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Read a team member's published dispatch without opening its registry for execution.
pub(crate) fn team_dispatch_snapshot(
    link: &crate::runtime::team::TeamDispatch,
) -> Result<BackgroundSubagentSnapshot> {
    let (id, child) = subagent_target(&link.reference)?;
    let mut record = read_persisted_records(&link.store)
        .remove(id)
        .with_context(|| format!("dispatch {:?} is no longer available", link.reference))?;
    if record.parent_session_id.as_deref() != Some(link.owner.as_str()) {
        bail!("the dispatch no longer belongs to the team member who linked it");
    }
    if !record.has_live_owner(&link.store) {
        record.mark_interrupted(&link.store, now_ms());
    }
    let checkpoint = read_checkpoint(&link.store, id);
    record.snapshot(checkpoint.as_ref()).into_subagent(child)
}

fn safe_task_file_id(task_id: &str) -> bool {
    !task_id.is_empty()
        && task_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Drop the oldest finished records past the store's bound, and return their IDs.
fn prune_persisted_records(
    records: &mut BTreeMap<String, PersistedBackgroundSubagentTask>,
) -> Vec<String> {
    let mut pruned = Vec::new();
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
        pruned.push(task_id);
    }
    pruned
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
    write_private_file(path, &serialized, "background subagent task store")
}

/// Create `directory` and its parents, readable only by the owner on Unix.
fn create_private_dir(directory: &Path, what: &str) -> Result<()> {
    std::fs::create_dir_all(directory)
        .with_context(|| format!("create {what} directory {}", directory.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).with_context(
            || {
                format!(
                    "restrict permissions on {what} directory {}",
                    directory.display()
                )
            },
        )?;
    }
    Ok(())
}

/// Replace `path` with `contents` atomically: written to a private temporary file beside it,
/// then renamed over it.
pub(crate) fn write_private_file(path: &Path, serialized: &[u8], what: &str) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("{what} has no parent directory"))?;
    create_private_dir(parent, what)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("{what} has an invalid file name"))?;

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
                    format!("create temporary {what} {}", temporary_path.display())
                });
            }
        }
    }
    let mut staged = staged.with_context(|| format!("could not allocate a {what}"))?;
    let write_result = staged
        .write_all(serialized)
        .and_then(|()| staged.sync_all())
        .with_context(|| format!("write {what} {}", temporary_path.display()));
    drop(staged);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(error);
    }
    if let Err(error) = crate::file_replace::rename(&temporary_path, path) {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(error).with_context(|| format!("replace {what} {}", path.display()));
    }
    #[cfg(unix)]
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("sync {what} directory {}", parent.display()))?;
    Ok(())
}

/// Most bytes a run's history journal grows to before it is rewritten from the bounded history
/// it records.
const MAX_HISTORY_JOURNAL_BYTES: u64 = 4 * 1024 * 1024;

/// One line of a history journal: a version of one agent's entry.
#[derive(Serialize, Deserialize)]
struct JournalLine<Entry> {
    step: usize,
    entry: Entry,
}

/// What a background run's agents did, kept on disk beside the task store so a run restored
/// after a restart still shows it. Each version of an entry is appended as it changes, except
/// the output a running command prints, which the next version carries. The file is rewritten
/// from the bounded history once it grows past [`MAX_HISTORY_JOURNAL_BYTES`] and when the run
/// settles, so it stays about as large as the history itself.
struct HistoryJournal {
    path: PathBuf,
    histories: StepHistories,
    state: Mutex<JournalState>,
}

#[derive(Default)]
struct JournalState {
    file: Option<std::fs::File>,
    bytes: u64,
    /// A write failed; the journal stops so one broken disk does not warn on every event.
    failed: bool,
}

impl HistoryJournal {
    fn new(path: PathBuf, histories: StepHistories) -> Self {
        Self {
            path,
            histories,
            state: Mutex::new(JournalState::default()),
        }
    }

    /// Append the entries of the agent at `step` that changed.
    fn append(&self, step: usize, entries: &[crate::runtime::SubagentHistoryEntry]) {
        let mut state = lock(&self.state);
        if state.failed || entries.is_empty() {
            return;
        }
        let mut lines = Vec::new();
        for entry in entries {
            if serde_json::to_writer(&mut lines, &JournalLine { step, entry }).is_ok() {
                lines.push(b'\n');
            }
        }
        let written = match state.file.as_mut() {
            Some(file) => file.write_all(&lines),
            None => open_journal(&self.path).and_then(|mut file| {
                file.write_all(&lines)?;
                state.file = Some(file);
                Ok(())
            }),
        };
        match written {
            Ok(()) => {
                state.bytes += lines.len() as u64;
                if state.bytes > MAX_HISTORY_JOURNAL_BYTES {
                    self.rewrite(&mut state);
                }
            }
            Err(error) => self.fail(&mut state, &anyhow::Error::from(error)),
        }
    }

    /// Rewrite the journal from the histories the run keeps now.
    fn compact(&self) {
        let mut state = lock(&self.state);
        if !state.failed {
            self.rewrite(&mut state);
        }
    }

    fn rewrite(&self, state: &mut JournalState) {
        let mut lines = Vec::new();
        for (step, history) in self.histories.iter().enumerate() {
            for entry in lock(history).entries() {
                if serde_json::to_writer(&mut lines, &JournalLine { step, entry }).is_ok() {
                    lines.push(b'\n');
                }
            }
        }
        // The open handle goes first: a file still open cannot be replaced on Windows.
        state.file = None;
        match write_private_file(&self.path, &lines, "subagent history journal") {
            Ok(()) => state.bytes = lines.len() as u64,
            Err(error) => self.fail(state, &error),
        }
    }

    fn fail(&self, state: &mut JournalState, error: &anyhow::Error) {
        state.failed = true;
        state.file = None;
        log::warn!(
            "vanora: warning: could not keep the subagent history {}: {error:#}",
            self.path.display()
        );
    }
}

fn open_journal(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent, "subagent history").map_err(std::io::Error::other)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// The histories a journal recorded for a run of `steps` agents. A run the process stopped
/// marks what was still running as cut short at `interrupted_at_ms`.
fn read_journal(
    path: &Path,
    steps: usize,
    interrupted_at_ms: Option<u64>,
) -> Option<Vec<StepHistory>> {
    let source = std::fs::read_to_string(path).ok()?;
    let mut entries = vec![Vec::new(); steps];
    for line in source.lines().filter(|line| !line.trim().is_empty()) {
        // A line cut off by a crash, or written by another version, is skipped.
        let Ok(line) =
            serde_json::from_str::<JournalLine<crate::runtime::SubagentHistoryEntry>>(line)
        else {
            continue;
        };
        if let Some(step) = entries.get_mut(line.step) {
            step.push(line.entry);
        }
    }
    Some(
        entries
            .into_iter()
            .map(|entries| StepHistory::restore(entries, interrupted_at_ms))
            .collect(),
    )
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Queryable snapshot retained for a background invocation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    /// The background workflow or code-mode cell whose script started the run,
    /// such as `cell-2`. A run the agent started itself has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

impl BackgroundSubagentSnapshot {
    pub(crate) fn subagent_ref(&self, index: usize) -> String {
        format!("{}/{}", self.task_id, index + 1)
    }

    pub(crate) fn into_subagent(mut self, child: Option<usize>) -> Result<Self> {
        let Some(index) = child else { return Ok(self) };
        let reference = self.subagent_ref(index);
        let step = self
            .steps
            .get(index)
            .with_context(|| format!("subagent {reference:?} was not found"))?;
        self.status = if !step.status.is_terminal()
            && (self.status == BackgroundSubagentStatus::Cancelling
                || step.activity.as_deref() == Some("stopping"))
        {
            BackgroundSubagentStatus::Cancelling
        } else {
            step.status.run_status()
        };
        self.task_id = reference;
        self.kind = BackgroundSubagentKind::Single;
        self.started_at_ms = step.started_at_ms.unwrap_or(self.started_at_ms);
        self.ended_at_ms = step.ended_at_ms;
        self.output.clone_from(&step.output);
        self.error.clone_from(&step.error);
        self.steps = vec![step.clone()];
        Ok(self)
    }

    fn validate_completion(&mut self) {
        if self.status == BackgroundSubagentStatus::Completed
            && self
                .steps
                .iter()
                .any(|step| step.status == SubagentStepStatus::Failed)
        {
            self.status = BackgroundSubagentStatus::Failed;
            self.error
                .get_or_insert_with(|| "one or more subagents ended without a result".to_owned());
        }
    }
}

pub(crate) fn subagent_target(reference: &str) -> Result<(&str, Option<usize>)> {
    let Some((dispatch, child)) = reference.split_once('/') else {
        return Ok((reference, None));
    };
    let child = child
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .filter(|_| !dispatch.is_empty())
        .with_context(|| format!("invalid subagent reference {reference:?}"))?;
    Ok((dispatch, Some(child)))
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
    run: RunHandle,
}

impl BackgroundSubagentContext {
    /// The run's cancellation, its inbox, and the handle that reports its
    /// steps' progress.
    pub(crate) fn into_parts(self) -> (CancellationToken, AgentQueueHandle, RunHandle) {
        (self.cancellation, self.inbox, self.run)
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
    /// A member can keep running after a sibling is stopped or retried.
    children: Vec<Option<std::sync::Arc<ChildControl>>>,
    /// A batch report can describe an earlier attempt after a member retries.
    batch_result_superseded: bool,
    /// The final attempt chose its outcome and is saving it before publishing it.
    settling: bool,
    /// What each agent of a run this process started did. A run restored
    /// after a restart reads this lazily from its journal.
    histories: Option<StepHistories>,
    journal: Option<std::sync::Arc<HistoryJournal>>,
    /// Resumable conversation and worktree checkpoint for this run.
    checkpoint: Option<std::sync::Arc<Mutex<SubagentRunCheckpoint>>>,
}

impl BackgroundSubagentTask {
    // The live view stays nonterminal until cleanup finishes. The checkpoint
    // records the decision first, even if the process dies before settlement.
    fn stop_steps(
        &self,
        child: Option<usize>,
        status: SubagentStepStatus,
        store: Option<&BackgroundSubagentPersistence>,
    ) -> Result<()> {
        let snapshot = self.state.borrow();
        if snapshot.status.is_terminal() {
            return Ok(());
        }
        let Some(checkpoint) = &self.checkpoint else {
            return Ok(());
        };
        let mut saved = lock(checkpoint);
        let mut changed = false;
        for (index, step) in saved.step_snapshots.iter_mut().enumerate() {
            if child.is_none_or(|selected| selected == index)
                && !snapshot.steps[index].status.is_terminal()
                && step.status != SubagentStepStatus::Cancelled
            {
                step.status = status;
                step.activity = None;
                changed = true;
            }
        }
        if changed && let Some(store) = store {
            store.write_checkpoint(&saved)?;
        }
        Ok(())
    }
}

struct ChildControl {
    cancellation: CancellationToken,
    inbox: AgentQueueHandle,
    retry: bool,
    report: Mutex<ChildReport>,
}

#[derive(Default)]
enum ChildReport {
    #[default]
    Pending,
    Executing,
    Finished(ChildOutcome),
}

struct ChildOutcome {
    result: std::result::Result<String, String>,
    cancelled: bool,
    value: Option<serde_json::Value>,
}

impl ChildControl {
    fn new(parent: &CancellationToken) -> std::sync::Arc<Self> {
        let control = std::sync::Arc::new(Self {
            cancellation: CancellationToken::new(),
            inbox: AgentQueueHandle::new_detached(),
            retry: false,
            report: Mutex::default(),
        });
        control.link_cancellation(parent);
        control
    }

    fn link_cancellation(&self, parent: &CancellationToken) {
        if parent.is_cancelled() {
            self.cancellation.cancel();
        } else if let Ok(runtime) = Handle::try_current() {
            let parent = parent.clone();
            let child = self.cancellation.clone();
            runtime.spawn(async move {
                tokio::select! {
                    _ = parent.cancelled() => child.cancel(),
                    _ = child.cancelled() => {}
                }
            });
        }
    }

    fn take_outcome(&self) -> Option<ChildOutcome> {
        let ChildReport::Finished(mut outcome) = std::mem::take(&mut *lock(&self.report)) else {
            return None;
        };
        outcome.cancelled |= self.cancellation.is_cancelled();
        Some(outcome)
    }
}

impl Drop for ChildControl {
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.inbox.clear_queue();
    }
}

/// The detailed history of each agent in a run, in step order.
type StepHistories = std::sync::Arc<Vec<Mutex<StepHistory>>>;

/// A frontend's access to the session's team and the sessions its members saved.
#[derive(Clone)]
pub(crate) struct TeamAccess {
    /// The session's place in a team, shared with the session itself.
    pub(crate) membership: crate::runtime::team::TeamMembership,
    /// The store this session saves to, where members on the same host save theirs.
    pub(crate) store: Option<crate::runtime::storage::transcript::SessionStore>,
}

/// RAII reservation of `reserved_threads` in a session's `active_threads` cap.
/// Released either explicitly when the run settles or automatically on drop if
/// a foreground future is cancelled/dropped before settling.
struct ThreadReservation {
    active_threads: std::sync::Arc<Mutex<usize>>,
    reserved_threads: AtomicUsize,
    released: AtomicBool,
    live_task_id: Option<String>,
    /// Foreground run state settled to `Cancelled` if its future is dropped
    /// before `RunHandle::settle` runs.
    foreground_run: Option<RunHandle>,
}

impl ThreadReservation {
    fn release_child(&self) {
        let mut active = lock(&self.active_threads);
        if self.reserved_threads.load(Ordering::Relaxed) > 0 {
            self.reserved_threads.fetch_sub(1, Ordering::Relaxed);
            *active -= 1;
        }
    }

    fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut active = lock(&self.active_threads);
        *active -= self.reserved_threads.swap(0, Ordering::Relaxed);
        drop(active);
        if let Some(task_id) = self.live_task_id.as_deref() {
            unregister_live_persisted_task(task_id);
        }
    }
}

impl Drop for ThreadReservation {
    fn drop(&mut self) {
        if !self.released.load(Ordering::Acquire)
            && let Some(run) = &self.foreground_run
        {
            run.settle(BackgroundSubagentStatus::Cancelled, None, None);
        }
        self.release();
    }
}

/// Cloneable handle for updating one run's snapshot as it executes.
#[derive(Clone)]
pub(crate) struct RunHandle {
    task_id: String,
    child: Option<usize>,
    state: watch::Sender<BackgroundSubagentSnapshot>,
    thread_reservation: Option<std::sync::Arc<ThreadReservation>>,
    /// The session's run list, republished whenever this run changes so a
    /// frontend watching the list sees progress, not only starts and ends.
    registry: RunRegistry,
    histories: StepHistories,
    /// Where a persisted run keeps its history on disk.
    journal: Option<std::sync::Arc<HistoryJournal>>,
    /// Resumable conversation and worktree checkpoint for this run.
    checkpoint: std::sync::Arc<Mutex<SubagentRunCheckpoint>>,
    /// Store mirrored on settle and checkpoint writes when persistence is configured.
    persistence: Option<std::sync::Arc<BackgroundSubagentPersistence>>,
}

/// The session's runs and the watch that publishes their snapshots together.
#[derive(Clone)]
struct RunRegistry {
    force_stop: CancellationToken,
    persistence: Option<std::sync::Arc<BackgroundSubagentPersistence>>,
    tasks: std::sync::Arc<Mutex<BTreeMap<String, BackgroundSubagentTask>>>,
    runs: watch::Sender<Vec<BackgroundSubagentSnapshot>>,
}

impl RunRegistry {
    fn publish(&self) {
        let tasks = lock(&self.tasks);
        let runs = tasks
            .values()
            .map(|task| task.state.borrow().clone())
            .collect();
        self.runs.send_replace(runs);
    }

    fn cancel(&self, reference: &str) -> Result<BackgroundSubagentSnapshot> {
        let (task_id, child) = subagent_target(reference)?;
        let (snapshot, changed, saved) = {
            let tasks = lock(&self.tasks);
            let task = tasks
                .get(task_id)
                .with_context(|| format!("background subagent task {task_id:?} was not found"))?;
            if task.settling {
                return task.state.borrow().clone().into_subagent(child);
            }
            let saved = task.stop_steps(
                child,
                SubagentStepStatus::Cancelled,
                self.persistence.as_deref(),
            );
            let changed = if let Some(index) = child {
                if let Some(control) = task.children.get(index).and_then(Option::as_ref) {
                    control.cancellation.cancel();
                    control.inbox.clear_queue();
                }
                task.state.send_if_modified(|snapshot| {
                    if let Some(step) = snapshot.steps.get_mut(index)
                        && !step.status.is_terminal()
                    {
                        step.activity = Some("stopping".to_owned());
                        return true;
                    }
                    false
                })
            } else {
                task.cancellation.cancel();
                for control in task.children.iter().flatten() {
                    control.cancellation.cancel();
                    control.inbox.clear_queue();
                }
                task.state.send_if_modified(|snapshot| {
                    if snapshot.status.is_terminal() {
                        false
                    } else {
                        snapshot.status = BackgroundSubagentStatus::Cancelling;
                        for step in &mut snapshot.steps {
                            if step.status == SubagentStepStatus::Running {
                                step.activity = Some("stopping".to_owned());
                            }
                        }
                        true
                    }
                })
            };
            let snapshot = task.state.borrow().clone();
            if snapshot.status == BackgroundSubagentStatus::Cancelling
                && let Some(inbox) = task.inbox.as_ref()
            {
                inbox.clear_queue();
            }
            (snapshot, changed, saved)
        };
        // Frontends see the run stopping now, not only once it settles.
        if changed {
            self.publish();
        }
        saved.context("stop requested but could not persist the stop decision")?;
        snapshot.into_subagent(child)
    }
}

impl RunHandle {
    pub(crate) fn task_id(&self) -> &str {
        &self.task_id
    }

    pub(crate) fn reference(&self) -> String {
        match self.child {
            Some(index) => format!("{}/{}", self.task_id, index + 1),
            None => self.task_id.clone(),
        }
    }

    pub(crate) fn selected_child(&self) -> Option<usize> {
        self.child
    }

    /// Record the isolated worktree container shared by single or chained steps.
    pub(crate) fn set_shared_worktree(&self, container: PathBuf) {
        self.update_checkpoint(|checkpoint| {
            checkpoint.shared_worktree_container = Some(container);
        });
    }

    /// Show `state` for the changes the agent at `index` delivered.
    fn set_delivery(&self, index: usize, state: Option<SubagentDeliveryState>) {
        self.update_checkpoint(|checkpoint| {
            if let Some(step) = checkpoint.step_snapshots.get_mut(index) {
                step.delivery = state;
            }
        });
        self.update(|snapshot| match snapshot.steps.get_mut(index) {
            Some(step) if step.delivery != state => {
                step.delivery = state;
                true
            }
            _ => false,
        });
    }

    /// Show `state` for the changes that single or chained steps delivered
    /// together.
    pub(crate) fn set_shared_delivery(&self, state: Option<SubagentDeliveryState>) {
        let last = self.state.borrow().steps.len().saturating_sub(1);
        self.set_delivery(last, state);
    }

    /// Who the changes of the whole run belong to, or those of its agent at
    /// `index` when that agent has a worktree of its own.
    pub(crate) fn delivery_owner(
        &self,
        index: Option<usize>,
    ) -> crate::runtime::subagent_workspace::DeliveryOwner {
        let snapshot = self.state.borrow();
        let step = snapshot
            .steps
            .get(index.unwrap_or(snapshot.steps.len().saturating_sub(1)));
        crate::runtime::subagent_workspace::DeliveryOwner {
            reference: match index {
                Some(index) if snapshot.kind != BackgroundSubagentKind::Single => {
                    snapshot.subagent_ref(index)
                }
                _ => snapshot.task_id.clone(),
            },
            session: snapshot.parent_session_id.clone(),
            origin: snapshot.origin.clone(),
            agent: step.map(|step| step.agent.clone()).unwrap_or_default(),
            task: step
                .map(|step| activity_line(&step.prompt, MAX_SUBAGENT_ACTIVITY_CHARS))
                .unwrap_or_default(),
        }
    }

    fn flush_checkpoint_steps(&self, step_snapshots: &[SubagentStepSnapshot]) {
        self.update_checkpoint(|checkpoint| {
            for (index, step) in step_snapshots.iter().enumerate() {
                checkpoint.record_progress(index, step);
            }
        });
    }

    fn update_checkpoint(&self, change: impl FnOnce(&mut SubagentRunCheckpoint)) {
        let mut checkpoint = lock(&self.checkpoint);
        change(&mut checkpoint);
        if let Some(persistence) = &self.persistence {
            persistence.save_checkpoint(&checkpoint);
        }
    }

    /// Change this run's snapshot and republish the session's run list when
    /// `change` says it changed anything.
    fn update(&self, change: impl FnOnce(&mut BackgroundSubagentSnapshot) -> bool) {
        let changed = {
            let _tasks = lock(&self.registry.tasks);
            self.state.send_if_modified(change)
        };
        if changed {
            self.registry.publish();
        }
    }

    /// Progress reporting for the step at `index`, in request order.
    pub(crate) fn step(&self, index: usize) -> StepProgress {
        StepProgress {
            run: self.clone(),
            index,
        }
    }

    /// Settle this attempt while preserving siblings that are still executing.
    pub(crate) fn settle(
        &self,
        status: BackgroundSubagentStatus,
        output: Option<String>,
        error: Option<String>,
    ) -> BackgroundSubagentSnapshot {
        let (snapshot, finished) = {
            let mut tasks = lock(&self.registry.tasks);
            let task = tasks.get_mut(&self.task_id);
            let mut snapshot = self.state.borrow().clone();
            let ended = now_ms();
            let decisions: Vec<_> = lock(&self.checkpoint)
                .step_snapshots
                .iter()
                .map(|step| step.status)
                .collect();
            for (index, step) in snapshot.steps.iter_mut().enumerate() {
                let retrying = task.as_ref().is_some_and(|task| {
                    task.children
                        .get(index)
                        .and_then(Option::as_ref)
                        .is_some_and(|child| child.retry)
                });
                if !self.child.map_or(!retrying, |selected| index == selected) {
                    continue;
                }
                if let Some(outcome) = task
                    .as_ref()
                    .and_then(|task| task.children.get(index))
                    .and_then(Option::as_ref)
                    .and_then(|control| control.take_outcome())
                {
                    self.record_child_outcome(index, step, outcome);
                }
                step.activity = None;
                if !step.status.is_terminal() {
                    let pending = step.status == SubagentStepStatus::Pending;
                    step.status = match status {
                        _ if matches!(
                            decisions[index],
                            SubagentStepStatus::Cancelled | SubagentStepStatus::Interrupted
                        ) =>
                        {
                            decisions[index]
                        }
                        BackgroundSubagentStatus::Cancelled => SubagentStepStatus::Cancelled,
                        BackgroundSubagentStatus::Interrupted => SubagentStepStatus::Interrupted,
                        _ if pending && self.child.is_none() && error.is_none() => {
                            SubagentStepStatus::Skipped
                        }
                        _ => {
                            step.error = Some(
                                error
                                    .clone()
                                    .unwrap_or_else(|| MISSING_SUBAGENT_RESULT.to_owned()),
                            );
                            SubagentStepStatus::Failed
                        }
                    };
                    step.ended_at_ms = Some(ended);
                } else if self.child.is_some()
                    && status == BackgroundSubagentStatus::Failed
                    && step.status == SubagentStepStatus::Completed
                {
                    step.status = SubagentStepStatus::Failed;
                    step.error = output.clone().or_else(|| error.clone());
                }
            }

            let mut active = false;
            let mut superseded = self.child.is_some();
            if let Some(task) = task {
                if let Some(index) = self.child {
                    task.children[index] = None;
                } else {
                    if let Some(inbox) = task.inbox.take() {
                        inbox.clear_queue();
                    }
                    for child in &mut task.children {
                        if child.as_ref().is_some_and(|child| !child.retry) {
                            *child = None;
                        }
                    }
                }
                active = task.inbox.is_some() || task.children.iter().any(Option::is_some);
                task.settling = !active;
                superseded = task.batch_result_superseded;
            }
            if !active {
                snapshot.ended_at_ms = Some(ended);
                if superseded {
                    let steps = &snapshot.steps;
                    snapshot.status = if steps
                        .iter()
                        .any(|step| step.status == SubagentStepStatus::Failed)
                    {
                        BackgroundSubagentStatus::Failed
                    } else if steps
                        .iter()
                        .any(|step| step.status == SubagentStepStatus::Interrupted)
                    {
                        BackgroundSubagentStatus::Interrupted
                    } else if steps
                        .iter()
                        .any(|step| step.status == SubagentStepStatus::Cancelled)
                    {
                        BackgroundSubagentStatus::Cancelled
                    } else {
                        BackgroundSubagentStatus::Completed
                    };
                } else {
                    snapshot.status = if status == BackgroundSubagentStatus::Cancelled
                        && snapshot
                            .steps
                            .iter()
                            .any(|step| step.status == SubagentStepStatus::Interrupted)
                    {
                        BackgroundSubagentStatus::Interrupted
                    } else {
                        status
                    };
                    snapshot.output = output;
                    snapshot.error = error;
                }
                snapshot.validate_completion();
            }
            self.flush_checkpoint_steps(&snapshot.steps);
            if active {
                self.release_threads();
                self.state.send_replace(snapshot.clone());
            }
            (snapshot, (!active).then_some(ended))
        };
        if let Some(ended) = finished {
            // A writer in another session can hold the store lock. Keep the
            // run available to readers and hold off resuming it until saved.
            self.compact_journal();
            if let Some(persistence) = &self.persistence {
                persistence.settle(&self.task_id, &snapshot, ended);
            }
            let mut tasks = lock(&self.registry.tasks);
            self.release_threads();
            self.state.send_replace(snapshot.clone());
            if let Some(task) = tasks.get_mut(&self.task_id) {
                task.settling = false;
                // Once settled and persisted to disk, release the in-memory
                // checkpoint transcript and step histories so long-running
                // sessions with many background subagents stay bounded in RAM.
                if self.persistence.is_some() {
                    task.checkpoint = None;
                    task.histories = None;
                    task.journal = None;
                }
            }
        }
        self.registry.publish();
        snapshot
            .into_subagent(self.child)
            .expect("registered subagent")
    }

    /// Rewrite the run's history journal from what it keeps, once it has ended.
    fn compact_journal(&self) {
        if let Some(journal) = &self.journal {
            journal.compact();
        }
    }

    fn record_child_outcome(
        &self,
        index: usize,
        step: &mut SubagentStepSnapshot,
        outcome: ChildOutcome,
    ) {
        let ended = now_ms();
        step.activity = None;
        step.ended_at_ms = Some(ended);
        step.last_progress_at_ms = Some(ended);
        step.status = if outcome.cancelled {
            if lock(&self.checkpoint).step_snapshots[index].status
                == SubagentStepStatus::Interrupted
            {
                SubagentStepStatus::Interrupted
            } else {
                SubagentStepStatus::Cancelled
            }
        } else if outcome.result.is_ok() {
            SubagentStepStatus::Completed
        } else {
            SubagentStepStatus::Failed
        };
        let (completed_output, completed_value) = match outcome.result {
            Ok(output) => {
                step.output = Some(truncate_persisted_text(
                    &output,
                    MAX_SUBAGENT_STEP_OUTPUT_CHARS,
                ));
                step.value = outcome.value;
                if outcome.cancelled {
                    (None, None)
                } else {
                    (Some(output), step.value.clone())
                }
            }
            Err(error) => {
                step.error = Some(truncate_persisted_text(
                    &error,
                    MAX_SUBAGENT_STEP_OUTPUT_CHARS,
                ));
                (None, None)
            }
        };
        self.update_checkpoint(|checkpoint| {
            let saved = &mut checkpoint.steps[index];
            saved.completed_output = completed_output;
            saved.completed_value = completed_value;
            checkpoint.step_snapshots[index] = step.clone();
        });
    }

    /// Release this run's share of the session thread cap exactly once.
    fn release_threads(&self) {
        if let Some(reservation) = &self.thread_reservation {
            reservation.release();
        }
    }

    /// A non-owning handle for observers (such as `WorkflowSubagents`) that must
    /// not pin the run's thread-slot reservation alive if the executor drops.
    fn without_thread_reservation(&self) -> Self {
        Self {
            task_id: self.task_id.clone(),
            child: self.child,
            state: self.state.clone(),
            thread_reservation: None,
            registry: self.registry.clone(),
            histories: self.histories.clone(),
            journal: self.journal.clone(),
            checkpoint: self.checkpoint.clone(),
            persistence: self.persistence.clone(),
        }
    }
}

/// A workflow keeps its children's live records through completion and cancellation.
#[derive(Clone, Default)]
pub(crate) struct WorkflowSubagents(std::sync::Arc<Mutex<WorkflowSubagentState>>);

#[derive(Default)]
struct WorkflowSubagentState {
    closed: bool,
    stopping: bool,
    settled_children: Vec<BackgroundSubagentSnapshot>,
    children: Vec<RunHandle>,
    delivered_checkouts: Vec<PathBuf>,
}

impl WorkflowSubagents {
    /// Record the container of a delivered checkout that stays on disk for
    /// later steps, so the workflow can remove it when it completes.
    pub(crate) fn hold_checkout(&self, container: PathBuf) {
        let mut state = lock(&self.0);
        if !state.delivered_checkouts.contains(&container) {
            state.delivered_checkouts.push(container);
        }
    }

    pub(crate) fn take_checkouts(&self) -> Vec<PathBuf> {
        std::mem::take(&mut lock(&self.0).delivered_checkouts)
    }

    pub(crate) fn attach_settled(&self, snapshot: BackgroundSubagentSnapshot) {
        let mut state = lock(&self.0);
        if !state
            .settled_children
            .iter()
            .any(|existing| existing.task_id == snapshot.task_id)
        {
            state.settled_children.push(snapshot);
        }
    }

    pub(crate) fn register(
        &self,
        begin: impl FnOnce() -> Result<RunRegistration>,
    ) -> Result<RunRegistration> {
        let mut state = lock(&self.0);
        if state.closed || state.stopping {
            bail!("workflow stopped before the subagent could launch");
        }
        let registration = begin()?;
        let reference = registration.run.reference();
        state
            .settled_children
            .retain(|existing| existing.task_id != reference);
        state
            .children
            .retain(|existing| existing.reference() != reference);
        state
            .children
            .push(registration.run.without_thread_reservation());
        Ok(registration)
    }

    pub(crate) fn close(&self) {
        lock(&self.0).closed = true;
    }

    pub(crate) fn snapshots(&self) -> Vec<BackgroundSubagentSnapshot> {
        let state = lock(&self.0);
        let mut snapshots = state.settled_children.clone();
        snapshots.extend(state.children.iter().map(|run| {
            run.state
                .borrow()
                .clone()
                .into_subagent(run.child)
                .expect("registered subagent")
        }));
        snapshots
    }

    pub(crate) fn cancel(&self) {
        let children = {
            let mut state = lock(&self.0);
            state.stopping = true;
            state.children.clone()
        };
        for run in children {
            let _ = run.registry.cancel(&run.reference());
        }
    }

    pub(crate) async fn wait_for_exit(&self) {
        let children = lock(&self.0)
            .children
            .iter()
            .map(|run| (run.state.subscribe(), run.child))
            .collect::<Vec<_>>();
        for (mut state, child) in children {
            let _ = state
                .wait_for(|run| {
                    child.map_or_else(
                        || run.status.is_terminal(),
                        |index| run.steps[index].status.is_terminal(),
                    )
                })
                .await;
        }
    }
}

/// Progress reporting for one step of a run, from the executor running its
/// child agent. Every report republishes the session's run list, so a
/// frontend sees the step start, what its agent does, and how it ended.
#[derive(Clone)]
pub(crate) struct StepProgress {
    run: RunHandle,
    index: usize,
}

/// Keeps a child's controls available through workspace delivery, which can
/// still be in progress after its model loop has ended.
pub(crate) struct SubagentExecution {
    progress: StepProgress,
    control: std::sync::Arc<ChildControl>,
    inbox: AgentQueueHandle,
}

impl SubagentExecution {
    pub(crate) fn cancellation(&self) -> &CancellationToken {
        &self.control.cancellation
    }

    pub(crate) fn inbox(&self) -> &AgentQueueHandle {
        &self.inbox
    }
}

impl Drop for SubagentExecution {
    fn drop(&mut self) {
        if self.control.retry {
            return;
        }
        let mut tasks = lock(&self.progress.run.registry.tasks);
        if let Some(task) = tasks.get_mut(self.progress.run.task_id())
            && let Some(child) = task.children.get_mut(self.progress.index)
            && child
                .as_ref()
                .is_some_and(|current| std::sync::Arc::ptr_eq(current, &self.control))
            && let Some(outcome) = self.control.take_outcome()
        {
            *child = None;
            if let Some(reservation) = &self.progress.run.thread_reservation {
                reservation.release_child();
            }
            let run = &self.progress.run;
            run.state.send_if_modified(|snapshot| {
                let index = self.progress.index;
                run.record_child_outcome(index, &mut snapshot.steps[index], outcome);
                true
            });
            drop(tasks);
            run.registry.publish();
        }
    }
}

impl StepProgress {
    pub(crate) fn conversation_id(&self) -> String {
        format!("{}/{}", self.run.task_id(), self.index + 1)
    }

    pub(crate) fn execution(
        &self,
        dispatch_inbox: Option<&AgentQueueHandle>,
    ) -> Option<SubagentExecution> {
        let tasks = lock(&self.run.registry.tasks);
        let control = tasks
            .get(self.run.task_id())?
            .children
            .get(self.index)?
            .as_ref()?
            .clone();
        *lock(&control.report) = ChildReport::Executing;
        let inbox = dispatch_inbox.map_or_else(
            || control.inbox.clone(),
            |inbox| control.inbox.with_dispatch_inbox(inbox),
        );
        Some(SubagentExecution {
            progress: self.clone(),
            control,
            inbox,
        })
    }

    /// Change the step and republish the run when `change` says it changed.
    fn update_step(&self, change: impl FnOnce(&mut SubagentStepSnapshot) -> bool) {
        let index = self.index;
        self.run.update(|snapshot| {
            let Some(step) = snapshot.steps.get_mut(index) else {
                return false;
            };
            if !change(step) {
                return false;
            }
            step.last_progress_at_ms = Some(now_ms());
            true
        });
    }

    pub(crate) fn set_directory(&self, cwd: &Path) {
        self.update_step(|step| {
            step.cwd = Some(cwd.to_path_buf());
            true
        });
    }

    pub(crate) fn set_worktree(&self, container: PathBuf) {
        self.run.update_checkpoint(|checkpoint| {
            checkpoint.steps[self.index].worktree_container = Some(container);
        });
    }

    pub(crate) fn set_context_window(&self, context_window: u64) {
        if context_window == 0 {
            return;
        }
        self.update_step(|step| {
            if step.context_window == context_window {
                return false;
            }
            step.context_window = context_window;
            true
        });
    }

    pub(crate) fn set_delivery(&self, state: Option<SubagentDeliveryState>) {
        self.run.set_delivery(self.index, state);
    }

    pub(crate) fn delivery_owner(&self) -> crate::runtime::subagent_workspace::DeliveryOwner {
        self.run.delivery_owner(Some(self.index))
    }

    /// Completes when the session no longer waits for cancelled agents.
    pub(crate) async fn force_stopped(&self) {
        self.run.registry.force_stop.cancelled().await;
    }

    /// Record one canonical conversation message produced by this step so a
    /// cancelled or interrupted run can resume from the exact turn boundary.
    pub(crate) fn record_message(&self, message: &crate::runtime::model::Message) {
        let progress = self.run.state.borrow().steps[self.index].clone();
        self.run.update_checkpoint(|checkpoint| {
            checkpoint.steps[self.index].messages.push(message.clone());
            checkpoint.record_progress(self.index, &progress);
        });
    }

    /// The permissions this step's conversation was last told about.
    pub(crate) fn announced_permissions(
        &self,
    ) -> Option<crate::runtime::agent::AnnouncedPermissions> {
        lock(&self.run.checkpoint).steps[self.index]
            .announced_permissions
            .clone()
    }

    pub(crate) fn record_permissions(
        &self,
        announced: Option<crate::runtime::agent::AnnouncedPermissions>,
    ) {
        if self.announced_permissions() != announced {
            self.run.update_checkpoint(|checkpoint| {
                checkpoint.steps[self.index].announced_permissions = announced;
            });
        }
    }

    pub(crate) fn preparing(&self, activity: &str) {
        self.update_step(|step| {
            step.activity = Some(activity.to_owned());
            true
        });
    }

    pub(crate) fn awaiting_approval(&self, tool: &str) -> StepApproval {
        let label = format!("waiting for approval: {tool}");
        let mut previous = None;
        self.update_step(|step| {
            previous = step.activity.replace(label.clone());
            true
        });
        StepApproval {
            step: self.clone(),
            label,
            previous,
        }
    }

    /// The child agent started.
    pub(crate) fn started(&self) {
        self.update_step(|step| {
            step.status = SubagentStepStatus::Running;
            step.started_at_ms = Some(now_ms());
            step.activity = Some("starting".to_owned());
            self.run.update_checkpoint(|checkpoint| {
                checkpoint.record_progress(self.index, step);
            });
            true
        });
    }

    /// Record the child agent's event in its history, and what it says about
    /// its progress in the step. Streaming text is left out, so the run list
    /// changes per turn, tool call and message, not per token; a running
    /// command's output reaches the history at once and the run list at a
    /// slower pace.
    pub(crate) fn observe(&self, event: &crate::runtime::AgentEvent) {
        // A command's running output and streamed assistant text reach the journal with the
        // next settled version of their entry, not once per chunk.
        let journaled = self.run.journal.is_some()
            && !matches!(
                event,
                crate::runtime::AgentEvent::ToolCallOutput { .. }
                    | crate::runtime::AgentEvent::AssistantStream { .. }
                    | crate::runtime::AgentEvent::TextDelta { .. }
            );
        let (revision, unjournaled) = match self.run.histories.get(self.index) {
            Some(history) => {
                let mut history = lock(history);
                let recorded = history.record(event, now_ms());
                let revision = (recorded == Recorded::Changed).then(|| history.revision());
                let unjournaled = if journaled && recorded != Recorded::Nothing {
                    history.take_unjournaled()
                } else {
                    Vec::new()
                };
                (revision, unjournaled)
            }
            None => (None, Vec::new()),
        };
        if let Some(journal) = &self.run.journal {
            journal.append(self.index, &unjournaled);
        }
        self.update_step(|step| {
            let mut changed = observe_progress(step, event);
            if let Some(revision) = revision {
                step.history_revision = revision;
                changed = true;
            }
            changed
        });
    }

    /// The child agent ended with `result`; `cancelled` says the run was
    /// stopped, which outranks the error that stopping caused.
    pub(crate) fn finished(&self, result: &std::result::Result<String, String>, cancelled: bool) {
        self.finished_with_value(result, cancelled, None);
    }

    pub(crate) fn finished_with_value(
        &self,
        result: &std::result::Result<String, String>,
        cancelled: bool,
        value: Option<serde_json::Value>,
    ) {
        let outcome = ChildOutcome {
            result: result.clone(),
            cancelled,
            value,
        };
        {
            let tasks = lock(&self.run.registry.tasks);
            if let Some(control) = tasks
                .get(self.run.task_id())
                .and_then(|task| task.children.get(self.index))
                .and_then(Option::as_ref)
            {
                let mut report = lock(&control.report);
                if !matches!(*report, ChildReport::Pending) {
                    // Workspace delivery can still be using this child's checkout.
                    *report = ChildReport::Finished(outcome);
                    return;
                }
            }
        }
        self.update_step(|step| {
            self.run.record_child_outcome(self.index, step, outcome);
            true
        });
    }
}

pub(crate) struct StepApproval {
    step: StepProgress,
    label: String,
    previous: Option<String>,
}

impl Drop for StepApproval {
    fn drop(&mut self) {
        self.step.update_step(|step| {
            if step.activity.as_deref() != Some(&self.label) {
                return false;
            }
            step.activity = self.previous.take();
            true
        });
    }
}

/// Apply what a child agent's event says about its progress to its step:
/// turns, tool calls, tokens, what it does now and its recent activity.
/// Returns whether the step changed.
fn observe_progress(step: &mut SubagentStepSnapshot, event: &crate::runtime::AgentEvent) -> bool {
    use crate::runtime::AgentEvent;
    match event {
        AgentEvent::TurnStart { .. } => {
            step.turns = step.turns.saturating_add(1);
            step.activity = Some("waiting for model".to_owned());
        }
        AgentEvent::ToolCallStart { name, input, .. } => {
            let activity = tool_activity(name, input);
            step.tool_calls = step.tool_calls.saturating_add(1);
            push_log(step, format!("▸ {activity}"));
            step.activity = Some(activity);
        }
        AgentEvent::ToolCallEnd {
            name,
            content,
            is_error,
            ..
        } => {
            if *is_error {
                push_log(
                    step,
                    activity_line(
                        &format!("✗ {name}: {}", content.lines().next().unwrap_or_default()),
                        MAX_SUBAGENT_ACTIVITY_CHARS,
                    ),
                );
            }
            step.activity = Some("waiting for model".to_owned());
        }
        AgentEvent::AutoRetryStart {
            attempt,
            max_attempts,
            error_message,
            ..
        } => {
            step.activity = Some(format!("retrying model request ({attempt}/{max_attempts})"));
            push_log(
                step,
                activity_line(error_message, MAX_SUBAGENT_ACTIVITY_CHARS),
            );
        }
        AgentEvent::AgentError { message } => {
            push_log(step, activity_line(message, MAX_SUBAGENT_ACTIVITY_CHARS));
        }
        AgentEvent::MessageEnd { message }
            if message.get("role").and_then(serde_json::Value::as_str) == Some("assistant") =>
        {
            let Some(line) = assistant_first_line(message) else {
                return false;
            };
            push_log(step, format!("“{line}”"));
        }
        AgentEvent::TurnEnd { usage, .. } => {
            if let Some(usage) = usage {
                observe_usage(step, usage, None);
            }
        }
        AgentEvent::CompactionEnd {
            result: Some(result),
            ..
        } => {
            if let Some(usage) = result.usage.as_ref() {
                observe_usage(step, usage, Some(result.estimated_tokens_after));
            } else {
                step.context_tokens = result.estimated_tokens_after;
            }
        }
        _ => return false,
    }
    true
}

/// Add one child model response's usage to the step's totals and context.
fn observe_usage(
    step: &mut SubagentStepSnapshot,
    usage: &crate::runtime::ProviderUsage,
    context_tokens: Option<u64>,
) {
    let tokens = usage.input_tokens.saturating_add(usage.output_tokens);
    step.tokens = step.tokens.saturating_add(tokens);
    let read = (usage.cache_read_tokens > 0 || !usage.cache_read_unreported)
        .then_some(usage.cache_read_tokens);
    let write = (usage.cache_write_tokens > 0 || !usage.cache_write_unreported)
        .then_some(usage.cache_write_tokens);
    let prompt = usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
    if prompt > 0 {
        step.cache.add(prompt, read, write);
    }
    if let Some(cost) = &usage.cost
        && cost.total.is_finite()
    {
        step.cost += cost.total;
    }
    if let Some(context_tokens) = context_tokens.or((prompt > 0).then_some(prompt)) {
        step.context_tokens = context_tokens;
    }
}

fn push_log(step: &mut SubagentStepSnapshot, entry: String) {
    if step.log.len() >= MAX_SUBAGENT_STEP_LOG {
        step.log.remove(0);
    }
    step.log.push(entry);
}

/// The first non-empty line of an assistant message's text.
fn assistant_first_line(message: &serde_json::Value) -> Option<String> {
    let text = match message.get("content") {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(serde_json::Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| activity_line(line, MAX_SUBAGENT_ACTIVITY_CHARS))
}

/// A run registered with the session, plus the handles its executor needs.
pub(crate) struct RunRegistration {
    pub run: RunHandle,
    pub cancellation: CancellationToken,
    pub inbox: AgentQueueHandle,
    initial_record: Option<PersistedBackgroundSubagentTask>,
}

impl RunRegistration {
    pub(crate) fn persist_start(&mut self) {
        if let Some(mut record) = self.initial_record.take()
            && let Some(persistence) = &self.run.persistence
        {
            record.owner_lease = persistence.hold_lease();
            persistence.upsert(record);
            // The run can be stopped after registration but before this write.
            persistence.save_checkpoint(&lock(&self.run.checkpoint));
        }
    }
}

/// Each dispatch keeps the usage destination of its originating session.
pub(crate) type RecordChildUsage =
    std::sync::Arc<dyn Fn(&str, &str, &crate::runtime::ProviderUsage) -> Result<()> + Send + Sync>;

/// Session-local task registry. Spawned tasks own only their cancellation and
/// state handles, so dropping the session can request cancellation for every
/// outstanding job.
pub(crate) struct BackgroundSubagentManager {
    pub(crate) record_usage: Option<RecordChildUsage>,
    tasks: std::sync::Arc<Mutex<BTreeMap<String, BackgroundSubagentTask>>>,
    /// Number of child agents reserved by live runs in this session.
    active_threads: std::sync::Arc<Mutex<usize>>,
    runs: watch::Sender<Vec<BackgroundSubagentSnapshot>>,
    persistence: Option<std::sync::Arc<BackgroundSubagentPersistence>>,
    namespace: std::sync::Arc<str>,
    next_id: std::sync::Arc<AtomicU64>,
    handle: Option<Handle>,
    /// Whether this is the session's own handle. Only that one cancels the
    /// outstanding runs when it is dropped; the clones that executors, child
    /// agents and frontends hold come and go while runs keep going.
    owner: bool,
    /// Only the restored parent may initiate recovery, once on its first turn.
    recovery_session: Mutex<Option<String>>,
    /// Ends agents that did not stop when they were cancelled, without
    /// waiting longer for them. The session is closing.
    force_stop: CancellationToken,
    /// How long the parent's run waits for background agents before it ends,
    /// in a session that nothing can start a later turn in.
    completion_wait: std::sync::Arc<OnceLock<Duration>>,
}

impl Clone for BackgroundSubagentManager {
    fn clone(&self) -> Self {
        Self {
            record_usage: self.record_usage.clone(),
            tasks: self.tasks.clone(),
            active_threads: self.active_threads.clone(),
            runs: self.runs.clone(),
            persistence: self.persistence.clone(),
            namespace: self.namespace.clone(),
            next_id: self.next_id.clone(),
            handle: self.handle.clone(),
            owner: false,
            recovery_session: Mutex::default(),
            force_stop: self.force_stop.clone(),
            completion_wait: self.completion_wait.clone(),
        }
    }
}

impl BackgroundSubagentManager {
    /// Create an in-memory manager without restoring persisted task records.
    pub(crate) fn new() -> Self {
        Self::new_with_persistence(None)
    }

    /// Create a manager that restores records from `persistence_path`.
    /// Reconcile orphaned work without launching any jobs during construction.
    pub(crate) fn with_persistence(persistence_path: PathBuf) -> Self {
        Self::new_with_persistence(Some(persistence_path))
    }

    fn new_with_persistence(persistence_path: Option<PathBuf>) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let manager_id = NEXT_BACKGROUND_SUBAGENT_MANAGER_ID.fetch_add(1, Ordering::Relaxed);
        let namespace = format!("{:x}-{now:x}-{manager_id:x}", std::process::id());
        let persistence = persistence_path.map(|path| {
            std::sync::Arc::new(BackgroundSubagentPersistence::load(
                path,
                now_ms(),
                namespace.clone(),
            ))
        });
        let mut tasks = BTreeMap::new();
        if let Some(persistence) = &persistence {
            for (task_id, record) in lock(&persistence.records).iter() {
                // Non-terminal records left in `persistence.records` belong to
                // another live process or session; keep them on disk without
                // counting them against this manager's active slots.
                if !record.status.is_terminal() {
                    continue;
                }
                let snapshot = {
                    let checkpoint = persistence.load_checkpoint(task_id).filter(|saved| {
                        saved.task_id == *task_id
                            && saved.kind == record.kind
                            && saved.tasks.len() == record.tasks.len()
                            && saved.steps.len() == record.tasks.len()
                            && saved.step_snapshots.len() == record.tasks.len()
                    });
                    record.snapshot(checkpoint.as_ref())
                };
                let (state, _) = watch::channel(snapshot);
                tasks.insert(
                    task_id.clone(),
                    BackgroundSubagentTask {
                        cancellation: CancellationToken::new(),
                        state,
                        inbox: None,
                        children: Vec::new(),
                        batch_result_superseded: false,
                        settling: false,
                        histories: None,
                        journal: None,
                        checkpoint: None,
                    },
                );
            }
        }
        let manager = Self {
            record_usage: None,
            tasks: std::sync::Arc::new(Mutex::new(tasks)),
            active_threads: std::sync::Arc::new(Mutex::new(0)),
            runs: watch::channel(Vec::new()).0,
            persistence,
            namespace: std::sync::Arc::from(namespace),
            next_id: std::sync::Arc::new(AtomicU64::new(1)),
            handle: Handle::try_current().ok(),
            owner: true,
            recovery_session: Mutex::default(),
            force_stop: CancellationToken::new(),
            completion_wait: std::sync::Arc::default(),
        };
        manager.publish_runs();
        manager
    }

    fn registry(&self) -> RunRegistry {
        RunRegistry {
            force_stop: self.force_stop.clone(),
            persistence: self.persistence.clone(),
            tasks: self.tasks.clone(),
            runs: self.runs.clone(),
        }
    }

    fn publish_runs(&self) {
        self.registry().publish();
    }

    pub(crate) fn runs(&self) -> Vec<BackgroundSubagentSnapshot> {
        let mut runs = lock(&self.tasks)
            .values()
            .map(|task| task.state.borrow().clone())
            .collect::<Vec<_>>();
        if let Some(persistence) = &self.persistence {
            for (task_id, record) in lock(&persistence.records).iter() {
                if !runs.iter().any(|run| run.task_id == *task_id) {
                    runs.push(persistence.snapshot(record));
                }
            }
        }
        runs
    }

    fn persisted_snapshot(&self, task_id: &str) -> Option<BackgroundSubagentSnapshot> {
        self.persistence.as_ref().and_then(|persistence| {
            lock(&persistence.records)
                .get(task_id)
                .map(|record| persistence.snapshot(record))
        })
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Vec<BackgroundSubagentSnapshot>> {
        self.runs.subscribe()
    }

    /// Register and save a run that a test will drive without an executor.
    #[cfg(test)]
    pub(crate) fn begin_run(
        &self,
        start: BackgroundSubagentStart,
        background: bool,
    ) -> Result<RunRegistration> {
        let mut registration = self.register_run(start, background, CancellationToken::new())?;
        registration.persist_start();
        Ok(registration)
    }

    /// Register a foreground run the current turn waits on. Its cancellation
    /// is a child of the turn's, so interrupting the turn stops the run while
    /// stopping the run from a frontend leaves the turn going.
    ///
    /// The caller cancels the returned token once the run settles, which also
    /// ends the task that forwards the turn's cancellation to it.
    pub(crate) fn begin_foreground_run(
        &self,
        start: BackgroundSubagentStart,
        turn: &CancellationToken,
    ) -> Result<RunRegistration> {
        let run = self.linked_foreground_token(turn);
        self.register_run(start, false, run.clone())
            .inspect_err(|_| run.cancel())
    }

    fn linked_foreground_token(&self, turn: &CancellationToken) -> CancellationToken {
        let run = CancellationToken::new();
        if turn.is_cancelled() {
            run.cancel();
        } else if let Some(runtime) = self.handle.clone().or_else(|| Handle::try_current().ok()) {
            let (turn, linked) = (turn.clone(), run.clone());
            runtime.spawn(async move {
                tokio::select! {
                    _ = turn.cancelled() => linked.cancel(),
                    _ = linked.cancelled() => {}
                }
            });
        }
        run
    }

    fn register_run(
        &self,
        start: BackgroundSubagentStart,
        background: bool,
        cancellation: CancellationToken,
    ) -> Result<RunRegistration> {
        let number = self.next_id.fetch_add(1, Ordering::Relaxed);
        let task_id = format!("subagent-{}-{number:08}", self.namespace);
        let inbox = AgentQueueHandle::new_detached();
        let started_at_ms = now_ms();
        let reserved_threads = start.tasks.len();
        // Each step starts when the executor reaches it, which is what a chain
        // or a batch larger than the parallel limit waits for.
        let steps = steps_from_specs(&start.tasks, SubagentStepStatus::Pending, started_at_ms);
        let histories: StepHistories = std::sync::Arc::new(
            steps
                .iter()
                .map(|_| Mutex::new(StepHistory::default()))
                .collect(),
        );
        // Persisted runs keep both history and resumable checkpoints on disk so
        // cancelled or interrupted foreground and background runs can resume.
        let journal = self
            .persistence
            .as_ref()
            .and_then(|persistence| persistence.history_path(&task_id))
            .map(|path| std::sync::Arc::new(HistoryJournal::new(path, histories.clone())));
        let checkpoint = std::sync::Arc::new(Mutex::new(SubagentRunCheckpoint::from_start(
            task_id.clone(),
            &start,
            steps.clone(),
        )));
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
            origin: start.origin.clone(),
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
                    children: (0..reserved_threads)
                        .map(|_| Some(ChildControl::new(&cancellation)))
                        .collect(),
                    batch_result_superseded: false,
                    settling: false,
                    histories: Some(histories.clone()),
                    journal: journal.clone(),
                    checkpoint: Some(checkpoint.clone()),
                },
            );
        }

        let initial_record = self.persistence.as_ref().map(|_| {
            register_live_persisted_task(&task_id);
            PersistedBackgroundSubagentTask::from_start(task_id.clone(), start, started_at_ms)
        });
        let live_task_id = initial_record.as_ref().map(|record| record.task_id.clone());
        let mut run = RunHandle {
            task_id,
            child: None,
            state,
            thread_reservation: None,
            registry: self.registry(),
            histories,
            journal,
            checkpoint,
            persistence: self.persistence.clone(),
        };
        self.attach_reservation(&mut run, reserved_threads, live_task_id, background);
        self.publish_runs();

        Ok(RunRegistration {
            run,
            cancellation,
            inbox,
            initial_record,
        })
    }

    fn attach_reservation(
        &self,
        run: &mut RunHandle,
        reserved_threads: usize,
        live_task_id: Option<String>,
        background: bool,
    ) {
        run.thread_reservation = Some(std::sync::Arc::new(ThreadReservation {
            active_threads: self.active_threads.clone(),
            reserved_threads: AtomicUsize::new(reserved_threads),
            released: AtomicBool::new(false),
            live_task_id,
            foreground_run: (!background).then(|| run.without_thread_reservation()),
        }));
    }

    pub(crate) fn prepare_recovery(&self, session: String) {
        *lock(&self.recovery_session) = Some(session);
    }

    pub(crate) fn take_recovery(&self, session: &str) -> bool {
        lock(&self.recovery_session).take().as_deref() == Some(session)
    }

    pub(crate) fn recovery_checkpoint(&self, task_id: &str) -> Option<SubagentRunCheckpoint> {
        let snapshot = {
            let tasks = lock(&self.tasks);
            if let Some(task) = tasks.get(task_id) {
                if let Some(checkpoint) = &task.checkpoint {
                    return Some(lock(checkpoint).clone());
                }
                Some(task.state.borrow().clone())
            } else {
                None
            }
        }
        .or_else(|| self.persisted_snapshot(task_id))?;
        let persistence = self.persistence.as_ref()?;
        persistence.load_checkpoint(task_id).filter(|saved| {
            saved.task_id == task_id
                && saved.kind == snapshot.kind
                && saved.tasks.len() == snapshot.steps.len()
                && saved.steps.len() == snapshot.steps.len()
                && saved.step_snapshots.len() == snapshot.steps.len()
        })
    }

    /// Notice runs in the shared store whose owner died while this session
    /// was open.
    pub(crate) fn reconcile_store(&self) {
        if let Some(persistence) = &self.persistence {
            persistence.reconcile();
        }
    }

    /// Promise the parent the outcome of the resumed run `reference`.
    pub(crate) fn expect_report(&self, reference: &str) {
        if let Some(persistence) = &self.persistence
            && let Ok((task_id, _)) = subagent_target(reference)
        {
            persistence.set_report_due(task_id, true);
        }
    }

    /// The parent's conversation now contains `text`. Runs whose outcome it
    /// reports do not have to be reported again.
    pub(crate) fn acknowledge_reports(&self, text: &str) {
        let Some(persistence) = &self.persistence else {
            return;
        };
        let reported = lock(&persistence.records)
            .values()
            .filter(|record| record.report_due && text.contains(&record.task_id))
            .map(|record| record.task_id.clone())
            .collect::<Vec<_>>();
        for task_id in reported {
            // The parent can also read about a run that still works.
            if self
                .snapshot(&task_id)
                .is_ok_and(|run| run.status.is_terminal())
            {
                persistence.set_report_due(&task_id, false);
            }
        }
    }

    /// Runs of `session` that ended without the parent being told. An
    /// interrupted run is not among them, because the session resumes it.
    pub(crate) fn unreported_runs(&self, session: &str) -> Vec<BackgroundSubagentSnapshot> {
        let Some(persistence) = &self.persistence else {
            return Vec::new();
        };
        let due = lock(&persistence.records)
            .values()
            .filter(|record| {
                record.report_due
                    && record.parent_session_id.as_deref() == Some(session)
                    && matches!(
                        record.status,
                        BackgroundSubagentStatus::Completed
                            | BackgroundSubagentStatus::Failed
                            | BackgroundSubagentStatus::Cancelled
                    )
            })
            .map(|record| record.task_id.clone())
            .collect::<Vec<_>>();
        due.iter()
            .filter_map(|task_id| self.snapshot(task_id).ok())
            .collect()
    }

    /// Have the parent's runs wait up to `limit` for background agents.
    pub(crate) fn set_completion_wait(&self, limit: Duration) {
        let _ = self.completion_wait.set(limit);
    }

    pub(crate) fn completion_wait(&self) -> Option<Duration> {
        self.completion_wait.get().copied()
    }

    /// Whether an agent of `session` delivered changes that nobody has
    /// settled, as far as this session knows.
    pub(crate) fn has_open_deliveries(&self, session: &str) -> bool {
        lock(&self.tasks).values().any(|task| {
            let run = task.state.borrow();
            run.parent_session_id.as_deref() == Some(session)
                && run.steps.iter().any(|step| {
                    matches!(
                        step.delivery,
                        Some(SubagentDeliveryState::Pending | SubagentDeliveryState::Held)
                    )
                })
        })
    }

    /// Show `state` for the changes that `reference` delivered.
    pub(crate) fn set_delivery(&self, reference: &str, state: SubagentDeliveryState) {
        let Ok((task_id, child)) = subagent_target(reference) else {
            return;
        };
        {
            let tasks = lock(&self.tasks);
            let Some(task) = tasks.get(task_id) else {
                return;
            };
            let set = |steps: &mut Vec<SubagentStepSnapshot>| {
                // The members of a chain deliver together, when the last ends.
                let index = child.unwrap_or(steps.len().saturating_sub(1));
                match steps.get_mut(index) {
                    Some(step) if step.delivery != Some(state) => {
                        step.delivery = Some(state);
                        true
                    }
                    _ => false,
                }
            };
            if !task
                .state
                .send_if_modified(|snapshot| set(&mut snapshot.steps))
            {
                return;
            }
            if let Some(checkpoint) = &task.checkpoint {
                let mut saved = lock(checkpoint);
                set(&mut saved.step_snapshots);
                if let Some(persistence) = &self.persistence {
                    persistence.save_checkpoint(&saved);
                }
            } else if let Some(persistence) = &self.persistence
                && let Some(mut saved) = persistence.load_checkpoint(task_id)
                && set(&mut saved.step_snapshots)
            {
                persistence.save_checkpoint(&saved);
            }
        }
        self.publish_runs();
    }

    /// Stop every run and wait until each has saved what it did. An agent that
    /// does not stop in time is ended.
    pub(crate) async fn shut_down(&self) {
        /// How long agents have to stop by themselves.
        const STOP_WAIT: Duration = Duration::from_secs(10);
        /// How long an ended agent's worktree has to be delivered.
        const DELIVERY_WAIT: Duration = Duration::from_secs(5);

        if self.active_count() == 0 {
            return;
        }
        self.cancel_all();
        if !self.wait_until_idle(STOP_WAIT).await {
            self.force_stop.cancel();
            if !self.wait_until_idle(DELIVERY_WAIT).await {
                log::warn!(
                    "vanora: {} subagent run(s) did not settle before the session closed",
                    self.active_count()
                );
            }
        }
    }

    /// Wait up to `limit` until no run is active, and say whether that is so.
    pub(crate) async fn wait_until_idle(&self, limit: Duration) -> bool {
        let mut runs = self.runs.subscribe();
        tokio::time::timeout(
            limit,
            runs.wait_for(|runs| runs.iter().all(|run| run.status.is_terminal())),
        )
        .await
        .is_ok()
    }

    /// Inspect a terminal run and load its resumable checkpoint, validating
    /// ownership by `parent_session_id` when present.
    pub(crate) fn inspect_for_resume(
        &self,
        reference: &str,
        parent_session_id: Option<&str>,
    ) -> Result<(BackgroundSubagentSnapshot, SubagentRunCheckpoint)> {
        let (task_id, child) = subagent_target(reference)?;
        let (snapshot, checkpoint) = {
            let tasks = lock(&self.tasks);
            if let Some(task) = tasks.get(task_id) {
                (
                    task.state.borrow().clone(),
                    task.checkpoint
                        .as_ref()
                        .map(|checkpoint| lock(checkpoint).clone()),
                )
            } else {
                drop(tasks);
                let snapshot = self
                    .persisted_snapshot(task_id)
                    .with_context(|| format!("subagent task {task_id:?} was not found"))?;
                (snapshot, None)
            }
        };
        if let (Some(owner), Some(caller)) =
            (snapshot.parent_session_id.as_deref(), parent_session_id)
            && !caller.is_empty()
            && owner != caller
        {
            bail!("subagent task {task_id:?} belongs to another session");
        }
        Self::require_resumable(&snapshot, child, None)?;
        let mut checkpoint = checkpoint
            .or_else(|| {
                self.persistence
                    .as_ref()
                    .and_then(|persistence| persistence.load_checkpoint(task_id))
            })
            .unwrap_or_else(|| SubagentRunCheckpoint::from_snapshot(&snapshot));
        checkpoint.step_snapshots = snapshot.steps.clone();
        if checkpoint.steps.len() < checkpoint.tasks.len() {
            checkpoint
                .steps
                .resize_with(checkpoint.tasks.len(), SubagentStepCheckpoint::default);
        }
        Ok((snapshot.into_subagent(child)?, checkpoint))
    }

    fn require_resumable(
        snapshot: &BackgroundSubagentSnapshot,
        child: Option<usize>,
        task: Option<&BackgroundSubagentTask>,
    ) -> Result<()> {
        if task.is_some_and(|task| task.settling) {
            bail!("subagent {:?} is still saving its result", snapshot.task_id);
        }
        let (status, reference) = if let Some(index) = child {
            let reference = snapshot.subagent_ref(index);
            let step = snapshot
                .steps
                .get(index)
                .with_context(|| format!("subagent {reference:?} was not found"))?;
            if snapshot.status == BackgroundSubagentStatus::Cancelling {
                bail!("the dispatch for {reference:?} is stopping");
            }
            if !snapshot.status.is_terminal() && snapshot.kind != BackgroundSubagentKind::Parallel {
                bail!(
                    "subagent {reference:?} shares a workspace with its active dispatch; wait for the dispatch to settle"
                );
            }
            if task
                .and_then(|task| task.children.get(index))
                .is_some_and(Option::is_some)
                && step.status.is_terminal()
            {
                bail!("subagent {reference:?} is still settling its current attempt");
            }
            (step.status.run_status(), reference)
        } else {
            (snapshot.status, snapshot.task_id.clone())
        };
        if !status.is_terminal() {
            bail!(
                "subagent {reference:?} is still {}; use send_message to steer it or task_get to inspect it",
                status.as_str()
            );
        }
        Ok(())
    }

    /// Reactivate a stopped/interrupted/failed/completed run in the foreground
    /// under its original `task_id`, returning both the live registration and
    /// its saved checkpoint snapshot.
    pub(crate) fn begin_resumed_foreground_run(
        &self,
        task_id: &str,
        reopen_completed: bool,
        turn: &CancellationToken,
    ) -> Result<(RunRegistration, SubagentRunCheckpoint)> {
        let run = self.linked_foreground_token(turn);
        self.resume_run_with(task_id, reopen_completed, false, false, run.clone())
            .inspect_err(|_| run.cancel())
    }

    fn resume_run_with(
        &self,
        reference: &str,
        reopen_completed: bool,
        background: bool,
        exclusive: bool,
        cancellation: CancellationToken,
    ) -> Result<(RunRegistration, SubagentRunCheckpoint)> {
        let (task_id, selected) = subagent_target(reference)?;
        let (_, checkpoint_data) = self.inspect_for_resume(reference, None)?;
        let prior_snapshot = self.snapshot(task_id)?;
        let restored_histories = self.restore_histories(&prior_snapshot);
        let inbox = AgentQueueHandle::new_detached();
        let resumed_at_ms = now_ms();

        let (mut run, checkpoint_data, reserved_threads) = {
            let mut tasks = lock(&self.tasks);
            if !tasks.contains_key(task_id) {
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
                let (state, _) = watch::channel(prior_snapshot.clone());
                tasks.insert(
                    task_id.to_owned(),
                    BackgroundSubagentTask {
                        cancellation: CancellationToken::new(),
                        state,
                        inbox: None,
                        children: Vec::new(),
                        batch_result_superseded: false,
                        settling: false,
                        histories: restored_histories.clone(),
                        journal: None,
                        checkpoint: Some(std::sync::Arc::new(Mutex::new(checkpoint_data.clone()))),
                    },
                );
            }
            let task = tasks.get(task_id).expect("task exists");
            let mut next_snapshot = task.state.borrow().clone();
            Self::require_resumable(&next_snapshot, selected, Some(task))?;
            let target_status = selected.map_or(next_snapshot.status, |index| {
                next_snapshot.steps[index].status.run_status()
            });
            if target_status == BackgroundSubagentStatus::Completed && !reopen_completed {
                bail!(
                    "subagent {reference:?} already completed; provide a new task to continue it"
                );
            }
            if background && next_snapshot.status.is_terminal() {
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
            let task = tasks.get_mut(task_id).expect("task exists");
            let checkpoint = task
                .checkpoint
                .get_or_insert_with(|| std::sync::Arc::new(Mutex::new(checkpoint_data.clone())));
            let mut saved = lock(checkpoint);
            let step_count = next_snapshot.steps.len();
            if saved.tasks.len() != step_count || saved.step_snapshots.len() != step_count {
                bail!("inconsistent checkpoint for subagent {reference:?}");
            }
            saved
                .steps
                .resize_with(step_count, SubagentStepCheckpoint::default);
            let kind = saved.kind;
            let should_run = |index: usize, status: SubagentStepStatus| -> bool {
                if let Some(selected) = selected {
                    return index == selected;
                }
                if status != SubagentStepStatus::Completed {
                    return true;
                }
                if !reopen_completed {
                    return false;
                }
                !matches!(kind, BackgroundSubagentKind::Chain) || index + 1 == step_count
            };
            let steps_to_run = next_snapshot
                .steps
                .iter()
                .enumerate()
                .filter(|(index, step)| should_run(*index, step.status))
                .count()
                .max(1);
            {
                let mut active = lock(&self.active_threads);
                if *active + steps_to_run > MAX_ACTIVE_SUBAGENT_THREADS {
                    bail!(
                        "this session already has {} active subagent threads; at most {MAX_ACTIVE_SUBAGENT_THREADS} run at once",
                        *active
                    );
                }
                if let Some(persistence) = &self.persistence {
                    persistence.claim(&next_snapshot, exclusive)?;
                }
                *active += steps_to_run;
            }

            let histories = task
                .histories
                .clone()
                .or(restored_histories)
                .unwrap_or_else(|| {
                    std::sync::Arc::new(
                        (0..step_count)
                            .map(|_| Mutex::new(StepHistory::default()))
                            .collect(),
                    )
                });
            next_snapshot.status = BackgroundSubagentStatus::Running;
            next_snapshot.ended_at_ms = None;
            next_snapshot.output = None;
            next_snapshot.error = None;
            task.children.resize_with(step_count, || None);
            for (index, step) in next_snapshot.steps.iter_mut().enumerate() {
                if should_run(index, step.status) {
                    task.children[index] = Some(if selected.is_some() {
                        std::sync::Arc::new(ChildControl {
                            cancellation: cancellation.clone(),
                            inbox: inbox.clone(),
                            retry: true,
                            report: Mutex::default(),
                        })
                    } else {
                        ChildControl::new(&cancellation)
                    });
                    step.status = SubagentStepStatus::Pending;
                    step.started_at_ms = None;
                    step.ended_at_ms = None;
                    step.output = None;
                    step.value = None;
                    step.error = None;
                    step.activity = None;
                    step.delivery = None;
                    if let Some(history) = histories.get(index) {
                        step.history_revision = lock(history)
                            .record_notice("Resumed from saved progress", resumed_at_ms);
                    }
                    saved.steps[index].completed_output = None;
                    saved.steps[index].completed_value = None;
                    saved.step_snapshots[index] = step.clone();
                } else {
                    saved.record_progress(index, step);
                }
            }
            task.batch_result_superseded = selected.is_some();
            if selected.is_none() {
                task.cancellation = cancellation.clone();
                task.inbox = Some(inbox.clone());
            }
            task.histories = Some(histories.clone());
            if task.journal.is_none() {
                task.journal = self
                    .persistence
                    .as_ref()
                    .and_then(|persistence| persistence.history_path(task_id))
                    .map(|path| std::sync::Arc::new(HistoryJournal::new(path, histories.clone())));
            }
            if let Some(journal) = &task.journal {
                for (index, history) in histories.iter().enumerate() {
                    let entries = lock(history).take_unjournaled();
                    journal.append(index, &entries);
                }
            }
            if let Some(persistence) = &self.persistence {
                persistence.save_checkpoint(&saved);
            }
            task.state.send_replace(next_snapshot);
            (
                RunHandle {
                    task_id: task_id.to_owned(),
                    child: selected,
                    state: task.state.clone(),
                    thread_reservation: None,
                    registry: self.registry(),
                    histories,
                    journal: task.journal.clone(),
                    checkpoint: checkpoint.clone(),
                    persistence: self.persistence.clone(),
                },
                saved.clone(),
                steps_to_run,
            )
        };

        self.attach_reservation(
            &mut run,
            reserved_threads,
            self.persistence.as_ref().map(|_| task_id.to_owned()),
            background,
        );
        self.publish_runs();

        Ok((
            RunRegistration {
                run,
                cancellation,
                inbox,
                initial_record: None,
            },
            checkpoint_data,
        ))
    }

    /// Start a background job on the active Tokio runtime and retain its result.
    ///
    /// The job future is polled on a Tokio blocking worker. This lets a
    /// background subagent use local callback state without imposing `Send` on
    /// the whole agent/provider future; the task entry point itself still must
    /// be safe to transfer to that worker.
    #[cfg(test)]
    pub(crate) fn start<F, Fut>(&self, start: BackgroundSubagentStart, job: F) -> Result<String>
    where
        F: FnOnce(BackgroundSubagentContext) -> Fut + Send + 'static,
        Fut: Future<Output = Result<BackgroundSubagentResult>> + 'static,
    {
        self.start_owned(start, None, job)
    }

    pub(crate) fn start_owned<F, Fut>(
        &self,
        start: BackgroundSubagentStart,
        workflow: Option<&WorkflowSubagents>,
        job: F,
    ) -> Result<String>
    where
        F: FnOnce(BackgroundSubagentContext) -> Fut + Send + 'static,
        Fut: Future<Output = Result<BackgroundSubagentResult>> + 'static,
    {
        let begin = || self.register_run(start, true, CancellationToken::new());
        let registration = match workflow {
            Some(workflow) => workflow.register(begin)?,
            None => begin()?,
        };
        self.spawn_registered_job(registration, job)
    }

    /// Resume a stopped, interrupted, failed, or completed run in the
    /// background under its original `task_id`.
    pub(crate) fn resume_owned<F, Fut>(
        &self,
        task_id: &str,
        reopen_completed: bool,
        exclusive: bool,
        workflow: Option<&WorkflowSubagents>,
        job: F,
    ) -> Result<String>
    where
        F: FnOnce(BackgroundSubagentContext, SubagentRunCheckpoint) -> Fut + Send + 'static,
        Fut: Future<Output = Result<BackgroundSubagentResult>> + 'static,
    {
        let mut captured_checkpoint = None;
        let mut begin = || {
            let (registration, checkpoint) = self.resume_run_with(
                task_id,
                reopen_completed,
                true,
                exclusive,
                CancellationToken::new(),
            )?;
            captured_checkpoint = Some(checkpoint);
            Ok(registration)
        };
        let registration = match workflow {
            Some(workflow) => workflow.register(begin)?,
            None => begin()?,
        };
        let checkpoint = captured_checkpoint.expect("resume_run_with captured checkpoint");
        self.spawn_registered_job(registration, move |context| job(context, checkpoint))
    }

    fn spawn_registered_job<F, Fut>(
        &self,
        mut registration: RunRegistration,
        job: F,
    ) -> Result<String>
    where
        F: FnOnce(BackgroundSubagentContext) -> Fut + Send + 'static,
        Fut: Future<Output = Result<BackgroundSubagentResult>> + 'static,
    {
        let runtime = self
            .handle
            .clone()
            .or_else(|| Handle::try_current().ok())
            .context("background subagents require an active Tokio runtime")?;
        let task_id = registration.run.reference();
        let run_for_task = registration.run.clone();
        let task_cancel = registration.cancellation.clone();
        let task_runtime = runtime.clone();
        drop(runtime.spawn_blocking(move || {
            // The receipt only needs a live registration. Save the initial
            // record before executing any child work on the blocking worker.
            registration.persist_start();
            if task_cancel.is_cancelled() {
                run_for_task.settle(BackgroundSubagentStatus::Cancelled, None, None);
                return;
            }
            let context = BackgroundSubagentContext {
                cancellation: registration.cancellation,
                inbox: registration.inbox,
                run: registration.run,
            };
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
            run_for_task.settle(status, output, error);
        }));

        Ok(task_id)
    }

    /// The run's current snapshot. A run this process holds reports its live
    /// state, with step progress and the untruncated result; one evicted from
    /// memory falls back to its persisted record.
    pub(crate) fn snapshot(&self, reference: &str) -> Result<BackgroundSubagentSnapshot> {
        let (task_id, child) = subagent_target(reference)?;
        let snapshot = lock(&self.tasks)
            .get(task_id)
            .map(|task| task.state.borrow().clone());
        snapshot
            .or_else(|| self.persisted_snapshot(task_id))
            .with_context(|| format!("background subagent task {task_id:?} was not found"))?
            .into_subagent(child)
    }

    pub(crate) fn team_dispatch(
        &self,
        reference: &str,
        member: &str,
    ) -> Result<crate::runtime::team::TeamDispatch> {
        let snapshot = self.snapshot(reference)?;
        if snapshot.parent_session_id.as_deref() != Some(member) {
            bail!("subagent {reference:?} belongs to another session");
        }
        let store = self
            .persistence
            .as_ref()
            .context("sharing a dispatch requires a saved subagent run")?;
        Ok(crate::runtime::team::TeamDispatch {
            reference: snapshot.task_id,
            owner: member.to_owned(),
            store: store.path.clone(),
        })
    }

    /// What the agent at `step` of the run did, from after the history
    /// revision `after`, or all of it without one. A run restored after a
    /// restart reads the history its journal kept, and has an empty one
    /// without a journal.
    pub(crate) fn history(
        &self,
        task_id: &str,
        step: usize,
        after: Option<u64>,
    ) -> Result<SubagentHistoryPage> {
        let (task_id, child) = subagent_target(task_id)?;
        let step = child.unwrap_or(step);
        let held = lock(&self.tasks)
            .get(task_id)
            .map(|task| (task.state.borrow().clone(), task.histories.clone()));
        let (snapshot, histories) = match held {
            Some(held) => held,
            None => {
                let snapshot = self.persisted_snapshot(task_id).with_context(|| {
                    format!("background subagent task {task_id:?} was not found")
                })?;
                (snapshot, None)
            }
        };
        let steps = snapshot.steps.len();
        if step >= steps {
            bail!("subagent run {task_id:?} has no agent {step}; it has {steps}");
        }
        let histories = histories.or_else(|| self.restore_histories(&snapshot));
        Ok(histories
            .as_ref()
            .and_then(|histories| histories.get(step))
            .map_or_else(
                || SubagentHistoryPage::empty(task_id, step),
                |history| lock(history).page(task_id, step, after),
            ))
    }

    /// Read a restored run's histories from its journal once, and keep them
    /// with the run so later reads continue from them.
    fn restore_histories(&self, snapshot: &BackgroundSubagentSnapshot) -> Option<StepHistories> {
        let interrupted_at = (snapshot.status == BackgroundSubagentStatus::Interrupted)
            .then(|| snapshot.ended_at_ms.unwrap_or_else(now_ms));
        let histories: StepHistories = std::sync::Arc::new(
            self.persistence
                .as_ref()?
                .load_history(&snapshot.task_id, snapshot.steps.len(), interrupted_at)?
                .into_iter()
                .map(Mutex::new)
                .collect(),
        );
        let mut tasks = lock(&self.tasks);
        match tasks.get_mut(&snapshot.task_id) {
            // Keep restored histories cached only while a task is non-terminal;
            // terminal inspections read from disk on demand without pinning RAM.
            Some(task) if !task.state.borrow().status.is_terminal() => {
                Some(task.histories.get_or_insert(histories).clone())
            }
            _ => Some(histories),
        }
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
        let (task_id, child) = subagent_target(task_id)?;
        let message = message.into();
        let tasks = lock(&self.tasks);
        let task = tasks
            .get(task_id)
            .with_context(|| format!("background subagent task {task_id:?} was not found"))?;
        let (status, inbox, step_count) = {
            let snapshot = task.state.borrow();
            let (status, inbox) = if let Some(index) = child {
                let step = snapshot
                    .steps
                    .get(index)
                    .with_context(|| format!("subagent {task_id}/{} was not found", index + 1))?;
                let control = task.children.get(index).and_then(Option::as_deref);
                let status = if control.is_some_and(|control| control.cancellation.is_cancelled())
                    && !step.status.is_terminal()
                {
                    BackgroundSubagentStatus::Cancelling
                } else {
                    step.status.run_status()
                };
                (status, control.map(|control| &control.inbox))
            } else {
                let inbox = task.inbox.as_ref().or_else(|| {
                    task.children
                        .iter()
                        .flatten()
                        .next()
                        .map(|child| &child.inbox)
                });
                (snapshot.status, inbox)
            };
            (status, inbox.cloned(), snapshot.steps.len())
        };
        if status == BackgroundSubagentStatus::Interrupted {
            return Ok(BackgroundSubagentMessageOutcome::Interrupted);
        }
        if status != BackgroundSubagentStatus::Running {
            return Ok(BackgroundSubagentMessageOutcome::NotRunning(status));
        }
        let Some(inbox) = inbox else {
            return Ok(BackgroundSubagentMessageOutcome::NotRunning(status));
        };
        match behavior {
            PromptBehavior::Steer => {
                inbox.steer(message.clone());
            }
            PromptBehavior::FollowUp => {
                inbox.follow_up(message.clone());
            }
        }
        // A single agent's page can show the message as soon as it is accepted; a message to a
        // batch goes to whichever child reaches its boundary first, so it appears when delivered.
        let queued = child
            .or_else(|| (step_count == 1).then_some(0))
            .and_then(|index| {
                let history = task.histories.as_ref()?.get(index)?;
                let revision = lock(history).record_queued_prompt(&message, now_ms());
                Some((index, revision))
            });
        if let Some((index, revision)) = queued {
            task.state.send_if_modified(|snapshot| {
                if let Some(step) = snapshot.steps.get_mut(index) {
                    step.history_revision = revision;
                    return true;
                }
                false
            });
        }
        drop(tasks);
        if queued.is_some() {
            self.publish_runs();
        }
        Ok(BackgroundSubagentMessageOutcome::Accepted)
    }

    pub(crate) fn cancel(&self, reference: &str) -> Result<BackgroundSubagentSnapshot> {
        self.registry().cancel(reference)
    }

    pub(crate) async fn wait(
        &self,
        task_id: &str,
        cancellation: &CancellationToken,
        timeout: Option<Duration>,
    ) -> Result<Option<BackgroundSubagentSnapshot>> {
        let (task_id, child) = subagent_target(task_id)?;
        let mut state = {
            let tasks = lock(&self.tasks);
            let task = tasks
                .get(task_id)
                .with_context(|| format!("background subagent task {task_id:?} was not found"))?;
            task.state.subscribe()
        };
        let deadline = timeout.map(|timeout| Instant::now() + timeout);

        loop {
            let snapshot = state.borrow().clone().into_subagent(child)?;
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
            if task.settling {
                continue;
            }
            // A lost owner already implies interruption on load. Preserve any
            // explicit stops and let the workers persist their final messages.
            let _ = task.stop_steps(None, SubagentStepStatus::Interrupted, None);
            task.cancellation.cancel();
            for child in task.children.iter().flatten() {
                child.cancellation.cancel();
                child.inbox.clear_queue();
            }
            task.state.send_if_modified(|snapshot| {
                if snapshot.status.is_terminal() {
                    false
                } else {
                    snapshot.status = BackgroundSubagentStatus::Cancelling;
                    true
                }
            });
            if let Some(inbox) = &task.inbox {
                inbox.clear_queue();
            }
        }
        drop(tasks);
        self.publish_runs();
    }
}

impl Default for BackgroundSubagentManager {
    fn default() -> Self {
        Self::new()
    }
}

/// A frontend's handle on the agents a session orchestrates: read and watch
/// its subagent runs and what their agents did, steer or queue input for a
/// running one, stop one, list its workflow cells, and read its team.
///
/// It holds the run registry, the cell registry and the team registry instead
/// of the session, so it keeps working while the session is busy with a turn,
/// which is when agents usually need watching. It sees only the runs the
/// session started: the workspace's run store also keeps records other
/// sessions left behind.
#[derive(Clone)]
pub struct SubagentControl {
    manager: BackgroundSubagentManager,
    session_id: std::sync::Arc<dyn Fn() -> String + Send + Sync>,
    workflows: Option<crate::runtime::workflow::WorkflowRuns>,
    processes: Option<
        std::sync::Arc<
            std::sync::Mutex<std::sync::Arc<dyn crate::runtime::tool_command::ToolCommandExecutor>>,
        >,
    >,
    team: Option<TeamAccess>,
}

impl SubagentControl {
    pub(crate) fn new(
        manager: BackgroundSubagentManager,
        session_id: std::sync::Arc<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        Self {
            manager,
            session_id,
            workflows: None,
            processes: None,
            team: None,
        }
    }

    /// List or stop the session's workflow runs through `runs`.
    pub(crate) fn with_workflows(mut self, runs: crate::runtime::workflow::WorkflowRuns) -> Self {
        self.workflows = Some(runs);
        self
    }

    /// List or stop the session's background shell processes through `executor`.
    pub(crate) fn with_processes(
        mut self,
        executor: std::sync::Arc<
            std::sync::Mutex<std::sync::Arc<dyn crate::runtime::tool_command::ToolCommandExecutor>>,
        >,
    ) -> Self {
        self.processes = Some(executor);
        self
    }

    /// Read the team through `team`, when the session has a registry.
    pub(crate) fn with_team(mut self, team: Option<TeamAccess>) -> Self {
        self.team = team;
        self
    }

    /// The session's workflow runs, running and finished.
    pub fn workflow_runs(&self) -> Vec<crate::runtime::WorkflowRunSnapshot> {
        self.workflows
            .as_ref()
            .map(crate::runtime::workflow::WorkflowRuns::snapshot)
            .unwrap_or_default()
    }

    /// Request cancellation of an active workflow run in this session.
    pub fn stop_workflow(&self, run_id: &str) -> Result<bool> {
        self.workflows
            .as_ref()
            .map_or(Ok(false), |workflows| workflows.stop(run_id))
    }

    /// The session's background shell processes, running and recently exited.
    pub fn background_processes(&self) -> Vec<crate::protocol::BackgroundProcessSnapshot> {
        let Some(processes) = &self.processes else {
            return Vec::new();
        };
        let executor = processes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        executor.background_processes()
    }

    /// Request termination of a background shell process in this session.
    pub fn stop_process(&self, session_id: &str) -> Result<bool> {
        let processes = self
            .processes
            .as_ref()
            .context("this session has no command process handle")?;
        let executor = processes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        executor.stop_background_session(session_id)
    }

    fn team(&self) -> Result<&TeamAccess> {
        self.team
            .as_ref()
            .context("this session has no team registry")
    }

    /// The team the session joined: its name, its other members and its shared tasks. A session
    /// in no team reads as an empty snapshot, so nothing about other sessions leaks into it.
    pub fn team_snapshot(&self) -> Result<crate::runtime::TeamSnapshot> {
        let team = self.team()?;
        crate::runtime::team::snapshot(&team.membership, &(self.session_id)())
    }

    /// Join the team named `team`, or the workspace's team without a name. Returns its name.
    pub fn join_team(&self, team: Option<&str>) -> Result<String> {
        let access = self.team()?;
        if access.store.is_none() {
            bail!("joining a team requires a saved session");
        }
        access
            .membership
            .join(&(self.session_id)(), team)
            .map(|(team, _)| team)
    }

    /// Leave the team the session is in. Returns the team it left.
    pub fn leave_team(&self) -> Result<Option<String>> {
        Ok(self.team()?.membership.leave())
    }

    /// What the team member `session` did, read from the conversation it saved. Pass the
    /// revision of the last read as `known` to receive no entries when nothing changed since.
    pub fn team_history(
        &self,
        session: &str,
        known: Option<u64>,
    ) -> Result<crate::runtime::TeamSessionHistory> {
        let team = self.team()?;
        let store = team
            .store
            .as_ref()
            .context("this session saves no sessions, so it cannot read another one")?;
        let (_, root) = team
            .membership
            .current(&(self.session_id)())
            .context("this session is in no team; join one with /team join")?;
        crate::runtime::team::session_history(&root, store, session, known)
    }

    /// Keep the runs this session started, newest first.
    pub fn own(&self, runs: Vec<BackgroundSubagentSnapshot>) -> Vec<BackgroundSubagentSnapshot> {
        let session_id = (self.session_id)();
        let mut runs = runs
            .into_iter()
            .filter(|run| run.parent_session_id.as_deref() == Some(session_id.as_str()))
            .collect::<Vec<_>>();
        runs.sort_by_key(|run| std::cmp::Reverse(run.started_at_ms));
        runs
    }

    /// This session's runs, newest first.
    pub fn runs(&self) -> Vec<BackgroundSubagentSnapshot> {
        self.own(self.manager.runs())
    }

    /// Watch every run in the registry; pass what it yields through
    /// [`SubagentControl::own`] for this session's.
    pub fn subscribe(&self) -> watch::Receiver<Vec<BackgroundSubagentSnapshot>> {
        self.manager.subscribe()
    }

    fn owned(&self, task_id: &str) -> Result<BackgroundSubagentSnapshot> {
        let snapshot = self.manager.snapshot(task_id)?;
        if snapshot.parent_session_id.as_deref() != Some((self.session_id)().as_str()) {
            bail!("subagent run {task_id:?} belongs to another session");
        }
        Ok(snapshot)
    }

    /// One of this session's runs.
    pub fn snapshot(&self, task_id: &str) -> Result<BackgroundSubagentSnapshot> {
        self.owned(task_id)
    }

    /// What the agent at `step` of one of this session's runs did: the
    /// messages it received and wrote, its reasoning, its tool calls with
    /// their input and results, and its turns. Pass the revision of the last
    /// page read as `after` to receive only the entries changed since; a page
    /// with `more` set has further changes waiting.
    pub fn history(
        &self,
        task_id: &str,
        step: usize,
        after: Option<u64>,
    ) -> Result<SubagentHistoryPage> {
        self.owned(task_id)?;
        self.manager.history(task_id, step, after)
    }

    /// Steer a running run at its agents' next turn boundary, or queue a
    /// follow-up for when they would otherwise stop.
    pub fn message(
        &self,
        task_id: &str,
        message: impl Into<String>,
        behavior: PromptBehavior,
    ) -> Result<BackgroundSubagentMessageOutcome> {
        self.owned(task_id)?;
        self.manager.message(task_id, message, behavior)
    }

    /// Stop a run: every agent in it is cancelled, and branches already
    /// committed are kept. A finished run is returned unchanged.
    pub fn stop(&self, task_id: &str) -> Result<BackgroundSubagentSnapshot> {
        self.owned(task_id)?;
        self.manager.cancel(task_id)
    }
}

impl Drop for BackgroundSubagentManager {
    fn drop(&mut self) {
        if self.owner {
            self.cancel_all();
        }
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
    execute_selected_subagent_invocation(invocation, None, |_, task| executor(task)).await
}

/// Execute a dispatch, or resume one member at its original position.
pub(crate) async fn execute_selected_subagent_invocation<F, Fut, T>(
    invocation: &SubagentInvocation,
    selected: Option<(usize, String)>,
    executor: F,
) -> Result<Vec<SubagentExecutionResult<T>>>
where
    F: Fn(usize, SubagentTask) -> Fut,
    Fut: Future<Output = Result<T>>,
    T: Display,
{
    if let Some((index, previous)) = selected {
        let tasks = match invocation {
            SubagentInvocation::Single(task) => std::slice::from_ref(task),
            SubagentInvocation::Parallel(tasks) | SubagentInvocation::Chain(tasks) => tasks,
        };
        let mut task = tasks
            .get(index)
            .context("saved dispatch has no matching subagent")?
            .clone();
        validate_task(&task, "subagent task")?;
        if matches!(invocation, SubagentInvocation::Chain(_)) {
            task.task = task.task.replace("{previous}", &previous);
        }
        let result = executor(index, task.clone())
            .await
            .map_err(|error| format!("{error:#}"));
        return Ok(vec![execution_result(&task, result)]);
    }
    match invocation {
        SubagentInvocation::Single(task) => {
            validate_task(task, "single subagent task")?;
            let result = executor(0, task.clone())
                .await
                .map_err(|error| format!("{error:#}"));
            Ok(vec![execution_result(task, result)])
        }
        SubagentInvocation::Parallel(tasks) => {
            validate_tasks(tasks, "parallel subagent tasks")?;

            let mut results = Vec::with_capacity(tasks.len());
            for (batch_index, batch) in tasks.chunks(MAX_PARALLEL_SUBAGENTS).enumerate() {
                let futures = batch.iter().cloned().enumerate().map(|(offset, task)| {
                    let future =
                        executor(batch_index * MAX_PARALLEL_SUBAGENTS + offset, task.clone());
                    async move { (task, future.await.map_err(|error| format!("{error:#}"))) }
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
            for (index, original_task) in tasks.iter().enumerate() {
                let mut task = original_task.clone();
                task.task = task.task.replace("{previous}", &previous);

                let result = executor(index, task.clone())
                    .await
                    .map_err(|error| format!("{error:#}"));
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
                    isolation: None,
                    owns: Vec::new(),
                    context: crate::runtime::SubagentContext::Fresh,
                    model: None,
                    model_source: None,
                    schema: None,
                },
                BackgroundSubagentTaskSpec {
                    agent: "tester".to_owned(),
                    prompt: "Test {previous}".to_owned(),
                    cwd: Some(PathBuf::from("crates/vanora-core")),
                    isolation: None,
                    owns: Vec::new(),
                    context: crate::runtime::SubagentContext::Fresh,
                    model: None,
                    model_source: None,
                    schema: None,
                },
            ],
            parent_session_id: parent_session_id.map(str::to_owned),
            origin: None,
            report_due: false,
        }
    }

    fn store_path(directory: &Path) -> PathBuf {
        directory.join(".vanora/subagents/tasks.json")
    }

    fn read_store(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_launch_returns_while_store_is_locked_and_persists_result() {
        let directory = tempdir().unwrap();
        let path = store_path(directory.path());
        let manager = BackgroundSubagentManager::with_persistence(path.clone());
        let held = StoreFileLock::acquire(&path).unwrap();
        let launcher = manager.clone();
        let mut launch = tokio::task::spawn_blocking(move || {
            launcher.start(
                test_start(BackgroundSubagentKind::Single, None),
                move |_| async move {
                    Ok(BackgroundSubagentResult {
                        output: "done".to_owned(),
                        is_error: false,
                    })
                },
            )
        });
        // The deadline only lets the test release its lock if launch deadlocks.
        let receipt = tokio::time::timeout(Duration::from_secs(5), &mut launch).await;
        drop(held);
        let task_id = match receipt {
            Ok(result) => result.unwrap().unwrap(),
            Err(_) => {
                launch.await.unwrap().unwrap();
                panic!(
                    "background launch waited for the task store lock before returning a receipt"
                );
            }
        };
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
    async fn background_resume_reports_store_contention_and_can_be_retried() {
        let directory = tempdir().unwrap();
        let path = store_path(directory.path());
        let manager = BackgroundSubagentManager::with_persistence(path.clone());
        let run = manager
            .begin_run(test_start(BackgroundSubagentKind::Single, None), false)
            .unwrap()
            .run;
        let task_id = run.reference();
        run.settle(
            BackgroundSubagentStatus::Completed,
            Some("first result".to_owned()),
            None,
        );

        let job = |_, _| async {
            Ok(BackgroundSubagentResult {
                output: "resumed result".to_owned(),
                is_error: false,
            })
        };
        let held = StoreFileLock::acquire(&path).unwrap();
        // A child process that is just starting holds the same file until exec.
        #[cfg(unix)]
        let _inherited = held.0.try_clone().unwrap();
        let attempt_manager = manager.clone();
        let target = task_id.clone();
        let mut attempt = tokio::task::spawn_blocking(move || {
            attempt_manager.resume_owned(&target, true, false, None, job)
        });
        // Bound a regression so the test can release its lock and join the attempt.
        let result = tokio::time::timeout(Duration::from_secs(5), &mut attempt).await;
        drop(held);
        let error = match result {
            Ok(result) => result.unwrap().unwrap_err(),
            Err(_) => {
                let _ = attempt.await.unwrap();
                panic!("background resume waited for the task store lock");
            }
        };
        assert!(error.to_string().contains("store is busy"), "{error:#}");
        assert_eq!(
            manager.snapshot(&task_id).unwrap().output.as_deref(),
            Some("first result")
        );

        assert_eq!(
            manager
                .resume_owned(&task_id, true, false, None, job)
                .unwrap(),
            task_id
        );
        let snapshot = manager
            .wait(&task_id, &CancellationToken::new(), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.output.as_deref(), Some("resumed result"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn running_task_is_restored_as_interrupted_with_metadata() {
        let directory = tempdir().unwrap();
        let path = store_path(directory.path());
        let task_id = {
            let manager = BackgroundSubagentManager::with_persistence(path.clone());
            let registration = manager
                .begin_run(
                    test_start(BackgroundSubagentKind::Chain, Some("parent-session")),
                    true,
                )
                .unwrap();
            let task_id = registration.run.task_id().to_owned();
            assert_eq!(
                manager.snapshot(&task_id).unwrap().status,
                BackgroundSubagentStatus::Running
            );
            task_id
            // Simulate process stop without settling the running task.
        };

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
    }

    // A stop can be acknowledged before the executor has unwound. Reopen
    // from that point, including the last message written during cleanup.
    #[test]
    fn subagent_stop_survives_exit_before_settlement() {
        for child_only in [true, false] {
            let directory = tempdir().unwrap();
            let path = store_path(directory.path());
            let id = {
                let manager = BackgroundSubagentManager::with_persistence(path.clone());
                let job = manager
                    .begin_run(
                        test_start(BackgroundSubagentKind::Parallel, Some("parent")),
                        true,
                    )
                    .unwrap();
                let id = job.run.task_id().to_owned();
                let step = job.run.step(0);
                step.started();
                let target = if child_only {
                    format!("{id}/1")
                } else {
                    id.clone()
                };
                manager.cancel(&target).unwrap();
                step.record_message(&crate::runtime::model::Message::User("final input".into()));
                id
            };
            let restored = BackgroundSubagentManager::with_persistence(path);
            let run = restored.snapshot(&id).unwrap();
            assert_eq!(run.steps[0].status, SubagentStepStatus::Cancelled);
            if child_only {
                assert_eq!(run.steps[1].status, SubagentStepStatus::Interrupted);
            } else {
                assert_eq!(run.status, BackgroundSubagentStatus::Cancelled);
                assert_eq!(run.steps[1].status, SubagentStepStatus::Cancelled);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_tasks_of_another_active_session_or_pid_are_not_interrupted_or_pruned() {
        let directory = tempdir().unwrap();
        let path = store_path(directory.path());
        let manager = BackgroundSubagentManager::with_persistence(path.clone());
        let notify = Arc::new(Notify::new());
        let job_notify = Arc::clone(&notify);
        let (ready, started) = tokio::sync::oneshot::channel();
        let task_id = manager
            .start(
                test_start(BackgroundSubagentKind::Chain, Some("session-a")),
                move |context| async move {
                    let (_cancel, _inbox, run) = context.into_parts();
                    run.step(0).observe(&crate::runtime::AgentEvent::Warning {
                        message: "still working".to_owned(),
                    });
                    ready.send(()).unwrap();
                    job_notify.notified().await;
                    Ok(BackgroundSubagentResult {
                        output: "finished cleanly".to_owned(),
                        is_error: false,
                    })
                },
            )
            .unwrap();
        // The task is in the store once its job runs.
        started.await.unwrap();
        let history_path = path
            .parent()
            .unwrap()
            .join(format!("history/{task_id}.jsonl"));
        std::fs::create_dir_all(history_path.parent().unwrap()).unwrap();
        std::fs::write(&history_path, "{\"step\":0}\n").unwrap();

        // Also seed a running task owned by a live external PID and another
        // owned by a dead PID. The live owner runs this program, as an owner
        // does: Windows counts a PID as a live owner only while it runs the
        // same executable, which keeps a reused PID from passing for one.
        let helper = format!(
            "{}::owner_process_stand_in",
            module_path!()
                .split_once("::")
                .expect("module path names the crate")
                .1
        );
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", &helper])
            .env(OWNER_STAND_IN, "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let live_other_pid = child.id();
        let live_pid_history = path.parent().unwrap().join("history/other-live-pid.jsonl");
        std::fs::write(&live_pid_history, "{\"step\":0}\n").unwrap();
        {
            let mut store = read_store(&path);
            let tasks = store["tasks"].as_array_mut().unwrap();
            tasks.push(serde_json::json!({
                "taskId": "other-live-pid",
                "kind": "single",
                "status": "running",
                "tasks": [],
                "parentSessionId": "session-external",
                "ownerPid": live_other_pid,
                "startedAtMs": 100
            }));
            tasks.push(serde_json::json!({
                "taskId": "dead-other-pid",
                "kind": "single",
                "status": "running",
                "tasks": [],
                "parentSessionId": "session-dead",
                "ownerPid": u32::MAX,
                "startedAtMs": 50
            }));
            std::fs::write(&path, serde_json::to_vec_pretty(&store).unwrap()).unwrap();
        }

        // Opening another manager against the shared tasks.json must preserve
        // both live runs and their history files, while interrupting the dead PID's task.
        let sibling = BackgroundSubagentManager::with_persistence(path.clone());
        assert_eq!(sibling.active_count(), 0);
        assert_eq!(
            sibling.snapshot(&task_id).unwrap().status,
            BackgroundSubagentStatus::Running
        );
        assert_eq!(
            sibling.snapshot("other-live-pid").unwrap().status,
            BackgroundSubagentStatus::Running
        );
        assert_eq!(
            sibling.snapshot("dead-other-pid").unwrap().status,
            BackgroundSubagentStatus::Interrupted
        );
        assert!(history_path.exists(), "sibling session history must remain");
        assert!(
            live_pid_history.exists(),
            "live external PID history must remain"
        );

        let store = read_store(&path);
        let records = store["tasks"].as_array().unwrap();
        let status_of = |id: &str| {
            records
                .iter()
                .find(|record| record["taskId"] == id)
                .and_then(|record| record["status"].as_str())
                .map(str::to_owned)
        };
        assert_eq!(status_of(&task_id).as_deref(), Some("running"));
        assert_eq!(status_of("other-live-pid").as_deref(), Some("running"));
        assert_eq!(status_of("dead-other-pid").as_deref(), Some("interrupted"));

        let _ = child.kill();
        let _ = child.wait();
        drop(child);
        // The other owner died while this session was open.
        sibling.reconcile_store();
        assert_eq!(
            sibling
                .runs()
                .iter()
                .find(|run| run.task_id == "other-live-pid")
                .map(|run| run.status),
            Some(BackgroundSubagentStatus::Interrupted)
        );
        assert_eq!(
            sibling.snapshot(&task_id).unwrap().status,
            BackgroundSubagentStatus::Running,
            "its owner is alive"
        );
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

    /// The other Vanora process of
    /// `live_tasks_of_another_active_session_or_pid_are_not_interrupted_or_pruned`:
    /// started by that test, it lives until its standard input closes. A run of
    /// the ignored tests passes it at once.
    #[test]
    #[ignore = "a process that test starts, not a test"]
    fn owner_process_stand_in() {
        if std::env::var_os(OWNER_STAND_IN).is_some() {
            let _ = std::io::Read::read(&mut std::io::stdin(), &mut [0]);
        }
    }

    const OWNER_STAND_IN: &str = "VANORA_TEST_OWNER_STAND_IN";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_result_is_restored() {
        let directory = tempdir().unwrap();
        let path = store_path(directory.path());
        let manager = BackgroundSubagentManager::with_persistence(path.clone());
        let mut start = test_start(BackgroundSubagentKind::Single, Some("parent-session"));
        start.report_due = true;
        let task_id = manager
            .start(start, |_| async {
                Ok(BackgroundSubagentResult {
                    output: "persisted result".to_owned(),
                    is_error: false,
                })
            })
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

        let restored = BackgroundSubagentManager::with_persistence(path.clone());
        let snapshot = restored.snapshot(&task_id).unwrap();
        assert_eq!(snapshot.status, BackgroundSubagentStatus::Completed);
        assert_eq!(snapshot.output.as_deref(), Some("persisted result"));
        assert_eq!(snapshot.error, None);

        // The session closed before it told the parent. That stays due until
        // the parent's conversation contains it, whichever process that is.
        assert!(restored.unreported_runs("another-session").is_empty());
        restored.acknowledge_reports("Something else happened.");
        assert_eq!(restored.unreported_runs("parent-session"), [snapshot]);
        restored.acknowledge_reports(&format!("Subagent {task_id} is completed."));
        assert!(restored.unreported_runs("parent-session").is_empty());
        let reopened = BackgroundSubagentManager::with_persistence(path);
        assert!(reopened.unreported_runs("parent-session").is_empty());
    }

    /// A session that closes must not leave its agents to be killed with the
    /// process, which would lose what they did last.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_a_session_waits_until_its_runs_are_saved() {
        let directory = tempdir().unwrap();
        let path = store_path(directory.path());
        let manager = BackgroundSubagentManager::with_persistence(path.clone());
        let ready = Arc::new(Notify::new());
        let job_ready = Arc::clone(&ready);
        let task_id = manager
            .start(
                test_start(BackgroundSubagentKind::Single, Some("parent-session")),
                move |context| async move {
                    let (cancellation, _inbox, _run) = context.into_parts();
                    job_ready.notify_one();
                    cancellation.cancelled().await;
                    Ok(BackgroundSubagentResult {
                        output: "saved while closing".to_owned(),
                        is_error: false,
                    })
                },
            )
            .unwrap();
        ready.notified().await;

        manager.shut_down().await;

        assert_eq!(manager.active_count(), 0);
        let restored = BackgroundSubagentManager::with_persistence(path);
        let snapshot = restored.snapshot(&task_id).unwrap();
        assert_eq!(
            snapshot.status,
            BackgroundSubagentStatus::Interrupted,
            "nobody stopped the run itself, so a reopened session resumes it"
        );
        assert_eq!(snapshot.output.as_deref(), Some("saved while closing"));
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
        let mut start = test_start(BackgroundSubagentKind::Single, None);
        start.tasks.truncate(1);
        let task_id = manager
            .start(start, move |context| async move {
                let (cancellation, inbox, _run) = context.into_parts();
                let _ = inbox_tx.send(inbox.clone());
                job_ready.notify_one();
                job_release.notified().await;

                let steering = inbox
                    .take_inputs_for_turn(false, None, &cancellation, None, |_| None)
                    .await?
                    .into_iter()
                    .map(|input| input.text)
                    .collect::<Vec<_>>();
                let follow_up = inbox
                    .take_inputs_for_turn(true, None, &cancellation, None, |_| None)
                    .await?
                    .into_iter()
                    .map(|input| input.text)
                    .collect::<Vec<_>>();
                let _ = delivered_tx.send((steering, follow_up));
                Ok(BackgroundSubagentResult {
                    output: "delivered at boundaries".to_owned(),
                    is_error: false,
                })
            })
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
        // The agent's page already shows what the parent queued for it.
        let listed = manager.snapshot(&task_id).unwrap();
        assert!(listed.steps[0].history_revision > 0);
        let page = manager.history(&task_id, 0, None).unwrap();
        let prompts = page
            .entries
            .iter()
            .filter_map(|entry| match &entry.event {
                crate::runtime::SubagentHistoryEvent::Prompt { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(prompts, ["steer text", "follow-up text"]);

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
        for _ in 0..(MAX_ACTIVE_SUBAGENT_THREADS / 2) {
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
            "child agents beyond MAX_ACTIVE_SUBAGENT_THREADS ({MAX_ACTIVE_SUBAGENT_THREADS}) exceed the thread cap"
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

    #[test]
    fn dropping_unsettled_foreground_run_releases_active_threads() {
        let manager = BackgroundSubagentManager::new();
        let workflow = WorkflowSubagents::default();
        let turn = CancellationToken::new();

        {
            let mut registrations = Vec::new();
            for _ in 0..(MAX_ACTIVE_SUBAGENT_THREADS / 2) {
                registrations.push(
                    workflow
                        .register(|| {
                            manager.begin_foreground_run(
                                test_start(BackgroundSubagentKind::Parallel, None),
                                &turn,
                            )
                        })
                        .expect("run within thread cap"),
                );
            }
            assert_eq!(*lock(&manager.active_threads), MAX_ACTIVE_SUBAGENT_THREADS);
            assert!(
                manager
                    .begin_foreground_run(
                        test_start(BackgroundSubagentKind::Parallel, None),
                        &turn,
                    )
                    .is_err(),
                "cap must be full before drop"
            );
            // Drop all registrations without calling `settle()`, simulating a
            // cancelled/dropped foreground subagent future while the workflow
            // observer still holds child snapshots.
        }

        assert_eq!(
            *lock(&manager.active_threads),
            0,
            "RAII guard must release active_threads on drop"
        );
        assert!(
            manager
                .begin_foreground_run(test_start(BackgroundSubagentKind::Parallel, None), &turn)
                .is_ok(),
            "new foreground runs must succeed after dropped runs release slots"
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
                    let (cancellation, inbox, _run) = context.into_parts();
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
        let persistence =
            BackgroundSubagentPersistence::load(path.clone(), now_ms(), "writer".to_owned());
        for index in 0..MAX_BACKGROUND_SUBAGENT_TASKS {
            persistence.upsert(PersistedBackgroundSubagentTask {
                task_id: format!("old-{index:02}"),
                kind: BackgroundSubagentKind::Single,
                status: BackgroundSubagentStatus::Completed,
                tasks: Vec::new(),
                parent_session_id: None,
                owner_pid: None,
                owner_lease: None,
                started_at_ms: index as u64,
                ended_at_ms: Some(index as u64 + 1),
                result: Some(format!("result {index}")),
                error: None,
                report_due: false,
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
        let (ready, started) = tokio::sync::oneshot::channel();
        let task_id = manager
            .start(
                test_start(BackgroundSubagentKind::Single, None),
                move |_| async move {
                    ready.send(()).unwrap();
                    job_notify.notified().await;
                    Ok(BackgroundSubagentResult {
                        output: "new task".to_owned(),
                        is_error: false,
                    })
                },
            )
            .unwrap();

        started.await.unwrap();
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

#[cfg(test)]
mod progress_tests {
    use super::*;
    use crate::runtime::AgentEvent;
    use serde_json::json;

    fn start(parent: &str) -> BackgroundSubagentStart {
        BackgroundSubagentStart {
            kind: BackgroundSubagentKind::Parallel,
            tasks: ["reviewer", "tester"]
                .into_iter()
                .map(|agent| BackgroundSubagentTaskSpec {
                    agent: agent.to_owned(),
                    prompt: format!("{agent} the change"),
                    cwd: None,
                    isolation: None,
                    owns: Vec::new(),
                    context: crate::runtime::SubagentContext::Fresh,
                    model: None,
                    model_source: None,
                    schema: None,
                })
                .collect(),
            parent_session_id: Some(parent.to_owned()),
            origin: None,
            report_due: false,
        }
    }

    fn listed(manager: &BackgroundSubagentManager, task_id: &str) -> BackgroundSubagentSnapshot {
        manager
            .subscribe()
            .borrow()
            .iter()
            .find(|run| run.task_id == task_id)
            .cloned()
            .expect("the run is listed")
    }

    #[test]
    fn steps_report_their_progress_through_the_run_list() {
        let manager = BackgroundSubagentManager::new();
        let registration = manager.begin_run(start("session"), false).unwrap();
        let task_id = registration.run.task_id().to_owned();
        let initial = listed(&manager, &task_id);
        assert!(
            initial
                .steps
                .iter()
                .all(|step| step.status == SubagentStepStatus::Pending
                    && step.started_at_ms.is_none())
        );

        let step = registration.run.step(1);
        step.started();
        step.observe(&AgentEvent::TurnStart { turn: 1 });
        step.observe(&AgentEvent::ToolCallStart {
            id: "call".to_owned(),
            name: "bash".to_owned(),
            input: json!({"command": "cargo test -p vanora-core"}),
            arguments_error: None,
        });
        // Deltas are not progress; they would republish per token.
        step.observe(&AgentEvent::TextDelta {
            text: "partial".to_owned(),
        });
        step.observe(&AgentEvent::MessageEnd {
            message: json!({
                "role": "assistant",
                "content": [{"type": "text", "text": "\n  Tests pass.\nMore"}]
            }),
        });
        step.observe(&AgentEvent::ToolCallEnd {
            id: "call2".to_owned(),
            name: "read".to_owned(),
            content: "no such file\nsecond".to_owned(),
            is_error: true,
            details: None,
            duration_ms: None,
        });
        let running = listed(&manager, &task_id);
        let tester = &running.steps[1];
        assert_eq!(tester.status, SubagentStepStatus::Running);
        assert!(tester.started_at_ms.is_some());
        assert_eq!((tester.turns, tester.tool_calls), (1, 1));
        assert_eq!(tester.activity.as_deref(), Some("waiting for model"));
        assert_eq!(
            tester.log,
            [
                "▸ bash cargo test -p vanora-core",
                "“Tests pass.”",
                "✗ read: no such file"
            ]
        );
        assert_eq!(running.steps[0].status, SubagentStepStatus::Pending);

        step.finished(&Ok("All green".to_owned()), false);
        registration
            .run
            .step(0)
            .finished(&Err("boom".to_owned()), false);
        let finished = listed(&manager, &task_id);
        assert_eq!(finished.steps[1].status, SubagentStepStatus::Completed);
        assert_eq!(finished.steps[1].output.as_deref(), Some("All green"));
        assert_eq!(finished.steps[1].activity, None);
        assert_eq!(finished.steps[0].status, SubagentStepStatus::Failed);
        assert_eq!(finished.steps[0].error.as_deref(), Some("boom"));

        // Settling keeps each step's own outcome and publishes the run's.
        registration.run.settle(
            BackgroundSubagentStatus::Failed,
            Some("combined".to_owned()),
            None,
        );
        let settled = listed(&manager, &task_id);
        assert_eq!(settled.status, BackgroundSubagentStatus::Failed);
        assert_eq!(settled.steps[1].status, SubagentStepStatus::Completed);
        assert_eq!(settled.steps[0].status, SubagentStepStatus::Failed);
    }

    #[test]
    fn each_agent_keeps_a_history_the_control_handle_reads() {
        let manager = BackgroundSubagentManager::new();
        let control = SubagentControl::new(
            manager.clone(),
            std::sync::Arc::new(|| "session".to_owned()),
        );
        let registration = manager.begin_run(start("session"), false).unwrap();
        let task_id = registration.run.task_id().to_owned();
        let step = registration.run.step(1);
        step.started();
        step.observe(&AgentEvent::MessageEnd {
            message: json!({"role": "user", "content": "tester the change"}),
        });
        step.observe(&AgentEvent::TurnStart { turn: 1 });
        step.observe(&AgentEvent::ToolCallStart {
            id: "call".to_owned(),
            name: "bash".to_owned(),
            input: json!({"command": "cargo test"}),
            arguments_error: None,
        });
        let revision = listed(&manager, &task_id).steps[1].history_revision;
        assert!(revision > 0, "the run list says the history moved");
        assert_eq!(listed(&manager, &task_id).steps[0].history_revision, 0);

        let page = control.history(&task_id, 1, None).unwrap();
        assert_eq!(page.revision, revision);
        assert_eq!(page.entries.len(), 3);
        assert!(matches!(
            &page.entries[0].event,
            crate::runtime::SubagentHistoryEvent::Prompt { text } if text == "tester the change"
        ));

        step.observe(&AgentEvent::ToolCallEnd {
            id: "call".to_owned(),
            name: "bash".to_owned(),
            content: "ok".to_owned(),
            is_error: false,
            details: None,
            duration_ms: Some(5),
        });
        let next = control.history(&task_id, 1, Some(page.revision)).unwrap();
        assert_eq!(next.entries.len(), 1, "only the call that ended");
        assert_eq!(
            listed(&manager, &task_id).steps[1].history_revision,
            next.revision
        );

        // Streamed reasoning reaches the history and the run list while the response is open.
        step.observe(&AgentEvent::AssistantStream {
            event: crate::runtime::AssistantStreamEvent::Start,
        });
        step.observe(&AgentEvent::AssistantStream {
            event: crate::runtime::AssistantStreamEvent::ThinkingDelta {
                content_index: 0,
                delta: "reading the tests".to_owned(),
            },
        });
        let streamed = control.history(&task_id, 1, Some(next.revision)).unwrap();
        assert!(streamed.revision > next.revision);
        assert_eq!(
            listed(&manager, &task_id).steps[1].history_revision,
            streamed.revision
        );
        assert!(streamed.entries.iter().any(|entry| matches!(
            &entry.event,
            crate::runtime::SubagentHistoryEvent::Thinking { text, .. } if text == "reading the tests"
        )));

        assert!(
            control.history(&task_id, 2, None).is_err(),
            "no third agent"
        );
        let other = manager.begin_run(start("other"), false).unwrap();
        assert!(control.history(other.run.task_id(), 0, None).is_err());
    }

    #[test]
    fn a_persisted_runs_history_outlives_the_process() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".vanora/subagents/tasks.json");
        let task_id = {
            let manager = BackgroundSubagentManager::with_persistence(path.clone());
            let registration = manager.begin_run(start("session"), true).unwrap();
            let step = registration.run.step(0);
            step.started();
            step.observe(&AgentEvent::MessageEnd {
                message: json!({"role": "user", "content": "reviewer the change"}),
            });
            step.observe(&AgentEvent::ToolCallStart {
                id: "call".to_owned(),
                name: "bash".to_owned(),
                input: json!({"command": "make"}),
                arguments_error: None,
            });
            step.observe(&AgentEvent::ToolCallOutput {
                id: "call".to_owned(),
                delta: "building".to_owned(),
                truncated: false,
            });
            registration.run.task_id().to_owned()
            // The process stops here, the command still running.
        };
        let stray = path.parent().unwrap().join("history/subagent-gone.jsonl");
        std::fs::write(&stray, "").unwrap();

        let manager = BackgroundSubagentManager::with_persistence(path.clone());
        assert!(!stray.exists(), "a history without a record is let go");
        let control = SubagentControl::new(manager, std::sync::Arc::new(|| "session".to_owned()));
        assert_eq!(
            control.snapshot(&task_id).unwrap().status,
            BackgroundSubagentStatus::Interrupted
        );
        let page = control.history(&task_id, 0, None).unwrap();
        assert_eq!(page.entries.len(), 3, "{:#?}", page.entries);
        assert!(matches!(
            &page.entries[0].event,
            crate::runtime::SubagentHistoryEvent::Prompt { text } if text == "reviewer the change"
        ));
        let crate::runtime::SubagentHistoryEvent::Tool(call) = &page.entries[1].event else {
            panic!("the command is kept: {:#?}", page.entries);
        };
        assert_eq!(call.status, crate::runtime::SubagentToolStatus::Failed);
        assert!(call.output.as_deref().unwrap().contains("interrupted"));
        assert!(matches!(
            &page.entries[2].event,
            crate::runtime::SubagentHistoryEvent::Notice { message, .. } if message.contains("stopped")
        ));
        // The restored history stays with the run, so a later read continues from it.
        assert!(
            control
                .history(&task_id, 0, Some(page.revision))
                .unwrap()
                .entries
                .is_empty()
        );
        assert!(
            control
                .history(&task_id, 1, None)
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[test]
    fn a_settled_runs_journal_is_rewritten_from_its_history() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tasks.json");
        let manager = BackgroundSubagentManager::with_persistence(path.clone());
        let registration = manager.begin_run(start("session"), true).unwrap();
        let step = registration.run.step(1);
        for index in 0..3 {
            step.observe(&AgentEvent::Warning {
                message: format!("note {index}"),
            });
        }
        registration
            .run
            .settle(BackgroundSubagentStatus::Completed, None, None);
        let journal = path
            .parent()
            .unwrap()
            .join(format!("history/{}.jsonl", registration.run.task_id()));
        let lines = std::fs::read_to_string(journal).unwrap();
        assert_eq!(lines.lines().count(), 3);
        assert!(lines.lines().all(|line| line.contains("\"step\":1")));
    }

    #[test]
    fn a_step_that_never_started_is_skipped_when_the_run_ends() {
        let manager = BackgroundSubagentManager::new();
        let registration = manager.begin_run(start("session"), false).unwrap();
        registration.run.step(0).started();
        registration
            .run
            .step(0)
            .finished(&Err("setup failed".to_owned()), false);
        registration
            .run
            .settle(BackgroundSubagentStatus::Failed, None, None);
        let settled = listed(&manager, registration.run.task_id());
        assert_eq!(settled.steps[1].status, SubagentStepStatus::Skipped);
    }

    #[test]
    fn only_the_sessions_own_handle_cancels_runs_when_dropped() {
        let manager = BackgroundSubagentManager::new();
        let registration = manager.begin_run(start("session"), false).unwrap();
        drop(manager.clone());
        assert!(!registration.cancellation.is_cancelled());
        assert_eq!(manager.active_count(), 1);
        drop(manager);
        assert!(registration.cancellation.is_cancelled());
    }

    #[test]
    fn the_control_handle_sees_and_stops_only_its_sessions_runs() {
        let manager = BackgroundSubagentManager::new();
        let session = std::sync::Arc::new(Mutex::new("session-a".to_owned()));
        let control = SubagentControl::new(manager.clone(), {
            let session = session.clone();
            std::sync::Arc::new(move || lock(&session).clone())
        });
        let own = manager.begin_run(start("session-a"), false).unwrap();
        let other = manager.begin_run(start("session-b"), false).unwrap();
        let runs = control.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].task_id, own.run.task_id());
        assert!(control.stop(other.run.task_id()).is_err());
        assert!(!other.cancellation.is_cancelled());

        let mut watch = control.subscribe();
        watch.borrow_and_update();
        let stopping = control.stop(own.run.task_id()).unwrap();
        assert_eq!(stopping.status, BackgroundSubagentStatus::Cancelling);
        assert!(own.cancellation.is_cancelled());
        // The list publishes the stop at once, not only when the run settles.
        assert!(watch.has_changed().unwrap());
        assert_eq!(
            control.runs()[0].status,
            BackgroundSubagentStatus::Cancelling
        );
        assert_eq!(
            control
                .message(own.run.task_id(), "more", PromptBehavior::Steer)
                .unwrap(),
            BackgroundSubagentMessageOutcome::NotRunning(BackgroundSubagentStatus::Cancelling)
        );

        // A switch to another session shows that session's runs instead.
        *lock(&session) = "session-b".to_owned();
        assert_eq!(control.runs()[0].task_id, other.run.task_id());
    }

    #[tokio::test]
    async fn a_foreground_run_stops_with_its_turn_but_not_the_other_way() {
        let manager = BackgroundSubagentManager::new();
        let turn = CancellationToken::new();
        let first = manager.begin_foreground_run(start("s"), &turn).unwrap();
        first.cancellation.cancel();
        tokio::task::yield_now().await;
        assert!(!turn.is_cancelled());

        let second = manager.begin_foreground_run(start("s"), &turn).unwrap();
        turn.cancel();
        tokio::time::timeout(Duration::from_secs(5), second.cancellation.cancelled())
            .await
            .expect("the run follows its turn's cancellation");
    }

    #[tokio::test]
    async fn the_indexed_executor_passes_each_tasks_step_index() {
        let task = |agent: &str| SubagentTask {
            agent: agent.to_owned(),
            task: format!("{agent} task"),
            cwd: None,
            isolation: crate::runtime::subagent_request::SubagentExecutionMode::Direct,
            owns: Vec::new(),
            context: crate::runtime::SubagentContext::Fresh,
            schema: None,
            model: None,
        };
        let parallel =
            SubagentInvocation::Parallel(["a", "b", "c", "d", "e", "f"].map(task).to_vec());
        let results =
            execute_selected_subagent_invocation(&parallel, None, |index, task| async move {
                Ok::<_, anyhow::Error>(format!("{index}:{}", task.agent))
            })
            .await
            .unwrap();
        assert_eq!(
            results
                .into_iter()
                .map(|result| result.result.unwrap())
                .collect::<Vec<_>>(),
            ["0:a", "1:b", "2:c", "3:d", "4:e", "5:f"]
        );
        let chain = SubagentInvocation::Chain(["x", "y"].map(task).to_vec());
        let results =
            execute_selected_subagent_invocation(&chain, None, |index, task| async move {
                Ok::<_, anyhow::Error>(format!("{index}:{}", task.agent))
            })
            .await
            .unwrap();
        assert_eq!(results[1].result.as_deref(), Ok("1:y"));
    }

    #[test]
    fn snapshot_and_checkpoint_fallback_preserve_step_owns() {
        let invocation = SubagentInvocation::Single(SubagentTask {
            agent: "worker".to_owned(),
            task: "update core".to_owned(),
            cwd: None,
            isolation: crate::runtime::subagent_request::SubagentExecutionMode::Direct,
            owns: vec!["crates/vanora-core/src/team.rs".to_owned()],
            context: crate::runtime::SubagentContext::Fresh,
            schema: None,
            model: None,
        });
        let start = BackgroundSubagentStart::from_invocation(&invocation, None);
        let persisted =
            PersistedBackgroundSubagentTask::from_start("task-owns".to_owned(), start, 1);
        let snapshot = persisted.snapshot(None);
        assert_eq!(
            snapshot.steps[0].owns,
            vec!["crates/vanora-core/src/team.rs".to_owned()]
        );

        let restored = SubagentRunCheckpoint::from_snapshot(&snapshot);
        assert_eq!(
            restored.tasks[0].owns,
            vec!["crates/vanora-core/src/team.rs".to_owned()]
        );
        match restored.invocation() {
            SubagentInvocation::Single(task) => {
                assert_eq!(task.owns, vec!["crates/vanora-core/src/team.rs".to_owned()]);
            }
            other => panic!("expected single invocation, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_subagent_tasks_unload_checkpoints_live_and_at_startup_while_history_reads_from_disk()
     {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".vanora/subagents/tasks.json");
        let manager = BackgroundSubagentManager::with_persistence(path.clone());
        let run = manager
            .begin_run(
                BackgroundSubagentStart {
                    kind: BackgroundSubagentKind::Single,
                    tasks: vec![BackgroundSubagentTaskSpec {
                        agent: "reviewer".to_owned(),
                        prompt: "Audit the subsystem".to_owned(),
                        cwd: None,
                        isolation: None,
                        owns: Vec::new(),
                        context: crate::runtime::SubagentContext::Fresh,
                        model: None,
                        model_source: None,
                        schema: None,
                    }],
                    parent_session_id: None,
                    origin: None,
                    report_due: false,
                },
                false,
            )
            .unwrap()
            .run;
        let task_id = run.task_id().to_owned();
        let step = run.step(0);
        step.started();
        step.record_message(&crate::runtime::model::Message::User(
            "audit the subsystem".into(),
        ));
        step.observe(&crate::runtime::AgentEvent::MessageEnd {
            message: serde_json::json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": "All checks look good." }]
            }),
        });
        step.finished(&Ok("All checks look good.".into()), false);
        run.settle(
            BackgroundSubagentStatus::Completed,
            Some("All checks look good.".into()),
            None,
        );

        // Live settlement unloads heavy in-memory checkpoint/histories/journal when persisted.
        {
            let tasks = lock(&manager.tasks);
            let task = tasks.get(&task_id).expect("settled task present");
            assert!(
                task.checkpoint.is_none(),
                "terminal task should drop in-memory checkpoint"
            );
            assert!(
                task.histories.is_none(),
                "terminal task should drop in-memory histories"
            );
            assert!(
                task.journal.is_none(),
                "terminal task should drop in-memory journal"
            );
        }

        // History and recovery checkpoints still read cleanly from disk without pinning RAM.
        assert!(
            manager.recovery_checkpoint(&task_id).is_some(),
            "persisted subagent recovery checkpoint should load on demand after unload"
        );
        let page = manager.history(&task_id, 0, None).unwrap();
        assert!(
            !page.entries.is_empty(),
            "persisted subagent history should be readable after unload"
        );
        {
            let tasks = lock(&manager.tasks);
            let task = tasks.get(&task_id).unwrap();
            assert!(
                task.checkpoint.is_none(),
                "reading terminal recovery checkpoint must not pin checkpoint back in memory"
            );
            assert!(
                task.histories.is_none(),
                "reading terminal history must not pin histories back in memory"
            );
        }

        // Startup reload of a persisted terminal task also avoids pinning checkpoint/histories.
        let reopened = BackgroundSubagentManager::with_persistence(path);
        {
            let tasks = lock(&reopened.tasks);
            let task = tasks.get(&task_id).expect("reloaded task present");
            assert_eq!(
                task.state.borrow().status,
                BackgroundSubagentStatus::Completed
            );
            assert!(task.checkpoint.is_none());
            assert!(task.histories.is_none());
            assert!(task.journal.is_none());
        }
        let reopened_page = reopened.history(&task_id, 0, None).unwrap();
        assert_eq!(reopened_page.entries.len(), page.entries.len());
    }
}
