//! Native Rust submission execution tasks.
//!
//! Generation results and tool results are memoized before their transcript
//! entries and task transitions commit. A restart therefore reuses committed
//! results. A crash after an external request or tool effect but before its
//! memo commits can repeat that operation; Durable does not promise
//! exactly-once model billing or external side effects. Tool executors receive
//! a stable idempotency key and declare their replay policy so integrations
//! can make that boundary explicit.

use std::{future::Future, pin::Pin, sync::Arc};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use tokio::sync::watch;

use crate::runtime::storage::durable::{
    ConversationId, DurableTaskId, EntryDraft, EntryHead, EntryRecord, JoinPolicy, SubmissionId,
    SubmissionSettlement, TaskAborting, TaskDefinition, TaskFuture, TaskOptions, TaskOutcome,
    TaskOutcomeError, TaskRecord, TaskRuntime, TaskState,
};

/// Persisted task kind for conversation generation.
pub const GENERATION_TASK_KIND: &str = "vanora.generation";
/// Persisted task kind for one generation-produced tool call.
pub const TOOL_TASK_KIND: &str = "vanora.tool";

/// One normalized result from a generation pass.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GenerationStep {
    /// Finish the submission with one assistant transcript entry.
    Answer { entry: EntryDraft, result: Value },
    /// Record an assistant tool-call entry, run each tool as a child task, then
    /// invoke generation again with their transcript entries and outcomes.
    ToolCalls {
        entry: EntryDraft,
        calls: Vec<DurableToolCall>,
    },
    /// The backend stopped because the Harness aborted this invocation. The
    /// task settles as aborted instead of faulted, and the submission is left
    /// unanswered with the abort reason.
    Aborted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// One call emitted by a generation pass.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
    /// Provider-supplied arguments failed to parse. The call is recorded but
    /// must not be executed, matching the ordinary agent loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_error: Option<String>,
}

/// Inputs supplied to one model/generation pass.
#[derive(Clone, Debug)]
pub struct GenerationRequest {
    pub task_id: DurableTaskId,
    pub submission_id: SubmissionId,
    pub submission: crate::runtime::storage::durable::SubmissionRecord,
    pub transcript: Vec<EntryRecord>,
    pub step: u32,
    pub prior_tool_outcomes: Vec<TaskOutcome>,
    /// Stable across restart replay of this generation step.
    pub replay_key: String,
    /// Set when the Harness aborts this invocation, including after a restart.
    pub cancellation: watch::Receiver<bool>,
}

/// Future returned by a generation backend.
pub type GenerationFuture<'a> = Pin<Box<dyn Future<Output = Result<GenerationStep>> + Send + 'a>>;

/// Adapter seam for a provider-backed or otherwise native Rust generator.
///
/// The executor should treat `replay_key` as a provider idempotency key when
/// the upstream API supports one. Durable stores the returned step before
/// committing transcript/task changes, but cannot close the crash window
/// between an upstream response and that memo write.
pub trait GenerationEngine: Send + Sync + 'static {
    fn generate<'a>(&'a self, request: GenerationRequest) -> GenerationFuture<'a>;

    /// Drop what the engine keeps for a conversation between two steps, because
    /// the generation was aborted and the next step does not come.
    fn release<'a>(
        &'a self,
        _conversation_id: ConversationId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }
}

/// Replay contract declared by a tool executor.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolReplayPolicy {
    /// The operation has no externally visible side effect and may be repeated.
    ReplaySafe,
    /// The executor uses the supplied stable key to deduplicate the effect.
    Idempotent,
    /// Re-execution may repeat the side effect after a crash.
    AtLeastOnce,
}

/// Result returned by a durable tool adapter.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableToolResult {
    pub output: Value,
    pub is_error: bool,
    /// Model-facing transcript values committed with the tool result entry.
    /// An adapter that reuses Vanora's provider messages stores the exact
    /// message here so a later generation step replays it unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model: Vec<Value>,
}

/// Future returned by a Durable tool adapter.
pub type DurableToolFuture<'a> =
    Pin<Box<dyn Future<Output = Result<DurableToolResult>> + Send + 'a>>;

/// Identity and cancellation scope of one persisted tool task invocation.
#[derive(Clone, Debug)]
pub struct DurableToolContext {
    pub task_id: DurableTaskId,
    pub conversation_id: ConversationId,
    /// Stable for this persisted tool task. Idempotent executors must use it at
    /// the external side-effect boundary.
    pub replay_key: String,
    pub cancellation: watch::Receiver<bool>,
}

