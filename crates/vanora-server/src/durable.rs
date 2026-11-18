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
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use vanora_core::RunConfig;
use vanora_durable::{
    ConversationId, DurableTaskId, DurableToolExecutor, EntryDraft, EntryHead, EntryRecord,
    GenerationEngine, GenerationTask, Harness, ROOT_CONVERSATION_ID, SignalDelivery, SignalKey,
    SignalState, SubmissionCreate, SubmissionKind, SubmissionRecord, TaskDefinition, TaskFuture,
    TaskOutcome, TaskRecord, TaskRegistry, TaskState, ToolTask,
};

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
    /// enabled. The run configuration supplies the provider, model, tool
    /// workspace, and permission policy every Durable agent task uses.
    pub fn open_with_agent(path: impl AsRef<Path>, config: &RunConfig) -> Result<Self> {
        let backend = vanora_core::durable_agent::DurableAgentBackend::new(config)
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
                .entries(submission.conversation_id)?
                .into_iter()
                .find(|entry| entry.id == entry_id),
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

    pub fn entries(&self, conversation_id: ConversationId) -> Result<Vec<EntryRecord>> {
        self.harness.store().entries(conversation_id)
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
