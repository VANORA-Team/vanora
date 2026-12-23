use std::{
    any::Any,
    collections::HashMap,
    future::Future,
    panic::AssertUnwindSafe,
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::FutureExt;
use serde_json::Value;
use tokio::{sync::watch, task::JoinSet};

use crate::runtime::storage::durable::types::signal_memo_name;
use crate::runtime::storage::durable::{
    ConversationId, DurableStore, DurableTaskId, EntryDraft, EntryHead, EntryRecord,
    GENERATION_TASK_KIND, ROOT_CONVERSATION_ID, SignalDelivery, SignalState, SubmissionCreate,
    SubmissionDispatch, SubmissionId, SubmissionRecord, SubmissionSettlement, TOOL_TASK_KIND,
    TaskAborting, TaskCreate, TaskOptions, TaskOutcome, TaskOutcomeError, TaskRecord,
    TaskRequestConflict, TaskState, TaskStatus,
};

/// Future returned by one registered Durable task definition.
pub type TaskFuture<'a> = Pin<Box<dyn Future<Output = Result<TaskState>> + Send + 'a>>;

/// Native Rust definition for a Durable task kind.
///
/// Definitions are compiled into Vanora's fixed task registry. They are not
/// JavaScript extensions: task code advances only by returning a checkpoint,
/// wait, sleep, or terminal outcome to the Harness.
pub trait TaskDefinition: Send + Sync + 'static {
    fn kind(&self) -> &'static str;

    fn version(&self) -> u32;

    fn initial_checkpoint(&self, input: &Value) -> Result<Value>;

    /// Run one checkpoint phase. Returning `TaskState::Running` commits a new
    /// checkpoint and starts the next phase without releasing the task slot.
    fn run<'a>(&'a self, task: &'a TaskRecord, runtime: &'a TaskRuntime) -> TaskFuture<'a>;

    /// Migrate an older task record before its next invocation.
    ///
    /// Migrations should be pure and return `Ok(None)` when this definition cannot
    /// migrate the stored version. The migration runs before the task is claimed,
    /// and its result is persisted atomically with the transition to `Running`.
    fn migrate(
        &self,
        _input: &Value,
        _checkpoint: &Value,
        _from_version: u32,
    ) -> Result<Option<(Value, Value)>> {
        Ok(None)
    }

    /// Handle a durable abort mark in a fresh phase invocation.
    fn abort<'a>(&'a self, task: &'a TaskRecord, _runtime: &'a TaskRuntime) -> TaskFuture<'a> {
        Box::pin(async move {
            Ok(TaskState::Terminal {
                outcome: TaskOutcome::Aborted {
                    reason: task.abort_reason.clone(),
                    result: None,
                },
            })
        })
    }
}

/// Fixed registry of built-in Rust task definitions.
#[derive(Clone, Default)]
pub struct TaskRegistry {
    definitions: HashMap<String, Arc<dyn TaskDefinition>>,
}

impl TaskRegistry {
    /// Add one built-in definition. Names are stable persisted task kinds.
    pub fn register(&mut self, definition: impl TaskDefinition) -> Result<()> {
        let kind = definition.kind().to_owned();
        if kind.trim().is_empty() {
            bail!("task definition kind must not be empty");
        }
        if definition.version() == 0 {
            bail!("task definition version must be positive");
        }
        if self.definitions.contains_key(&kind) {
            bail!("duplicate Durable task definition {kind:?}");
        }
        self.definitions.insert(kind, Arc::new(definition));
        Ok(())
    }

    pub fn contains(&self, kind: &str) -> bool {
        self.definitions.contains_key(kind)
    }

    fn get(&self, kind: &str) -> Option<Arc<dyn TaskDefinition>> {
        self.definitions.get(kind).cloned()
    }
}

/// Operations scoped to one active task invocation.
///
/// Methods that may read a lot or wait for a commit (`entries`, `outcomes`,
/// `memo`, `memo_or_store`, and `read_signal`) are async and run their SQLite
/// work on Tokio's blocking pool. The rest are point reads or only stage
/// effects in memory.
#[derive(Clone)]
pub struct TaskRuntime {
    store: DurableStore,
    registry: Arc<TaskRegistry>,
    task_id: DurableTaskId,
    // A task never changes conversation, so staging and scoping checks use
    // this copy instead of re-reading the task record.
    conversation_id: ConversationId,
    cancellation: watch::Receiver<bool>,
    active: Arc<AtomicBool>,
    effects: Arc<Mutex<PhaseEffects>>,
}

#[derive(Default)]
struct PhaseEffects {
    entries: Vec<EntryRecord>,
    children: Vec<TaskRecord>,
    submission_settlements: Vec<(SubmissionId, SubmissionSettlement)>,
}

struct ActivePhase(Arc<AtomicBool>);

impl Drop for ActivePhase {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl TaskRuntime {
    pub const fn task_id(&self) -> DurableTaskId {
        self.task_id
    }

    /// Read the newest committed task record, including a concurrent abort mark.
    pub fn task(&self) -> Result<TaskRecord> {
        self.ensure_active()?;
        self.store
            .task(self.task_id)?
            .with_context(|| format!("Durable task {} disappeared", self.task_id))
    }

