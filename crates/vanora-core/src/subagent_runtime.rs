//! In-process orchestration for synchronous and background subagent work.
//!
//! Execution is supplied by the caller. The background registry retains
//! process-local state and uses the active Tokio runtime; it does not create
//! processes, files, or directories.

use std::{
    collections::BTreeMap,
    fmt::Display,
    future::{Future, pending},
    panic::AssertUnwindSafe,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    task::Poll,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use futures_util::FutureExt;
use tokio::{
    runtime::Handle,
    sync::watch,
    time::{Instant, sleep_until},
};

use crate::{
    CancellationToken,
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

static NEXT_BACKGROUND_SUBAGENT_MANAGER_ID: AtomicU64 = AtomicU64::new(1);

/// Current state of one background subagent invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackgroundSubagentStatus {
    Running,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
}

impl BackgroundSubagentStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Cancelling => "cancelling",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Queryable snapshot retained for a background invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackgroundSubagentSnapshot {
    pub task_id: String,
    pub status: BackgroundSubagentStatus,
    pub output: Option<String>,
    pub error: Option<String>,
}

/// Final output from a background invocation. Per-agent failures are retained
/// as output while setting `is_error`, matching the synchronous tool result.
pub(crate) struct BackgroundSubagentResult {
    pub output: String,
    pub is_error: bool,
}

struct BackgroundSubagentTask {
    cancellation: CancellationToken,
    state: watch::Sender<BackgroundSubagentSnapshot>,
}

/// Session-local task registry. Spawned tasks own only their cancellation and
/// state handles, so dropping the session can request cancellation for every
/// outstanding job.
#[derive(Clone)]
pub(crate) struct BackgroundSubagentManager {
    tasks: std::sync::Arc<Mutex<BTreeMap<String, BackgroundSubagentTask>>>,
    namespace: std::sync::Arc<str>,
    next_id: std::sync::Arc<AtomicU64>,
    handle: Option<Handle>,
}

impl BackgroundSubagentManager {
    pub(crate) fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let manager_id = NEXT_BACKGROUND_SUBAGENT_MANAGER_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            tasks: std::sync::Arc::new(Mutex::new(BTreeMap::new())),
            namespace: std::sync::Arc::from(format!(
                "{:x}-{now:x}-{manager_id:x}",
                std::process::id()
            )),
            next_id: std::sync::Arc::new(AtomicU64::new(1)),
            handle: Handle::try_current().ok(),
        }
    }

    /// Start a background job on the active Tokio runtime and retain its result.
    ///
    /// The job future is polled on a Tokio blocking worker. This lets a
    /// background subagent use local callback state without imposing `Send` on
    /// the whole agent/provider future; the task entry point itself still must
    /// be safe to transfer to that worker.
    pub(crate) fn start<F, Fut>(&self, job: F) -> Result<String>
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<BackgroundSubagentResult>> + 'static,
    {
        let runtime = self
            .handle
            .clone()
            .or_else(|| Handle::try_current().ok())
            .context("background subagents require an active Tokio runtime")?;
        let number = self.next_id.fetch_add(1, Ordering::Relaxed);
        let task_id = format!("subagent-{}-{number:08}", self.namespace);
        let cancellation = CancellationToken::new();
        let initial = BackgroundSubagentSnapshot {
            task_id: task_id.clone(),
            status: BackgroundSubagentStatus::Running,
            output: None,
            error: None,
        };
        let (state, _) = watch::channel(initial);

        {
            let mut tasks = lock(&self.tasks);
            let active = tasks
                .values()
                .filter(|task| !task.state.borrow().status.is_terminal())
                .count();
            if active >= MAX_ACTIVE_BACKGROUND_SUBAGENT_TASKS {
                bail!(
                    "this session already has {MAX_ACTIVE_BACKGROUND_SUBAGENT_TASKS} active background subagent tasks"
                );
            }
            if tasks.len() >= MAX_BACKGROUND_SUBAGENT_TASKS {
                let removable = tasks
                    .iter()
                    .find(|(_, task)| task.state.borrow().status.is_terminal())
                    .map(|(id, _)| id.clone());
                if let Some(id) = removable {
                    tasks.remove(&id);
                } else {
                    bail!(
                        "this session already retains {MAX_BACKGROUND_SUBAGENT_TASKS} active background subagent tasks"
                    );
                }
            }
            tasks.insert(
                task_id.clone(),
                BackgroundSubagentTask {
                    cancellation: cancellation.clone(),
                    state: state.clone(),
                },
            );
        }

        let task_state = state;
        let task_cancel = cancellation.clone();
        let task_id_for_task = task_id.clone();
        let task_runtime = runtime.clone();
        drop(runtime.spawn_blocking(move || {
            let execution =
                task_runtime.block_on(AssertUnwindSafe(job(task_cancel.clone())).catch_unwind());
            let snapshot = match execution {
                Ok(Ok(result)) if task_cancel.is_cancelled() => BackgroundSubagentSnapshot {
                    task_id: task_id_for_task,
                    status: BackgroundSubagentStatus::Cancelled,
                    output: Some(result.output),
                    error: None,
                },
                Ok(Ok(result)) if result.is_error => BackgroundSubagentSnapshot {
                    task_id: task_id_for_task,
                    status: BackgroundSubagentStatus::Failed,
                    output: Some(result.output),
                    error: Some("one or more subagent tasks failed".to_owned()),
                },
                Ok(Ok(result)) => BackgroundSubagentSnapshot {
                    task_id: task_id_for_task,
                    status: BackgroundSubagentStatus::Completed,
                    output: Some(result.output),
                    error: None,
                },
                Ok(Err(error)) if task_cancel.is_cancelled() => BackgroundSubagentSnapshot {
                    task_id: task_id_for_task,
                    status: BackgroundSubagentStatus::Cancelled,
                    output: None,
                    error: Some(format!("{error:#}")),
                },
                Ok(Err(error)) => BackgroundSubagentSnapshot {
                    task_id: task_id_for_task,
                    status: BackgroundSubagentStatus::Failed,
                    output: None,
                    error: Some(format!("{error:#}")),
                },
                Err(_) if task_cancel.is_cancelled() => BackgroundSubagentSnapshot {
                    task_id: task_id_for_task,
                    status: BackgroundSubagentStatus::Cancelled,
                    output: None,
                    error: Some("background subagent task was cancelled".to_owned()),
                },
                Err(_) => BackgroundSubagentSnapshot {
                    task_id: task_id_for_task,
                    status: BackgroundSubagentStatus::Failed,
                    output: None,
                    error: Some("background subagent task panicked".to_owned()),
                },
            };
            task_state.send_replace(snapshot);
        }));

        Ok(task_id)
    }

    pub(crate) fn snapshot(&self, task_id: &str) -> Result<BackgroundSubagentSnapshot> {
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
        Ok(task.state.borrow().clone())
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
        for task in tasks.values() {
            task.cancellation.cancel();
            task.state.send_if_modified(|snapshot| {
                if snapshot.status.is_terminal() {
                    false
                } else {
                    snapshot.status = BackgroundSubagentStatus::Cancelling;
                    true
                }
            });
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