/// Adapter seam for a native Rust tool runner.
pub trait DurableToolExecutor: Send + Sync + 'static {
    fn replay_policy(&self, tool_name: &str) -> ToolReplayPolicy;

    fn execute<'a>(
        &'a self,
        call: DurableToolCall,
        context: DurableToolContext,
    ) -> DurableToolFuture<'a>;
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct GenerationMemo {
    step: GenerationStep,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ToolMemo {
    result: DurableToolResult,
    replay_policy: ToolReplayPolicy,
}

/// Built-in task definition that drives one Durable submission through
/// generation and any tool-call child tasks.
pub struct GenerationTask {
    engine: Arc<dyn GenerationEngine>,
}

impl GenerationTask {
    pub fn new(engine: Arc<dyn GenerationEngine>) -> Self {
        Self { engine }
    }
}

impl TaskDefinition for GenerationTask {
    fn kind(&self) -> &'static str {
        GENERATION_TASK_KIND
    }

    fn version(&self) -> u32 {
        1
    }

    fn initial_checkpoint(&self, _input: &Value) -> Result<Value> {
        Ok(json!({ "step": 0, "toolTaskIds": [] }))
    }

    fn run<'a>(&'a self, task: &'a TaskRecord, runtime: &'a TaskRuntime) -> TaskFuture<'a> {
        Box::pin(async move {
            let submission_id = submission_id_from_task(task)?;
            let submission = runtime
                .submission(submission_id)?
                .with_context(|| format!("generation submission {submission_id} disappeared"))?;
            if submission.task_id != Some(task.id) {
                bail!(
                    "generation task {} is not linked to submission {submission_id}",
                    task.id
                );
            }
            if submission.status != crate::runtime::storage::durable::SubmissionStatus::Placed {
                match submission.status {
                    crate::runtime::storage::durable::SubmissionStatus::Done => {
                        return Ok(completed_outcome(json!({
                            "submissionId": submission_id,
                            "answerEntryId": submission.answer,
                        })));
                    }
                    crate::runtime::storage::durable::SubmissionStatus::Unanswered => {
                        return Ok(failed_outcome(
                            "submission was already marked unanswered".to_owned(),
                        ));
                    }
                    _ => bail!("generation submission {submission_id} is not placed"),
                }
            }

            let checkpoint = task
                .state
                .checkpoint()
                .context("running GenerationTask has no checkpoint")?;
            let step = checkpoint
                .get("step")
                .and_then(Value::as_u64)
                .and_then(|step| u32::try_from(step).ok())
                .context("GenerationTask checkpoint has an invalid step")?;
            let tool_task_ids = checkpoint
                .get("toolTaskIds")
                .cloned()
                .map(serde_json::from_value::<Vec<DurableTaskId>>)
                .transpose()?
                .unwrap_or_default();
            let prior_tool_outcomes = if tool_task_ids.is_empty() {
                Vec::new()
            } else {
                runtime.outcomes(&tool_task_ids).await?
            };
            let memo_name = format!("generation.step.{step}");
            let generated = if let Some(memo) = runtime.memo(&memo_name).await? {
                serde_json::from_value::<GenerationMemo>(memo)?.step
            } else {
                let request = GenerationRequest {
                    task_id: task.id,
                    submission_id,
                    submission: submission.clone(),
                    transcript: runtime.entries().await?,
                    step,
                    prior_tool_outcomes,
                    replay_key: format!("vanora-generation-{}-{step}", task.id),
                    cancellation: runtime.cancellation(),
                };
                let generated = match self.engine.generate(request).await {
                    Ok(GenerationStep::Aborted { reason }) => {
                        // Do not attempt to memoize an aborted generation pass:
                        // the store rejects memo writes while abort_requested is
                        // set, which would otherwise fault the task.
                        return Ok(TaskState::Terminal {
                            outcome: TaskOutcome::Aborted {
                                reason: Some(
                                    reason.unwrap_or_else(|| "generation aborted".to_owned()),
                                ),
                                result: None,
                            },
                        });
                    }
                    Ok(generated) => {
                        if runtime.is_cancelled() {
                            self.engine.release(task.conversation_id).await;
                            return Ok(TaskState::Terminal {
                                outcome: TaskOutcome::Aborted {
                                    reason: Some("generation aborted".to_owned()),
                                    result: None,
                                },
                            });
                        }
                        generated
                    }
                    Err(error) => {
                        if runtime.is_cancelled()
                            || runtime.task().is_ok_and(|latest| latest.abort_requested)
                        {
                            return Ok(TaskState::Terminal {
                                outcome: TaskOutcome::Aborted {
                                    reason: Some("generation aborted".to_owned()),
                                    result: None,
                                },
                            });
                        }
                        let message = format!("generation failed: {error:#}");
                        runtime.settle_submission(
                            submission_id,
                            SubmissionSettlement::Unanswered {
                                reason: "generation_failed".to_owned(),
                                detail: Some(json!({ "message": message })),
                            },
                        )?;
                        return Ok(failed_outcome(message));
                    }
                };
                let memo = serde_json::to_value(GenerationMemo {
                    step: generated.clone(),
                })?;
                match runtime.memo_or_store(&memo_name, memo).await {
                    Ok(stored) => serde_json::from_value::<GenerationMemo>(stored)?.step,
                    Err(error) if is_task_aborting(&error) => {
                        self.engine.release(task.conversation_id).await;
                        return Ok(TaskState::Terminal {
                            outcome: TaskOutcome::Aborted {
                                reason: Some("generation aborted".to_owned()),
                                result: None,
                            },
                        });
                    }
                    Err(error) => return Err(error),
                }
            };

            match generated {
                GenerationStep::Aborted { reason } => Ok(TaskState::Terminal {
                    outcome: TaskOutcome::Aborted {
                        reason: Some(reason.unwrap_or_else(|| "generation aborted".to_owned())),
                        result: None,
                    },
                }),
                GenerationStep::Answer { entry, result } => {
                    let answer = runtime.append_entry(entry)?;
                    runtime.settle_submission(
                        submission_id,
                        SubmissionSettlement::Done { answer: answer.id },
                    )?;
                    Ok(completed_outcome(json!({
                        "submissionId": submission_id,
                        "answerEntryId": answer.id,
                        "result": result,
                    })))
                }
                GenerationStep::ToolCalls { entry, calls } => {
                    if calls.is_empty() {
                        bail!("GenerationTask returned an empty tool-call batch");
                    }
                    let mut unique_ids = std::collections::HashSet::new();
                    for call in &calls {
                        if call.id.trim().is_empty()
                            || call.name.trim().is_empty()
                            || !unique_ids.insert(call.id.clone())
                        {
                            bail!("GenerationTask returned an invalid or duplicate tool call");
                        }
                    }

                    let assistant_entry = runtime.append_entry(entry)?;
                    let mut child_ids = Vec::with_capacity(calls.len());
                    for call in calls {
                        let child = runtime.create_child(
                            TOOL_TASK_KIND,
                            json!({
                                "submissionId": submission_id,
                                "assistantEntryId": assistant_entry.id,
                                "call": call,
                            }),
                            TaskOptions::default(),
                        )?;
                        child_ids.push(child.id);
                    }
                    Ok(TaskState::Waiting {
                        checkpoint: json!({
                            "step": step.checked_add(1).context("generation step counter overflow")?,
                            "toolTaskIds": child_ids,
                        }),
                        on: child_ids,
                        policy: JoinPolicy::AllSettled,
                    })
                }
            }
        })
    }

    fn abort<'a>(&'a self, task: &'a TaskRecord, runtime: &'a TaskRuntime) -> TaskFuture<'a> {
        Box::pin(async move {
            if let Ok(submission_id) = submission_id_from_task(task) {
                runtime.settle_submission(
                    submission_id,
                    SubmissionSettlement::Unanswered {
                        reason: task
                            .abort_reason
                            .clone()
                            .unwrap_or_else(|| "aborted".to_owned()),
                        detail: None,
                    },
                )?;
            }
            self.engine.release(task.conversation_id).await;
            Ok(TaskState::Terminal {
                outcome: TaskOutcome::Aborted {
                    reason: task.abort_reason.clone(),
                    result: None,
                },
            })
        })
    }
}