    /// Read all committed transcript entries in this task's conversation.
    pub async fn entries(&self) -> Result<Vec<EntryRecord>> {
        self.ensure_active()?;
        let conversation_id = self.conversation_id;
        self.store
            .blocking(move |store| store.entries(conversation_id))
            .await
    }

    /// Read a submission in this task's conversation.
    pub fn submission(&self, id: SubmissionId) -> Result<Option<SubmissionRecord>> {
        self.ensure_active()?;
        let Some(submission) = self.store.submission(id)? else {
            return Ok(None);
        };
        if submission.conversation_id != self.conversation_id {
            bail!("Durable submission {id} belongs to another conversation");
        }
        Ok(Some(submission))
    }

    /// Stage a submission outcome to commit atomically with this task phase.
    pub fn settle_submission(
        &self,
        id: SubmissionId,
        settlement: SubmissionSettlement,
    ) -> Result<()> {
        let mut effects = self.lock_effects()?;
        self.ensure_active()?;
        let submission = self
            .store
            .submission(id)?
            .with_context(|| format!("Durable submission {id} does not exist"))?;
        if submission.conversation_id != self.conversation_id {
            bail!("Durable submission {id} belongs to another conversation");
        }
        if submission.task_id != Some(self.task_id) {
            bail!(
                "Durable task {} is not responsible for submission {id}",
                self.task_id
            );
        }
        effects.submission_settlements.push((id, settlement));
        Ok(())
    }

    pub fn is_cancelled(&self) -> bool {
        *self.cancellation.borrow()
    }

    /// Clone the abort signal for this invocation so a backend can stop
    /// long-running work when the Harness requests cancellation.
    pub fn cancellation(&self) -> watch::Receiver<bool> {
        self.cancellation.clone()
    }

    /// Wait until the Harness requests cancellation for this invocation.
    pub async fn cancelled(&self) -> bool {
        if !self.active.load(Ordering::Acquire) {
            return true;
        }
        if self.is_cancelled() {
            return true;
        }
        let mut cancellation = self.cancellation.clone();
        cancellation.changed().await.is_err() || *cancellation.borrow()
    }

    /// Stage a child task owned by this invocation. Its creation commits
    /// atomically with the next checkpoint returned by the task definition.
    pub fn create_child(
        &self,
        kind: &str,
        input: Value,
        options: TaskOptions,
    ) -> Result<TaskRecord> {
        let mut effects = self.lock_effects()?;
        self.ensure_active()?;
        let definition = self
            .registry
            .get(kind)
            .with_context(|| format!("unknown Durable task definition {kind:?}"))?;
        let initial_checkpoint = definition.initial_checkpoint(&input)?;
        let child = TaskRecord {
            id: self.store.reserve_task_id()?,
            conversation_id: self.conversation_id,
            request_id: None,
            kind: kind.to_owned(),
            version: definition.version(),
            input,
            state: TaskState::Pending {
                checkpoint: initial_checkpoint,
                wake: None,
            },
            owner: Some(self.task_id),
            background: options.background,
            abort_requested: false,
            abort_reason: None,
            abandon_on_restart: Some(options.abandon_on_restart),
            started_at_ms: None,
            ended_at_ms: None,
            restarts: 0,
            blocked_reason: None,
            memos: Default::default(),
        };
        effects.children.push(child.clone());
        Ok(child)
    }

    /// Stage an immutable entry attributed to this task. It commits atomically
    /// with the next checkpoint returned by the task definition.
    pub fn append_entry(&self, draft: EntryDraft) -> Result<EntryRecord> {
        let mut effects = self.lock_effects()?;
        self.ensure_active()?;
        let id = self.store.reserve_entry_id()?;
        let head = match draft.head {
            Some(EntryHead::Entry(entry)) => Some(entry),
            Some(EntryHead::SelfEntry) => Some(id),
            None => None,
        };
        let entry = EntryRecord {
            id,
            conversation_id: self.conversation_id,
            kind: draft.kind,
            model: draft.model,
            data: draft.data,
            head,
            edits: draft.edits,
            by_task_id: Some(self.task_id),
        };
        effects.entries.push(entry.clone());
        Ok(entry)
    }

    /// Read a task in this task's conversation.
    pub fn get_task(&self, id: DurableTaskId) -> Result<Option<TaskRecord>> {
        self.ensure_active()?;
        let Some(task) = self.store.task(id)? else {
            return Ok(None);
        };
        if task.conversation_id != self.conversation_id {
            bail!("Durable task {id} belongs to another conversation");
        }
        Ok(Some(task))
    }

    /// Return live tasks directly owned by this task, in creation order.
    pub fn owned_tasks(&self) -> Result<Vec<TaskRecord>> {
        self.ensure_active()?;
        self.store.owned_live_tasks(self.task_id)
    }

    /// Read terminal outcomes in the same order as the requested task IDs.
    pub async fn outcomes(&self, ids: &[DurableTaskId]) -> Result<Vec<TaskOutcome>> {
        self.ensure_active()?;
        let ids = ids.to_vec();
        let conversation_id = self.conversation_id;
        self.store
            .blocking(move |store| {
                let mut outcomes = Vec::with_capacity(ids.len());
                for id in ids {
                    let task = store
                        .task(id)?
                        .with_context(|| format!("Durable task {id} does not exist"))?;
                    if task.conversation_id != conversation_id {
                        bail!("Durable task {id} belongs to another conversation");
                    }
                    let TaskState::Terminal { outcome } = task.state else {
                        bail!("Durable task {id} has not settled");
                    };
                    outcomes.push(outcome);
                }
                Ok(outcomes)
            })
            .await
    }

