//! In-process orchestration for single, parallel, and chained subagent work.
//!
//! Execution is supplied by the caller. This module does not create processes,
//! files, or directories, so a caller can run subagents through its own runtime
//! and pass each task's requested working directory through unchanged.

use std::fmt::Display;
use std::future::Future;
use std::task::Poll;

use anyhow::{Result, bail};

use crate::subagent_request::{SubagentInvocation, SubagentTask};

/// Maximum number of tasks accepted for parallel or chained execution.
pub const MAX_SUBAGENT_TASKS: usize = 8;

/// Maximum number of concurrently polled parallel tasks.
pub const MAX_PARALLEL_SUBAGENTS: usize = 4;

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