/// Built-in task definition that executes one generation-produced tool call.
pub struct ToolTask {
    executor: Arc<dyn DurableToolExecutor>,
}

impl ToolTask {
    pub fn new(executor: Arc<dyn DurableToolExecutor>) -> Self {
        Self { executor }
    }
}

impl TaskDefinition for ToolTask {
    fn kind(&self) -> &'static str {
        TOOL_TASK_KIND
    }

    fn version(&self) -> u32 {
        1
    }

    fn initial_checkpoint(&self, _input: &Value) -> Result<Value> {
        Ok(Value::Null)
    }

    fn run<'a>(&'a self, task: &'a TaskRecord, runtime: &'a TaskRuntime) -> TaskFuture<'a> {
        Box::pin(async move {
            let call: DurableToolCall = serde_json::from_value(
                task.input
                    .get("call")
                    .cloned()
                    .context("ToolTask has no call input")?,
            )?;
            let assistant_entry_id: crate::runtime::storage::durable::EntryId =
                serde_json::from_value(
                    task.input
                        .get("assistantEntryId")
                        .cloned()
                        .context("ToolTask has no assistant entry ID")?,
                )?;
            // A tool that already ran keeps its result when the task is aborted
            // before the phase commits. The store rejects memo writes while a
            // task is aborting, so the aborted path records the transcript
            // entry without one and settles as aborted instead of faulting.
            let (memo, aborted) = if let Some(memo) = runtime.memo("tool.result").await? {
                (
                    serde_json::from_value::<ToolMemo>(memo)?,
                    runtime.is_cancelled(),
                )
            } else {
                if runtime.is_cancelled() {
                    return Ok(TaskState::Terminal {
                        outcome: TaskOutcome::Aborted {
                            reason: Some("tool execution aborted".to_owned()),
                            result: None,
                        },
                    });
                }
                let replay_policy = self.executor.replay_policy(&call.name);
                let context = DurableToolContext {
                    task_id: task.id,
                    conversation_id: task.conversation_id,
                    replay_key: format!("vanora-tool-{}", task.id),
                    cancellation: runtime.cancellation(),
                };
                let result = match self.executor.execute(call.clone(), context).await {
                    Ok(result) => result,
                    Err(error) => DurableToolResult {
                        output: json!({ "error": format!("{error:#}") }),
                        is_error: true,
                        model: Vec::new(),
                    },
                };
                let memo = ToolMemo {
                    result,
                    replay_policy,
                };
                if runtime.is_cancelled() {
                    (memo, true)
                } else {
                    let candidate = serde_json::to_value(&memo)?;
                    match runtime.memo_or_store("tool.result", candidate).await {
                        Ok(stored) => (serde_json::from_value::<ToolMemo>(stored)?, false),
                        Err(error) if is_task_aborting(&error) => (memo, true),
                        Err(error) => return Err(error),
                    }
                }
            };

            let tool_result = json!({
                "callId": call.id,
                "name": call.name,
                "input": call.input,
                "output": memo.result.output,
                "isError": memo.result.is_error,
            });
            runtime.append_entry(EntryDraft {
                kind: "tool_result".to_owned(),
                model: (!memo.result.model.is_empty()).then(|| memo.result.model.clone()),
                data: Some(tool_result.clone()),
                head: Some(EntryHead::Entry(assistant_entry_id)),
                edits: Vec::new(),
            })?;
            if aborted {
                return Ok(TaskState::Terminal {
                    outcome: TaskOutcome::Aborted {
                        reason: Some("tool execution aborted".to_owned()),
                        result: Some(json!({
                            "toolResult": tool_result,
                            "replayPolicy": memo.replay_policy,
                        })),
                    },
                });
            }
            Ok(completed_outcome(json!({
                "toolResult": tool_result,
                "replayPolicy": memo.replay_policy,
            })))
        })
    }
}

fn submission_id_from_task(task: &TaskRecord) -> Result<SubmissionId> {
    let raw = task
        .input
        .get("submissionId")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .context("GenerationTask input has an invalid submission ID")?;
    Ok(SubmissionId::from_raw(raw))
}

fn completed_outcome(result: Value) -> TaskState {
    TaskState::Terminal {
        outcome: TaskOutcome::Completed { result },
    }
}

fn failed_outcome(message: String) -> TaskState {
    TaskState::Terminal {
        outcome: TaskOutcome::Failed {
            error: TaskOutcomeError {
                message,
                detail: None,
            },
            result: None,
        },
    }
}

pub(crate) fn is_task_aborting(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<TaskAborting>().is_some()
            || cause
                .to_string()
                .contains("is aborting and cannot change memos")
            || cause.to_string().contains("Durable task is aborting")
    })
}

/// Convenience factory for the built-in submission task definitions.
pub fn submission_task_definitions(
    generation: Arc<dyn GenerationEngine>,
    tools: Arc<dyn DurableToolExecutor>,
) -> (GenerationTask, ToolTask) {
    (GenerationTask::new(generation), ToolTask::new(tools))
}