    /// Read a durable memo written by this task's earlier invocation.
    pub async fn memo(&self, name: &str) -> Result<Option<Value>> {
        self.task_memo(name, None).await
    }

    /// Store `candidate` if no value exists, then return the committed winner.
    pub async fn memo_or_store(&self, name: &str, candidate: Value) -> Result<Value> {
        self.task_memo(name, Some(candidate))
            .await?
            .with_context(|| format!("Durable task memo {name:?} was not stored"))
    }

    async fn task_memo(&self, name: &str, candidate: Option<Value>) -> Result<Option<Value>> {
        let effects = self.effects.clone();
        let active = self.active.clone();
        let task_id = self.task_id;
        let name = name.to_owned();
        self.store
            .blocking(move |store| {
                // Hold the effect buffer across the memo access, as the staging
                // methods do, so no memo can land after `take_effects` has
                // ended this invocation. The lock is taken on the blocking
                // thread and never held across an await.
                let _effects = effects
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Durable task effect buffer lock was poisoned"))?;
                if !active.load(Ordering::Acquire) {
                    bail!("Durable task invocation has ended");
                }
                store.task_memo(task_id, &name, candidate)
            })
            .await
    }

    /// Read the value or expiry state for one signal key after this task wakes.
    pub async fn read_signal(&self, signal: &str, key: &str) -> Result<Option<SignalState>> {
        if signal.is_empty() || signal.contains('/') || key.is_empty() {
            bail!("signal name or key is invalid");
        }
        let Some(memo) = self.memo(&signal_memo_name(signal, key)).await? else {
            return Ok(None);
        };
        if memo.get("expired").and_then(Value::as_bool) == Some(true) {
            return Ok(Some(SignalState::Expired));
        }
        let version = memo
            .get("version")
            .and_then(Value::as_u64)
            .and_then(|version| u32::try_from(version).ok())
            .filter(|version| *version > 0)
            .context("stored Durable signal has an invalid version")?;
        let value = memo
            .get("value")
            .cloned()
            .context("stored Durable signal has no value")?;
        Ok(Some(SignalState::Value { version, value }))
    }

    fn take_effects(&self) -> Result<PhaseEffects> {
        let mut effects = self.lock_effects()?;
        self.active.store(false, Ordering::Release);
        Ok(std::mem::take(&mut *effects))
    }

    fn lock_effects(&self) -> Result<MutexGuard<'_, PhaseEffects>> {
        self.effects
            .lock()
            .map_err(|_| anyhow::anyhow!("Durable task effect buffer lock was poisoned"))
    }

    fn ensure_active(&self) -> Result<()> {
        if self.active.load(Ordering::Acquire) {
            Ok(())
        } else {
            bail!("Durable task invocation has ended")
        }
    }
}

/// A pending task that could not be reserved by this scheduler pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockedTask {
    pub id: DurableTaskId,
    pub kind: String,
    pub reason: String,
}

/// Small result summary for one `run_until_idle` scheduler pass.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RunSummary {
    pub claimed: usize,
    pub completed: usize,
    pub failed: usize,
    pub parked: usize,
    pub blocked: Vec<BlockedTask>,
}

struct PreparedTask {
    version: u32,
    input: Value,
    checkpoint: Value,
}

/// Durable task scheduler over a single-owner SQLite store.
#[derive(Clone)]
pub struct Harness {
    store: DurableStore,
    registry: Arc<TaskRegistry>,
}

impl Harness {
    /// Open the database, recover prior running invocations, then build the Harness.
    pub fn open(
        path: impl AsRef<Path>,
        registry: TaskRegistry,
        restart_limit: u32,
    ) -> Result<Self> {
        let store = DurableStore::open(path)?;
        store.recover_after_restart(restart_limit)?;
        Ok(Self::with_store(store, registry))
    }

    /// Build a scheduler around an already-open store.
    pub fn with_store(store: DurableStore, registry: TaskRegistry) -> Self {
        Self {
            store,
            registry: Arc::new(registry),
        }
    }

    pub fn store(&self) -> &DurableStore {
        &self.store
    }

    /// Create a conversation-owned task from its registered definition.
    pub fn spawn(
        &self,
        conversation_id: ConversationId,
        kind: &str,
        input: Value,
        background: bool,
        abandon_on_restart: bool,
    ) -> Result<TaskRecord> {
        self.spawn_with_request_id(
            conversation_id,
            None,
            kind,
            input,
            background,
            abandon_on_restart,
        )
    }

