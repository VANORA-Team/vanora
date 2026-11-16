//! Server-owned Durable task execution and its first built-in workflow.
//!
//! Durable tasks use their own SQLite database and transcript format. They do
//! not create or adapt ordinary `AgentSession` JSONL histories.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use vanora_durable::{
    ConversationId, DurableTaskId, EntryDraft, EntryHead, EntryRecord, Harness,
    ROOT_CONVERSATION_ID, SignalDelivery, SignalKey, SignalState, TaskDefinition, TaskFuture,
    TaskOutcome, TaskRecord, TaskRegistry, TaskState,
};

pub const WAIT_FOR_SIGNAL_TASK_KIND: &str = "server.wait_for_signal";
const RESTART_LIMIT: u32 = 5;

/// Server-owned Durable database and fixed native task registry.
#[derive(Clone)]
pub struct DurableManager {
    harness: Harness,
}

impl DurableManager {
    /// Open the server Durable database, recover interrupted invocations, and
    /// register the built-in tasks that this binary can resume.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut registry = TaskRegistry::default();
        registry.register(WaitForSignalTask)?;
        let harness = Harness::open(path, registry, RESTART_LIMIT)
            .context("open server Durable task database")?;
        Ok(Self { harness })
    }

    /// Submit one task to the server's root Durable conversation.
    pub fn submit(
        &self,
        kind: &str,
        input: Value,
        background: bool,
        abandon_on_restart: bool,
    ) -> Result<TaskRecord> {
        self.submit_with_request_id(None, kind, input, background, abandon_on_restart)
    }

    pub fn submit_with_request_id(
        &self,
        request_id: Option<String>,
        kind: &str,
        input: Value,
        background: bool,
        abandon_on_restart: bool,
    ) -> Result<TaskRecord> {
        self.harness.spawn_with_request_id(
            ROOT_CONVERSATION_ID,
            request_id,
            kind,
            input,
            background,
            abandon_on_restart,
        )
    }

    pub(super) fn validate_submission(&self, kind: &str, input: &Value) -> Result<()> {
        if kind != WAIT_FOR_SIGNAL_TASK_KIND {
            bail!("unknown Durable task kind {kind:?}");
        }
        WaitForSignalInput::parse(input).map(|_| ())
    }

    pub(super) fn replay_or_conflict(
        &self,
        request_id: &str,
        kind: &str,
        input: &Value,
        background: bool,
        abandon_on_restart: bool,
    ) -> Result<Option<TaskRecord>> {
        let Some(task) = self
            .harness
            .store()
            .task_by_request(ROOT_CONVERSATION_ID, request_id)?
        else {
            return Ok(None);
        };
        if task.kind != kind
            || task.input != *input
            || task.background != background
            || task.abandon_on_restart != Some(abandon_on_restart)
        {
            return Err(vanora_durable::TaskRequestConflict {
                request_id: request_id.to_owned(),
            }
            .into());
        }
        Ok(Some(task))
    }

    pub fn task(&self, id: DurableTaskId) -> Result<Option<TaskRecord>> {
        self.harness.store().task(id)
    }

    pub fn tasks(&self) -> Result<Vec<TaskRecord>> {
        self.harness.store().tasks(None)
    }

    pub fn entries(&self, conversation_id: ConversationId) -> Result<Vec<EntryRecord>> {
        self.harness.store().entries(conversation_id)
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

    /// Run the Durable scheduler until the server requests shutdown.
    pub async fn run_forever(&self, shutdown: watch::Receiver<bool>) -> Result<()> {
        self.harness.run_forever(8, shutdown).await
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WaitForSignalInput {
    signal: String,
    key: String,
}

impl WaitForSignalInput {
    fn parse(input: &Value) -> Result<Self> {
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
            match runtime.read_signal(&input.signal, &input.key)? {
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