    /// Create or replay a conversation-owned task using a scoped request ID.
    /// Reusing the ID with different task parameters is an error.
    pub fn spawn_with_request_id(
        &self,
        conversation_id: ConversationId,
        request_id: Option<String>,
        kind: &str,
        input: Value,
        background: bool,
        abandon_on_restart: bool,
    ) -> Result<TaskRecord> {
        if let Some(request_id) = request_id.as_deref()
            && let Some(existing) = self.store.task_by_request(conversation_id, request_id)?
        {
            if existing.kind != kind
                || existing.input != input
                || existing.owner.is_some()
                || existing.background != background
                || existing.abandon_on_restart != Some(abandon_on_restart)
            {
                return Err(TaskRequestConflict {
                    request_id: request_id.to_owned(),
                }
                .into());
            }
            return Ok(existing);
        }
        let definition = self
            .registry
            .get(kind)
            .with_context(|| format!("unknown Durable task definition {kind:?}"))?;
        let initial_checkpoint = definition.initial_checkpoint(&input)?;
        self.store.create_task(TaskCreate {
            conversation_id,
            request_id,
            kind: kind.to_owned(),
            version: definition.version(),
            input,
            initial_checkpoint,
            owner: None,
            background,
            abandon_on_restart,
        })
    }

    /// Replace or cancel a keyed, standalone timer in a dedicated task store.
    /// A replacement gets a fresh ID even when both deadlines coincide.
    pub(crate) fn set_timer(
        &self,
        kind: &str,
        owner: &str,
        key: &str,
        schedule: Option<(u64, Value)>,
    ) -> Result<Option<DurableTaskId>> {
        if owner.trim().is_empty() || key.trim().is_empty() {
            bail!("timer owner and key must not be empty");
        }
        let scoped_key = serde_json::to_string(&(owner, key))?;
        let definition = self
            .registry
            .get(kind)
            .with_context(|| format!("unknown Durable timer definition {kind:?}"))?;
        let replacement = if let Some((deadline, input)) = schedule {
            if deadline == 0 || deadline > i64::MAX as u64 {
                bail!("invalid Durable timer deadline");
            }
            let create = TaskCreate {
                conversation_id: ROOT_CONVERSATION_ID,
                request_id: Some(scoped_key.clone()),
                kind: kind.to_owned(),
                version: definition.version(),
                initial_checkpoint: definition.initial_checkpoint(&input)?,
                input,
                owner: None,
                background: true,
                abandon_on_restart: false,
            };
            Some((deadline, create))
        } else {
            None
        };
        self.store.set_timer(kind, &scoped_key, replacement)
    }

    /// Idempotently admit a submission, place its optional transcript entry,
    /// and schedule the built-in GenerationTask in one SQLite transaction.
    /// Input and continue submissions are associated with a generation task;
    /// writes are placed without scheduling generation.
    ///
    /// `abandon_on_restart` aborts the scheduled task with reason `restart`
    /// instead of resuming it from its last committed checkpoint.
    pub fn submit(
        &self,
        create: SubmissionCreate,
        placement: Option<EntryDraft>,
        abandon_on_restart: bool,
    ) -> Result<SubmissionDispatch> {
        let definition = match create.kind {
            crate::runtime::storage::durable::SubmissionKind::Input
            | crate::runtime::storage::durable::SubmissionKind::Continue => {
                if !self.registry.contains(TOOL_TASK_KIND) {
                    bail!("ToolTask is not registered");
                }
                Some(
                    self.registry
                        .get(GENERATION_TASK_KIND)
                        .context("GenerationTask is not registered")?,
                )
            }
            crate::runtime::storage::durable::SubmissionKind::Write => None,
        };
        let task_definition = definition
            .as_ref()
            .map(|definition| (definition.kind().to_owned(), definition.version()));
        let checkpoint_definition = definition.clone();
        let initial_checkpoint = move |input: &Value| match checkpoint_definition.as_ref() {
            Some(definition) => definition.initial_checkpoint(input),
            None => Ok(Value::Null),
        };
        self.store.admit_submission_with_execution(
            create,
            placement,
            task_definition,
            abandon_on_restart,
            initial_checkpoint,
        )
    }

    /// Mark a task and its ordinary children for abort, and signal active invocations.
    pub fn request_abort(&self, id: DurableTaskId) -> Result<usize> {
        self.store.request_abort(id)
    }

    /// Deliver an external JSON value to a task's signal key.
    pub fn deliver_signal(
        &self,
        id: DurableTaskId,
        signal: &str,
        key: &str,
        version: u32,
        value: Value,
    ) -> Result<SignalDelivery> {
        self.store
            .deliver_signal(id, signal, key, version, value, now_ms())
    }

    /// Run ready tasks until no pending task or newly-ready wait remains.
    /// Sleeping tasks with a future deadline and waits on live work remain stored.
    pub async fn run_until_idle(&self, max_parallelism: usize) -> Result<RunSummary> {
        self.run_scheduler(max_parallelism, None).await
    }

    /// Keep free slots available for new tasks, dependency wakes, and timer wakes.
    /// Shutdown stops admitting work and lets active workers settle. Until then
    /// neither a failed worker nor a store that cannot be used ends the scheduler.
    pub async fn run_forever(
        &self,
        max_parallelism: usize,
        shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        self.run_scheduler(max_parallelism, Some(shutdown)).await?;
        Ok(())
    }

    async fn run_scheduler(
        &self,
        max_parallelism: usize,
        mut shutdown: Option<watch::Receiver<bool>>,
    ) -> Result<RunSummary> {
        if max_parallelism == 0 {
            bail!("Durable scheduler parallelism must be positive");
        }
        let mut summary = RunSummary::default();
        let mut blocked = HashMap::new();
        let mut workers = JoinSet::new();
        let mut changes = self.store.subscribe_changes();
        let forever = shutdown.is_some();
        let count = |result, summary: &mut RunSummary| match count_worker_result(result, summary) {
            Err(error) if forever => {
                log::error!("Durable worker ended early: {error:#}");
                Ok(())
            }
            counted => counted,
        };
        let mut store_failures = 0;
        loop {
            if shutdown.as_ref().is_some_and(is_shutdown) {
                break;
            }
            // A change that arrives after this point remains visible, including
            // one published while the scheduler is scanning the store.
            changes.borrow_and_update();
            let due = self
                .start_due_tasks(
                    max_parallelism,
                    shutdown.as_ref(),
                    &mut blocked,
                    &mut workers,
                )
                .await;
            let (started, contended, deadline) = match due {
                Ok(due) => due,
                Err(error) if forever => {
                    // Report only the first of a series, which can be a long one.
                    if store_failures == 0 {
                        log::error!(
                            "Durable scheduler cannot use its store, trying again: {error:#}"
                        );
                    }
                    tokio::select! {
                        () = wait_for_shutdown(shutdown.as_mut()) => {}
                        () = tokio::time::sleep(retry_delay(store_failures)) => {}
                    }
                    store_failures += 1;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if store_failures > 0 {
                log::info!("Durable scheduler can use its store again");
                store_failures = 0;
            }
            summary.claimed += started;
            if contended {
                continue;
            }
            if workers.is_empty() && shutdown.is_none() {
                break;
            }
            let wait_for_new_work = forever && workers.len() < max_parallelism;
            tokio::select! {
                () = wait_for_shutdown(shutdown.as_mut()) => break,
                Some(result) = workers.join_next(), if !workers.is_empty() => {
                    count(result, &mut summary)?;
                }
                // A full scheduler can't act on a change or a due timer yet.
                // Leave those pending until a worker frees a slot.
                _ = changes.changed(), if wait_for_new_work => {}
                () = wait_for_deadline(deadline) => {}
            }
        }
        while let Some(result) = workers.join_next().await {
            count(result, &mut summary)?;
        }
        summary.blocked = blocked.into_values().collect();
        summary.blocked.sort_by_key(|task| task.id);
        Ok(summary)
    }

    /// Wake and start what is due. Returns how many tasks were started, whether
    /// the store has to be read again at once, and the next deadline.
    async fn start_due_tasks(
        &self,
        max_parallelism: usize,
        shutdown: Option<&watch::Receiver<bool>>,
        blocked: &mut HashMap<DurableTaskId, BlockedTask>,
        workers: &mut JoinSet<Result<TaskRecord>>,
    ) -> Result<(usize, bool, Option<u64>)> {
        let now = now_ms();
        self.store
            .blocking(move |store| store.wake_ready_tasks(now))
            .await?;
        let (started, contended) = self
            .start_ready_tasks(max_parallelism, shutdown, blocked, workers)
            .await?;
        let deadline = if !contended && shutdown.is_some() && workers.len() < max_parallelism {
            self.store
                .blocking(|store| store.next_wake_deadline())
                .await?
        } else {
            None
        };
        Ok((started, contended, deadline))
    }

    async fn start_ready_tasks(
        &self,
        max_parallelism: usize,
        shutdown: Option<&watch::Receiver<bool>>,
        blocked: &mut HashMap<DurableTaskId, BlockedTask>,
        workers: &mut JoinSet<Result<TaskRecord>>,
    ) -> Result<(usize, bool)> {
        const MAX_CLAIM_RETRIES: usize = 4;
        let mut started = 0;
        let mut contended = false;
        // The steps of work under way come before new work. A long queue would
        // otherwise open a conversation for each of its tasks before it
        // finishes the first one.
        let mut owned = true;
        let mut after = None;
        while workers.len() < max_parallelism {
            let free = max_parallelism - workers.len();
            // Look ahead after skipping blocked or changed tasks without
            // rescanning the same prefix for each open slot.
            let limit = free.min(32);
            let pending = self
                .store
                .blocking(move |store| store.pending_tasks(owned, after, limit))
                .await?;
            let reached_end = pending.len() < limit;
            for mut candidate in pending {
                after = Some(candidate.id);
                if blocked.contains_key(&candidate.id) && !candidate.abort_requested {
                    continue;
                }
                blocked.remove(&candidate.id);
                let mut claimed = None;
                for attempt in 0..=MAX_CLAIM_RETRIES {
                    let prepared = match self.prepare_task(&candidate) {
                        Ok(prepared) => prepared,
                        Err(reason) => {
                            let id = candidate.id;
                            let stored_reason = reason.clone();
                            self.store
                                .blocking(move |store| {
                                    store.set_task_blocked_reason(id, Some(&stored_reason))
                                })
                                .await?;
                            blocked.insert(
                                candidate.id,
                                BlockedTask {
                                    id: candidate.id,
                                    kind: candidate.kind,
                                    reason,
                                },
                            );
                            break;
                        }
                    };
                    let expected = candidate.clone();
                    if let Some(task) = self
                        .store
                        .blocking(move |store| {
                            store.claim_task(
                                &expected,
                                prepared.version,
                                prepared.input,
                                prepared.checkpoint,
                            )
                        })
                        .await?
                    {
                        claimed = Some(task);
                        break;
                    }
                    let id = candidate.id;
                    let Some(mut refreshed) =
                        self.store.blocking(move |store| store.task(id)).await?
                    else {
                        break;
                    };
                    let still_runnable = refreshed.state.status() == TaskStatus::Pending;
                    if !still_runnable {
                        break;
                    }
                    if attempt == MAX_CLAIM_RETRIES {
                        contended = true;
                        break;
                    }
                    // `claim_task` compares `expected` against `load_task`, which leaves `memos` empty.
                    refreshed.memos.clear();
                    candidate = refreshed;
                }
                let Some(task) = claimed else {
                    continue;
                };
                let harness = self.clone();
                let shutdown = shutdown.cloned();
                workers.spawn(async move { harness.run_claimed(task, shutdown).await });
                started += 1;
            }
            if reached_end {
                if !owned {
                    break;
                }
                owned = false;
                after = None;
            }
        }
        Ok((started, contended))
    }

    fn prepare_task(&self, task: &TaskRecord) -> std::result::Result<PreparedTask, String> {
        let checkpoint = task
            .state
            .checkpoint()
            .cloned()
            .ok_or_else(|| "pending task has no checkpoint".to_owned())?;
        let original = PreparedTask {
            version: task.version,
            input: task.input.clone(),
            checkpoint: checkpoint.clone(),
        };
        let Some(definition) = self.registry.get(&task.kind) else {
            return if task.abort_requested {
                Ok(original)
            } else {
                Err("task definition is not registered".to_owned())
            };
        };
        if definition.version() == task.version {
            return Ok(original);
        }
        if definition.version() < task.version {
            return if task.abort_requested {
                Ok(original)
            } else {
                Err(format!(
                    "registered task version {} is older than stored version {}",
                    definition.version(),
                    task.version
                ))
            };
        }
        match definition.migrate(&task.input, &checkpoint, task.version) {
            Ok(Some((input, checkpoint))) => Ok(PreparedTask {
                version: definition.version(),
                input,
                checkpoint,
            }),
            Ok(None) if task.abort_requested => Ok(original),
            Ok(None) => Err(format!(
                "task definition has no migration from version {} to {}",
                task.version,
                definition.version()
            )),
            Err(_error) if task.abort_requested => Ok(original),
            Err(error) => Err(format!("task migration failed: {error:#}")),
        }
    }

    /// Drive a claimed task until it ends or waits. If that fails or panics, the
    /// task is marked as failed, because nothing else would end it.
    async fn run_claimed(
        &self,
        mut task: TaskRecord,
        shutdown: Option<watch::Receiver<bool>>,
    ) -> Result<TaskRecord> {
        let id = task.id;
        let kind = task.kind.clone();
        let (sender, receiver) = watch::channel(task.abort_requested);
        let _active_guard = self.store.register_invocation(id, sender.clone());
        let driven = AssertUnwindSafe(self.drive_task(&mut task, sender, receiver))
            .catch_unwind()
            .await
            .unwrap_or_else(|panic| Err(anyhow!("{kind} panicked: {}", panic_message(&*panic))));
        match driven {
            Ok(task) => Ok(task),
            Err(error) => {
                log::error!("Durable task {id} failed: {error:#}");
                self.fail_task(id, format!("{error:#}"), shutdown).await
            }
        }
    }

    /// Store that a task failed. While the store does not take that, for example
    /// because the disk is full, try again until the scheduler has to stop.
    async fn fail_task(
        &self,
        id: DurableTaskId,
        message: String,
        mut shutdown: Option<watch::Receiver<bool>>,
    ) -> Result<TaskRecord> {
        let mut failures = 0;
        loop {
            let failed = TaskState::Terminal {
                outcome: TaskOutcome::Faulted {
                    error: TaskOutcomeError {
                        message: message.clone(),
                        detail: None,
                    },
                },
            };
            let stored = self
                .store
                .blocking(move |store| {
                    let task = store
                        .task(id)?
                        .with_context(|| format!("Durable task {id} disappeared"))?;
                    // A commit that reported an error can have reached the disk.
                    if task.state.status() != TaskStatus::Running {
                        return Ok(task);
                    }
                    store.commit_task_state(id, failed)
                })
                .await;
            let stop = shutdown.as_ref().is_none_or(is_shutdown);
            match stored {
                Err(error) if !stop && error.chain().any(|cause| cause.is::<rusqlite::Error>()) => {
                    tokio::select! {
                        () = wait_for_shutdown(shutdown.as_mut()) => {}
                        () = tokio::time::sleep(retry_delay(failures)) => {}
                    }
                    failures += 1;
                }
                stored => {
                    return stored
                        .with_context(|| format!("store the failure of Durable task {id}"));
                }
            }
        }
    }

    async fn drive_task(
        &self,
        task: &mut TaskRecord,
        cancellation_sender: watch::Sender<bool>,
        cancellation: watch::Receiver<bool>,
    ) -> Result<TaskRecord> {
        let Some(definition) = self.registry.get(&task.kind) else {
            return self
                .finish_orphaned(task, "task definition is not registered")
                .await;
        };
        if definition.version() != task.version {
            let reason = format!(
                "stored task version {} does not match registered version {}",
                task.version,
                definition.version()
            );
            return self.finish_orphaned(task, &reason).await;
        }

        let task_id = task.id;
        loop {
            if let Some(latest) = self
                .store
                .blocking(move |store| store.task(task_id))
                .await?
            {
                *task = latest;
                // An abort could commit between claim_task and inserting the
                // active cancellation sender. Propagate it immediately.
                if task.abort_requested {
                    cancellation_sender.send_replace(true);
                }
            }
            if task.state.status() != TaskStatus::Running {
                return Ok(task.clone());
            }
            if !task.abort_requested && *cancellation.borrow() {
                // An abort committed after this read. Reload its reason and
                // check its children before invoking the abort handler.
                continue;
            }
            if task.abort_requested
                && let Some(parked) = self
                    .store
                    .blocking(move |store| store.park_aborted_task_for_children(task_id))
                    .await?
            {
                *task = parked;
                return Ok(task.clone());
            }
            let active = Arc::new(AtomicBool::new(true));
            let phase_guard = ActivePhase(active.clone());
            let runtime = TaskRuntime {
                store: self.store.clone(),
                registry: self.registry.clone(),
                task_id: task.id,
                conversation_id: task.conversation_id,
                cancellation: cancellation.clone(),
                active: active.clone(),
                effects: Arc::new(Mutex::new(PhaseEffects::default())),
            };
            let phase = if task.abort_requested {
                definition.abort(task, &runtime).await
            } else {
                definition.run(task, &runtime).await
            };
            let phase_succeeded = phase.is_ok();
            let effects = runtime.take_effects()?;
            drop(phase_guard);
            let mut next = match phase {
                Ok(next) => next,
                Err(error) if is_abort_memo_rejection(&error) => {
                    cancellation_sender.send_replace(true);
                    if !task.abort_requested
                        && let Some(latest) = self
                            .store
                            .blocking(move |store| store.task(task_id))
                            .await?
                        && latest.abort_requested
                    {
                        *task = latest;
                        continue;
                    }
                    TaskState::Terminal {
                        outcome: TaskOutcome::Aborted {
                            reason: task.abort_reason.clone(),
                            result: None,
                        },
                    }
                }
                Err(error) => TaskState::Terminal {
                    outcome: TaskOutcome::Faulted {
                        error: TaskOutcomeError {
                            message: format!("{}: {error:#}", definition.kind()),
                            detail: None,
                        },
                    },
                },
            };
            let has_effects = !effects.entries.is_empty()
                || !effects.children.is_empty()
                || !effects.submission_settlements.is_empty();
            let (entries, children, submission_settlements) = if phase_succeeded {
                (
                    effects.entries,
                    effects.children,
                    effects.submission_settlements,
                )
            } else {
                (Vec::new(), Vec::new(), Vec::new())
            };
            let invalid_transition = matches!(
                &next,
                TaskState::Pending { .. } | TaskState::Completing { .. }
            ) || (task.abort_requested
                && !matches!(
                    &next,
                    TaskState::Terminal {
                        outcome: TaskOutcome::Aborted { .. }
                            | TaskOutcome::Faulted { .. }
                            | TaskOutcome::Orphaned { .. }
                    }
                ));
            if invalid_transition {
                next = TaskState::Terminal {
                    outcome: TaskOutcome::Faulted {
                        error: TaskOutcomeError {
                            message: format!(
                                "{} phase returned a state that violates the task lifecycle",
                                definition.kind()
                            ),
                            detail: None,
                        },
                    },
                };
            }
            if next == task.state && !has_effects {
                next = TaskState::Terminal {
                    outcome: TaskOutcome::Faulted {
                        error: TaskOutcomeError {
                            message: format!(
                                "{} phase returned without committing durable progress",
                                definition.kind()
                            ),
                            detail: None,
                        },
                    },
                };
            }
            let committed = self
                .store
                .blocking(move |store| {
                    store.commit_task_phase(
                        task_id,
                        next,
                        entries,
                        children,
                        submission_settlements,
                    )
                })
                .await;
            match committed {
                Ok(updated) => *task = updated,
                Err(error) => {
                    let latest = self.store.blocking(move |store| store.task(task_id)).await;
                    if !task.abort_requested
                        && let Ok(Some(latest)) = latest
                        && latest.abort_requested
                    {
                        *task = latest;
                        continue;
                    }
                    return Err(error.context(format!("commit {} task phase", definition.kind())));
                }
            }
            if task.state.status() != TaskStatus::Running {
                return Ok(task.clone());
            }
        }
    }

    async fn finish_orphaned(&self, task: &mut TaskRecord, reason: &str) -> Result<TaskRecord> {
        let task_id = task.id;
        let orphaned = TaskState::Terminal {
            outcome: TaskOutcome::Orphaned {
                reason: reason.to_owned(),
            },
        };
        let updated = self
            .store
            .blocking(move |store| store.commit_task_state(task_id, orphaned))
            .await?;
        *task = updated.clone();
        Ok(updated)
    }
}

fn is_abort_memo_rejection(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<TaskAborting>().is_some()
            || cause
                .to_string()
                .contains("is aborting and cannot change memos")
            || cause.to_string().contains("Durable task is aborting")
    })
}

fn count_worker_result(
    result: std::result::Result<Result<TaskRecord>, tokio::task::JoinError>,
    summary: &mut RunSummary,
) -> Result<()> {
    let task = result.context("join Durable task worker")??;
    match task.state {
        TaskState::Terminal { outcome } if outcome.is_success() => summary.completed += 1,
        TaskState::Terminal { .. } => summary.failed += 1,
        TaskState::Waiting { .. } | TaskState::Sleeping { .. } | TaskState::Completing { .. } => {
            summary.parked += 1;
        }
        TaskState::Pending { .. } | TaskState::Running { .. } => {
            bail!(
                "Durable task worker returned while task {} remained runnable",
                task.id
            );
        }
    }
    Ok(())
}

/// Whether the scheduler has to stop, which a dropped sender means as well.
fn is_shutdown(shutdown: &watch::Receiver<bool>) -> bool {
    *shutdown.borrow() || shutdown.has_changed().is_err()
}

async fn wait_for_shutdown(shutdown: Option<&mut watch::Receiver<bool>>) {
    if let Some(shutdown) = shutdown {
        while !*shutdown.borrow_and_update() {
            if shutdown.changed().await.is_err() {
                break;
            }
        }
    } else {
        std::future::pending::<()>().await;
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

async fn wait_for_deadline(deadline_ms: Option<u64>) {
    // The clock behind a sleep stands still while the computer is suspended, so
    // a deadline can pass long before a sleep until then ends. Look at the time
    // again at least this often.
    const MAX_SLEEP: Duration = Duration::from_secs(30);

    let Some(deadline_ms) = deadline_ms else {
        return std::future::pending().await;
    };
    loop {
        let remaining = Duration::from_millis(deadline_ms.saturating_sub(now_ms()));
        if remaining.is_zero() {
            return;
        }
        tokio::time::sleep(remaining.min(MAX_SLEEP)).await;
    }
}

/// How long to wait before the next use of a store that just failed: a second,
/// or more after several `failures` in a row.
fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs(1 << failures.min(6))
}

fn panic_message(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown cause")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AbortDuringMigrateV1;

    impl TaskDefinition for AbortDuringMigrateV1 {
        fn kind(&self) -> &'static str {
            "test.abort_during_migrate"
        }

        fn version(&self) -> u32 {
            1
        }

        fn initial_checkpoint(&self, _: &Value) -> Result<Value> {
            Ok(Value::Null)
        }

        fn run<'a>(&'a self, _: &'a TaskRecord, _: &'a TaskRuntime) -> TaskFuture<'a> {
            panic!("v1 never runs");
        }
    }

    struct AbortDuringMigrateV2 {
        store: crate::runtime::storage::durable::DurableStore,
        task_id: DurableTaskId,
        triggered: AtomicBool,
    }

    impl TaskDefinition for AbortDuringMigrateV2 {
        fn kind(&self) -> &'static str {
            "test.abort_during_migrate"
        }

        fn version(&self) -> u32 {
            2
        }

        fn initial_checkpoint(&self, _: &Value) -> Result<Value> {
            Ok(Value::Null)
        }

        fn migrate(
            &self,
            input: &Value,
            checkpoint: &Value,
            _from_version: u32,
        ) -> Result<Option<(Value, Value)>> {
            // Race the first claim by flipping abort_requested in SQLite after the candidate
            // snapshot was read, forcing claim_task to observe a mismatch and return Ok(None).
            if !self.triggered.swap(true, Ordering::AcqRel) {
                self.store.request_abort(self.task_id)?;
            }
            Ok(Some((input.clone(), checkpoint.clone())))
        }

        fn run<'a>(&'a self, _: &'a TaskRecord, _: &'a TaskRuntime) -> TaskFuture<'a> {
            panic!("aborted task must not execute ordinary work");
        }

        fn abort<'a>(&'a self, task: &'a TaskRecord, runtime: &'a TaskRuntime) -> TaskFuture<'a> {
            assert!(task.abort_requested && runtime.is_cancelled());
            Box::pin(async {
                Ok(TaskState::Terminal {
                    outcome: TaskOutcome::Aborted {
                        reason: None,
                        result: None,
                    },
                })
            })
        }
    }

    #[tokio::test]
    async fn run_until_idle_retries_claim_after_concurrent_abort_change() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("durable.sqlite");
        let task_id = {
            let mut registry = TaskRegistry::default();
            registry.register(AbortDuringMigrateV1).unwrap();
            let harness = Harness::open(&db_path, registry, 3).unwrap();
            harness
                .spawn(
                    crate::runtime::storage::durable::ROOT_CONVERSATION_ID,
                    AbortDuringMigrateV1.kind(),
                    Value::Null,
                    false,
                    false,
                )
                .unwrap()
                .id
        };

        let store = crate::runtime::storage::durable::DurableStore::open(&db_path).unwrap();
        // Attach an early signal memo so `store.task(id)` returns non-empty memos while pending.
        store
            .deliver_signal(
                task_id,
                "early",
                "k1",
                1,
                serde_json::json!({"ok": true}),
                1,
            )
            .unwrap();
        let mut registry = TaskRegistry::default();
        registry
            .register(AbortDuringMigrateV2 {
                store: store.clone(),
                task_id,
                triggered: AtomicBool::new(false),
            })
            .unwrap();
        let harness = Harness::with_store(store.clone(), registry);
        harness.run_until_idle(2).await.unwrap();
        let settled = store.task(task_id).unwrap().unwrap();
        assert!(matches!(
            settled.state,
            TaskState::Terminal {
                outcome: TaskOutcome::Aborted { .. }
            }
        ));
    }
}
