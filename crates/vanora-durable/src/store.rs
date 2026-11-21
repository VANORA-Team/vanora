use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::sync::watch;

use crate::types::signal_memo_name;
use crate::{
    ConversationId, ConversationOwner, ConversationParent, ConversationRecord, DurableTaskId,
    EntryDraft, EntryHead, EntryId, EntryRecord, GENERATION_TASK_KIND, JoinPolicy,
    ROOT_CONVERSATION_ID, ReplayWake, SignalDelivery, SignalKey, SubmissionCreate,
    SubmissionDispatch, SubmissionId, SubmissionKind, SubmissionRecord, SubmissionSettlement,
    SubmissionStatus, TaskCreate, TaskOutcome, TaskOutcomeError, TaskRecord, TaskRequestConflict,
    TaskState, TaskStatus,
};

const SCHEMA_VERSION: i64 = 1;
const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS durable_schema (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    version INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS durable_metadata (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    next_id INTEGER NOT NULL CHECK (next_id > 0),
    next_seq INTEGER NOT NULL CHECK (next_seq > 0)
);
CREATE TABLE IF NOT EXISTS conversations (
    id INTEGER PRIMARY KEY,
    record TEXT NOT NULL CHECK (json_valid(record))
);
CREATE TABLE IF NOT EXISTS entries (
    id INTEGER PRIMARY KEY,
    conversation_id INTEGER NOT NULL REFERENCES conversations(id),
    commit_seq INTEGER NOT NULL,
    record TEXT NOT NULL CHECK (json_valid(record))
);
CREATE INDEX IF NOT EXISTS entries_by_conversation ON entries(conversation_id, id);
CREATE TABLE IF NOT EXISTS tasks (
    id INTEGER PRIMARY KEY,
    conversation_id INTEGER NOT NULL REFERENCES conversations(id),
    kind TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'running', 'waiting', 'sleeping', 'completing', 'terminal')),
    abort_requested INTEGER NOT NULL CHECK (abort_requested IN (0, 1)),
    background INTEGER NOT NULL CHECK (background IN (0, 1)),
    owner_id INTEGER REFERENCES tasks(id),
    commit_seq INTEGER NOT NULL,
    record TEXT NOT NULL CHECK (json_valid(record))
);
CREATE INDEX IF NOT EXISTS tasks_by_status ON tasks(status, id);
CREATE INDEX IF NOT EXISTS tasks_by_conversation ON tasks(conversation_id, id);
CREATE INDEX IF NOT EXISTS tasks_by_owner ON tasks(owner_id, id);
CREATE UNIQUE INDEX IF NOT EXISTS tasks_by_request
    ON tasks(conversation_id, json_extract(record, '$.requestId'))
    WHERE json_extract(record, '$.requestId') IS NOT NULL;
CREATE TABLE IF NOT EXISTS submissions (
    id INTEGER PRIMARY KEY,
    conversation_id INTEGER NOT NULL REFERENCES conversations(id),
    request_id TEXT,
    status TEXT NOT NULL CHECK (status IN ('queued', 'placed', 'done', 'unanswered')),
    commit_seq INTEGER NOT NULL,
    record TEXT NOT NULL CHECK (json_valid(record))
);
CREATE UNIQUE INDEX IF NOT EXISTS submissions_by_request
    ON submissions(conversation_id, request_id) WHERE request_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS submissions_by_conversation ON submissions(conversation_id, id);
CREATE INDEX IF NOT EXISTS submissions_by_status ON submissions(status, id);
"#;

struct Inner {
    // Keep the SQLite connection alive until before the owner lock is released.
    connection: Mutex<Connection>,
    _owner_lock: File,
    changes: watch::Sender<u64>,
    // Test-only count of committed transactions. It pins that one task phase
    // commits its checkpoint and every staged entry in a single commit.
    #[cfg(test)]
    commits: std::sync::atomic::AtomicU64,
}

/// SQLite-backed Durable state. A store takes an exclusive process lock for
/// its lifetime; clients in one process should share clones of this handle.
#[derive(Clone)]
pub struct DurableStore(Arc<Inner>);

impl DurableStore {
    /// Open or create a Durable database and reserve its root conversation.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).with_context(|| {
                format!("create Durable database directory {}", parent.display())
            })?;
        }

        let lock_base = canonical_database_path(path)?;
        let mut lock_name = lock_base.as_os_str().to_owned();
        lock_name.push(".owner.lock");
        let lock_path = PathBuf::from(lock_name);
        let owner_lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("open Durable owner lock {}", lock_path.display()))?;
        owner_lock
            .try_lock_exclusive()
            .with_context(|| format!("Durable database is already open: {}", path.display()))?;

        let mut connection = Connection::open(path)
            .with_context(|| format!("open Durable SQLite database {}", path.display()))?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
        )?;
        connection.execute_batch(SCHEMA_SQL)?;

        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT OR IGNORE INTO durable_schema(singleton, version) VALUES(1, ?1)",
            [SCHEMA_VERSION],
        )?;
        let version: i64 = transaction.query_row(
            "SELECT version FROM durable_schema WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;
        if version > SCHEMA_VERSION {
            bail!(
                "Durable database schema version {version} is newer than supported version {SCHEMA_VERSION}"
            );
        }
        if version != SCHEMA_VERSION {
            bail!("no migration is available for Durable schema version {version}");
        }
        transaction.execute(
            "INSERT OR IGNORE INTO durable_metadata(singleton, next_id, next_seq) VALUES(1, 2, 1)",
            [],
        )?;

        let root_exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)",
            [ROOT_CONVERSATION_ID.get()],
            |row| row.get(0),
        )?;
        if !root_exists {
            let root = ConversationRecord {
                id: ROOT_CONVERSATION_ID,
                parent: None,
                owner: None,
                created_at_ms: now_ms(),
            };
            transaction.execute(
                "INSERT INTO conversations(id, record) VALUES(?1, ?2)",
                params![ROOT_CONVERSATION_ID.get(), encode(&root)?],
            )?;
        }
        transaction.commit()?;

        let (changes, _) = watch::channel(0);

        Ok(Self(Arc::new(Inner {
            connection: Mutex::new(connection),
            _owner_lock: owner_lock,
            changes,
            #[cfg(test)]
            commits: std::sync::atomic::AtomicU64::new(0),
        })))
    }

    pub(crate) fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.0.changes.subscribe()
    }

    /// Return a stored conversation by its stable ID.
    pub fn conversation(&self, id: ConversationId) -> Result<Option<ConversationRecord>> {
        let connection = self.connection()?;
        let record = connection
            .query_row(
                "SELECT record FROM conversations WHERE id = ?1",
                [id.get()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        record.map(|record| decode(&record)).transpose()
    }

    /// Create a child conversation with optional transcript ancestry and task ownership.
    pub fn create_conversation(
        &self,
        parent: Option<ConversationParent>,
        owner: Option<ConversationOwner>,
    ) -> Result<ConversationRecord> {
        self.transaction(|transaction| {
            if let Some(parent) = &parent {
                ensure_conversation(transaction, parent.conversation_id)?;
                ensure_entry_in_conversation(transaction, parent.at, parent.conversation_id)?;
            }
            if let Some(owner) = &owner {
                ensure_conversation(transaction, owner.conversation_id)?;
                let task = load_task(transaction, owner.task_id)?;
                if task.conversation_id != owner.conversation_id {
                    bail!("conversation owner task belongs to another conversation");
                }
            }
            let id = ConversationId::from_raw(next_id(transaction)?);
            let record = ConversationRecord {
                id,
                parent,
                owner,
                created_at_ms: now_ms(),
            };
            transaction.execute(
                "INSERT INTO conversations(id, record) VALUES(?1, ?2)",
                params![id.get(), encode(&record)?],
            )?;
            Ok(record)
        })
    }

    /// Append one immutable transcript entry in its own atomic commit.
    pub fn append_entry(
        &self,
        conversation_id: ConversationId,
        draft: EntryDraft,
        by_task_id: Option<DurableTaskId>,
    ) -> Result<EntryRecord> {
        self.transaction(|transaction| {
            let seq = next_seq(transaction)?;
            append_entry_tx(transaction, conversation_id, draft, by_task_id, seq)
        })
    }

    pub(crate) fn reserve_entry_id(&self) -> Result<EntryId> {
        self.transaction(|transaction| Ok(EntryId::from_raw(next_id(transaction)?)))
    }

    pub(crate) fn reserve_task_id(&self) -> Result<DurableTaskId> {
        self.transaction(|transaction| Ok(DurableTaskId::from_raw(next_id(transaction)?)))
    }

    /// Read one conversation's entries in commit order.
    pub fn entries(&self, conversation_id: ConversationId) -> Result<Vec<EntryRecord>> {
        let connection = self.connection()?;
        let mut statement = connection
            .prepare("SELECT record FROM entries WHERE conversation_id = ?1 ORDER BY id")?;
        let rows = statement.query_map([conversation_id.get()], |row| row.get::<_, String>(0))?;
        rows.map(|row| decode(&row?)).collect()
    }

    /// Admit a submission. A repeated request ID in one conversation replays
    /// the original record only when its kind and payload match.
    pub fn admit_submission(&self, create: SubmissionCreate) -> Result<SubmissionRecord> {
        self.transaction(|transaction| {
            ensure_conversation(transaction, create.conversation_id)?;
            if let Some(request_id) = create.request_id.as_deref()
                && let Some(record) =
                    load_submission_by_request(transaction, create.conversation_id, request_id)?
            {
                ensure_submission_request_matches(&record, &create)?;
                return Ok(record);
            }

            let id = SubmissionId::from_raw(next_id(transaction)?);
            let status = if create.kind == SubmissionKind::Continue {
                SubmissionStatus::Placed
            } else {
                SubmissionStatus::Queued
            };
            let record = SubmissionRecord {
                id,
                conversation_id: create.conversation_id,
                kind: create.kind,
                status,
                request_id: create.request_id,
                payload: create.payload,
                entry: None,
                answer: None,
                reason: None,
                detail: None,
                task_id: None,
            };
            let seq = next_seq(transaction)?;
            insert_submission(transaction, &record, seq)?;
            Ok(record)
        })
    }

    /// Admit a submission and atomically place its entry and create its
    /// generation task. `request_id` retries return the original submission
    /// only when the kind, payload, and already placed entry draft match.
    ///
    /// Input submissions require an entry draft and a task definition;
    /// continuation submissions require a task definition but no entry;
    /// write submissions require an entry and complete without a task.
    pub(crate) fn admit_submission_with_execution<F>(
        &self,
        create: SubmissionCreate,
        placement: Option<EntryDraft>,
        task_definition: Option<(String, u32)>,
        abandon_on_restart: bool,
        initial_checkpoint: F,
    ) -> Result<SubmissionDispatch>
    where
        F: FnOnce(&Value) -> Result<Value>,
    {
        match create.kind {
            SubmissionKind::Input | SubmissionKind::Write if placement.is_none() => {
                bail!("input and write submissions require a transcript entry")
            }
            SubmissionKind::Continue if placement.is_some() => {
                bail!("continue submissions do not create transcript entries")
            }
            SubmissionKind::Input | SubmissionKind::Continue if task_definition.is_none() => {
                bail!("input and continue submissions require a generation task")
            }
            SubmissionKind::Write if task_definition.is_some() => {
                bail!("write submissions do not schedule generation")
            }
            _ => {}
        }

        self.transaction(|transaction| {
            ensure_conversation(transaction, create.conversation_id)?;
            let (mut submission, replayed) = if let Some(request_id) = create.request_id.as_deref()
            {
                match load_submission_by_request(transaction, create.conversation_id, request_id)? {
                    Some(record) => {
                        ensure_submission_request_matches(&record, &create)?;
                        if let (Some(entry_id), Some(draft)) = (record.entry, placement.as_ref()) {
                            let entry = load_entry(transaction, entry_id)?;
                            if !entry_matches_draft(&entry, draft) {
                                return Err(TaskRequestConflict {
                                    request_id: request_id.to_owned(),
                                }
                                .into());
                            }
                        }
                        (record, true)
                    }
                    None => (new_submission(transaction, create.clone())?, false),
                }
            } else {
                (new_submission(transaction, create.clone())?, false)
            };

            let mut placed_entry = None;
            if submission.status == SubmissionStatus::Queued {
                let draft = placement
                    .clone()
                    .context("queued submission has no transcript entry draft")?;
                let seq = next_seq(transaction)?;
                let entry =
                    append_entry_tx(transaction, submission.conversation_id, draft, None, seq)?;
                submission.entry = Some(entry.id);
                submission.status = if submission.kind == SubmissionKind::Write {
                    SubmissionStatus::Done
                } else {
                    SubmissionStatus::Placed
                };
                let seq = next_seq(transaction)?;
                update_submission(transaction, &submission, seq)?;
                placed_entry = Some(entry);
            } else if let Some(entry_id) = submission.entry {
                placed_entry = Some(load_entry(transaction, entry_id)?);
            }

            let mut scheduled_task = None;
            if matches!(
                submission.kind,
                SubmissionKind::Input | SubmissionKind::Continue
            ) && submission.status == SubmissionStatus::Placed
            {
                if let Some(task_id) = submission.task_id {
                    scheduled_task = Some(load_task(transaction, task_id)?);
                } else {
                    let (kind, version) = task_definition
                        .as_ref()
                        .context("placed submission has no generation task definition")?;
                    if kind.trim().is_empty() || *version == 0 {
                        bail!("generation task definition has an invalid kind or version");
                    }
                    let task_id = DurableTaskId::from_raw(next_id(transaction)?);
                    let task_input = serde_json::json!({ "submissionId": submission.id });
                    let checkpoint = initial_checkpoint(&task_input)?;
                    let task = TaskRecord {
                        id: task_id,
                        conversation_id: submission.conversation_id,
                        request_id: None,
                        kind: kind.clone(),
                        version: *version,
                        input: task_input,
                        state: TaskState::Pending {
                            checkpoint,
                            wake: None,
                        },
                        owner: None,
                        background: false,
                        abort_requested: false,
                        abort_reason: None,
                        abandon_on_restart: Some(abandon_on_restart),
                        started_at_ms: None,
                        ended_at_ms: None,
                        restarts: 0,
                        blocked_reason: None,
                        memos: Default::default(),
                    };
                    let seq = next_seq(transaction)?;
                    insert_task(transaction, &task, seq)?;
                    submission.task_id = Some(task_id);
                    let seq = next_seq(transaction)?;
                    update_submission(transaction, &submission, seq)?;
                    scheduled_task = Some(task);
                }
            } else if let Some(task_id) = submission.task_id {
                scheduled_task = Some(load_task(transaction, task_id)?);
            }

            let entry = if let Some(entry) = placed_entry {
                Some(entry)
            } else if let Some(entry_id) = submission.entry {
                Some(load_entry(transaction, entry_id)?)
            } else {
                None
            };
            Ok(SubmissionDispatch {
                submission,
                entry,
                task: scheduled_task,
                replayed,
            })
        })
    }

    /// Find an admitted request by its conversation-scoped idempotency key.
    pub fn submission_by_request(
        &self,
        conversation_id: ConversationId,
        request_id: &str,
    ) -> Result<Option<SubmissionRecord>> {
        let connection = self.connection()?;
        let record = connection
            .query_row(
                "SELECT record FROM submissions WHERE conversation_id = ?1 AND request_id = ?2",
                params![conversation_id.get(), request_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        record.map(|record| decode(&record)).transpose()
    }

    /// Read a durable submission by ID.
    pub fn submission(&self, id: SubmissionId) -> Result<Option<SubmissionRecord>> {
        let connection = self.connection()?;
        let record = connection
            .query_row(
                "SELECT record FROM submissions WHERE id = ?1",
                [id.get()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        record.map(|record| decode(&record)).transpose()
    }

    /// Place queued input/write into the transcript and update its submission
    /// in the same transaction. Repeating placement returns the existing entry.
    pub fn place_submission(
        &self,
        id: SubmissionId,
        draft: EntryDraft,
        by_task_id: Option<DurableTaskId>,
    ) -> Result<EntryRecord> {
        self.transaction(|transaction| {
            let mut submission = load_submission(transaction, id)?;
            if matches!(
                submission.status,
                SubmissionStatus::Placed | SubmissionStatus::Done
            ) && let Some(entry_id) = submission.entry
            {
                return load_entry(transaction, entry_id);
            }
            if submission.status != SubmissionStatus::Queued {
                bail!("submission {} is not queued", submission.id);
            }
            if submission.kind == SubmissionKind::Continue {
                bail!("continue submissions do not create transcript entries");
            }
            let seq = next_seq(transaction)?;
            let entry = append_entry_tx(
                transaction,
                submission.conversation_id,
                draft,
                by_task_id,
                seq,
            )?;
            submission.entry = Some(entry.id);
            submission.status = if submission.kind == SubmissionKind::Write {
                SubmissionStatus::Done
            } else {
                SubmissionStatus::Placed
            };
            update_submission(transaction, &submission, seq)?;
            Ok(entry)
        })
    }

    /// Settle a placed input/continue, or withdraw any queued/placed submission.
    pub fn settle_submission(
        &self,
        id: SubmissionId,
        settlement: SubmissionSettlement,
    ) -> Result<SubmissionRecord> {
        self.transaction(|transaction| settle_submission_tx(transaction, id, settlement))
    }

    /// Create a pending task with its first durable checkpoint.
    pub fn create_task(&self, create: TaskCreate) -> Result<TaskRecord> {
        if create.kind.trim().is_empty() {
            bail!("task kind must not be empty");
        }
        if create.version == 0 {
            bail!("task definition version must be positive");
        }
        if create.owner.is_some() && create.background {
            bail!("task-owned tasks cannot be background tasks");
        }
        self.transaction(|transaction| {
            ensure_conversation(transaction, create.conversation_id)?;
            if let Some(request_id) = create.request_id.as_deref()
                && let Some(record) =
                    load_task_by_request(transaction, create.conversation_id, request_id)?
            {
                if task_create_matches(&record, &create) {
                    return Ok(record);
                }
                return Err(TaskRequestConflict {
                    request_id: request_id.to_owned(),
                }
                .into());
            }
            if let Some(owner_id) = create.owner {
                let owner = load_task(transaction, owner_id)?;
                if owner.conversation_id != create.conversation_id {
                    bail!("owned task must use its owner's conversation");
                }
            }
            let id = DurableTaskId::from_raw(next_id(transaction)?);
            let record = TaskRecord {
                id,
                conversation_id: create.conversation_id,
                request_id: create.request_id,
                kind: create.kind,
                version: create.version,
                input: create.input,
                state: TaskState::Pending {
                    checkpoint: create.initial_checkpoint,
                    wake: None,
                },
                owner: create.owner,
                background: create.background,
                abort_requested: false,
                abort_reason: None,
                abandon_on_restart: Some(create.abandon_on_restart),
                started_at_ms: None,
                ended_at_ms: None,
                restarts: 0,
                blocked_reason: None,
                memos: Default::default(),
            };
            let seq = next_seq(transaction)?;
            insert_task(transaction, &record, seq)?;
            Ok(record)
        })
    }

    /// Atomically claim one pending task and persist any prepared migration.
    pub(crate) fn claim_task(
        &self,
        expected: &TaskRecord,
        version: u32,
        input: Value,
        checkpoint: Value,
    ) -> Result<Option<TaskRecord>> {
        self.transaction(|transaction| {
            let mut task = load_task(transaction, expected.id)?;
            if task != *expected || task.state.status() != TaskStatus::Pending {
                return Ok(None);
            }
            if version == 0 || version < task.version {
                bail!("Durable task migration cannot lower or clear its version");
            }
            let wake = match &task.state {
                TaskState::Pending { wake, .. } => wake.clone(),
                _ => return Ok(None),
            };
            task.version = version;
            task.input = input;
            task.state = TaskState::Running { checkpoint, wake };
            task.blocked_reason = None;
            task.started_at_ms.get_or_insert_with(now_ms);
            let seq = next_seq(transaction)?;
            update_task(transaction, &task, seq)?;
            Ok(Some(task))
        })
    }

    /// Persist why a pending task could not be prepared. Cleared when claimed.
    pub(crate) fn set_task_blocked_reason(
        &self,
        id: DurableTaskId,
        reason: Option<&str>,
    ) -> Result<()> {
        self.transaction(|transaction| {
            let mut task = load_task(transaction, id)?;
            let reason = reason.map(str::to_owned);
            if task.blocked_reason == reason {
                return Ok(());
            }
            task.blocked_reason = reason;
            let seq = next_seq(transaction)?;
            update_task(transaction, &task, seq)
        })
    }

    /// Read one task record.
    pub fn task(&self, id: DurableTaskId) -> Result<Option<TaskRecord>> {
        let connection = self.connection()?;
        let record = connection
            .query_row(
                "SELECT record FROM tasks WHERE id = ?1",
                [id.get()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        record.map(|record| decode(&record)).transpose()
    }

    /// Find a task by its conversation-scoped idempotency key.
    pub fn task_by_request(
        &self,
        conversation_id: ConversationId,
        request_id: &str,
    ) -> Result<Option<TaskRecord>> {
        let connection = self.connection()?;
        let record = connection
            .query_row(
                "SELECT record FROM tasks
                 WHERE conversation_id = ?1 AND json_extract(record, '$.requestId') = ?2",
                params![conversation_id.get(), request_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        record.map(|record| decode(&record)).transpose()
    }

    /// Read or establish a task's first-writer-wins memo while it is running.
    pub(crate) fn task_memo(
        &self,
        id: DurableTaskId,
        name: &str,
        candidate: Option<Value>,
    ) -> Result<Option<Value>> {
        self.transaction(|transaction| {
            let mut task = load_task(transaction, id)?;
            if task.state.status() != TaskStatus::Running {
                bail!("Durable task {id} has no active invocation");
            }
            if candidate.is_some() && task.abort_requested {
                bail!("Durable task {id} is aborting and cannot change memos");
            }
            if let Some(value) = task.memos.get(name) {
                return Ok(Some(value.clone()));
            }
            let Some(candidate) = candidate else {
                return Ok(None);
            };
            task.memos.insert(name.to_owned(), candidate.clone());
            let seq = next_seq(transaction)?;
            update_task(transaction, &task, seq)?;
            Ok(Some(candidate))
        })
    }

    /// Deliver a JSON signal value to a live task. Signals are kept in the task's
    /// memo record so an early delivery survives until the task sleeps on its key.
    pub(crate) fn deliver_signal(
        &self,
        id: DurableTaskId,
        signal: &str,
        key: &str,
        version: u32,
        value: Value,
        now_ms: u64,
    ) -> Result<SignalDelivery> {
        if signal.is_empty() || signal.contains('/') || key.is_empty() || version == 0 {
            return Ok(SignalDelivery::Invalid);
        }
        self.transaction(|transaction| {
            let record = transaction
                .query_row(
                    "SELECT record FROM tasks WHERE id = ?1",
                    [id.get()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            let Some(record) = record else {
                return Ok(SignalDelivery::NotFound);
            };
            let mut task: TaskRecord = decode(&record)?;
            if task.abort_requested
                || matches!(
                    &task.state,
                    TaskState::Completing { .. } | TaskState::Terminal { .. }
                )
            {
                return Ok(SignalDelivery::Closed);
            }
            let memo_name = signal_memo_name(signal, key);
            if let Some(existing) = task.memos.get(&memo_name) {
                return Ok(
                    if existing.get("expired").and_then(Value::as_bool) == Some(true) {
                        SignalDelivery::Closed
                    } else {
                        SignalDelivery::Duplicate
                    },
                );
            }
            if let TaskState::Sleeping {
                until_ms: Some(deadline),
                signals,
                ..
            } = &task.state
                && *deadline <= now_ms
                && signals
                    .iter()
                    .any(|waiting| waiting.signal == signal && waiting.key == key)
            {
                task.memos
                    .insert(memo_name, serde_json::json!({ "expired": true }));
                let seq = next_seq(transaction)?;
                update_task(transaction, &task, seq)?;
                return Ok(SignalDelivery::Closed);
            }
            task.memos.insert(
                memo_name,
                serde_json::json!({ "version": version, "value": value }),
            );
            let seq = next_seq(transaction)?;
            update_task(transaction, &task, seq)?;
            Ok(SignalDelivery::Delivered)
        })
    }

    /// Read task records in creation order, optionally scoped to one conversation.
    pub fn tasks(&self, conversation_id: Option<ConversationId>) -> Result<Vec<TaskRecord>> {
        let connection = self.connection()?;
        let mut records = Vec::new();
        if let Some(conversation_id) = conversation_id {
            let mut statement = connection
                .prepare("SELECT record FROM tasks WHERE conversation_id = ?1 ORDER BY id")?;
            let rows =
                statement.query_map([conversation_id.get()], |row| row.get::<_, String>(0))?;
            for row in rows {
                records.push(decode(&row?)?);
            }
        } else {
            let mut statement = connection.prepare("SELECT record FROM tasks ORDER BY id")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                records.push(decode(&row?)?);
            }
        }
        Ok(records)
    }

    /// Persist a task's next checkpoint, wait, sleep, or terminal outcome.
    /// Terminal parents remain `completing` until all owned child tasks settle.
    pub fn commit_task_state(&self, id: DurableTaskId, next: TaskState) -> Result<TaskRecord> {
        self.commit_task_phase(id, next, Vec::new(), Vec::new(), Vec::new())
    }

    /// Park an aborted invocation until its ordinary owned children settle.
    /// The parent resumes as pending and runs its abort handler afterward.
    pub(crate) fn park_aborted_task_for_children(
        &self,
        id: DurableTaskId,
    ) -> Result<Option<TaskRecord>> {
        self.transaction(|transaction| {
            let mut task = load_task(transaction, id)?;
            if task.state.status() != TaskStatus::Running || !task.abort_requested {
                return Ok(None);
            }
            let children = load_tasks_tx(transaction, Some(task.conversation_id))?
                .into_iter()
                .filter(|child| {
                    child.owner == Some(id) && !child.background && !child.state.is_terminal()
                })
                .map(|child| child.id)
                .collect::<Vec<_>>();
            if children.is_empty() {
                return Ok(None);
            }
            let checkpoint = task
                .state
                .checkpoint()
                .cloned()
                .context("running Durable task has no checkpoint")?;
            task.state = TaskState::Waiting {
                checkpoint,
                on: children,
                policy: JoinPolicy::AllSettled,
            };
            let seq = next_seq(transaction)?;
            update_task(transaction, &task, seq)?;
            Ok(Some(task))
        })
    }

    /// Persist a task's next checkpoint, its staged transcript entries, child
    /// tasks, and submission settlements in one SQLite transaction.
    ///
    /// The database uses `PRAGMA synchronous=FULL`, so the commit is fsynced
    /// before this returns and one phase costs one durable commit. A crash
    /// before the commit loses the checkpoint and every entry staged in that
    /// phase together; a crash after it recovers all of them together. That
    /// trade-off is why entries are staged through `TaskRuntime::append_entry`
    /// and committed here instead of being appended individually: a partially
    /// applied phase could pair a checkpoint with only some of the transcript
    /// entries that produced it.
    pub(crate) fn commit_task_phase(
        &self,
        id: DurableTaskId,
        next: TaskState,
        entries: Vec<EntryRecord>,
        children: Vec<TaskRecord>,
        submission_settlements: Vec<(SubmissionId, SubmissionSettlement)>,
    ) -> Result<TaskRecord> {
        self.transaction(|transaction| {
            let mut task = load_task(transaction, id)?;
            if task.state.status() != TaskStatus::Running {
                bail!("task {id} has no active invocation to commit");
            }
            if task.abort_requested
                && !matches!(
                    &next,
                    TaskState::Terminal {
                        outcome: TaskOutcome::Aborted { .. }
                            | TaskOutcome::Faulted { .. }
                            | TaskOutcome::Orphaned { .. }
                    }
                )
            {
                bail!("task {id} has an abort request and must settle as aborted");
            }
            let seq = next_seq(transaction)?;
            let pending_entry_ids = entries.iter().map(|entry| entry.id).collect();
            let pending_task_ids = children.iter().map(|child| child.id).collect();
            for child in &children {
                if child.owner != Some(id)
                    || child.conversation_id != task.conversation_id
                    || child.state.status() != TaskStatus::Pending
                {
                    bail!("task phase created an invalid owned child task");
                }
                insert_task(transaction, child, seq)?;
            }
            for entry in &entries {
                validate_pending_entry(
                    transaction,
                    entry,
                    &pending_entry_ids,
                    &pending_task_ids,
                    task.id,
                    task.conversation_id,
                )?;
                transaction.execute(
                    "INSERT INTO entries(id, conversation_id, commit_seq, record) VALUES(?1, ?2, ?3, ?4)",
                    params![entry.id.get(), entry.conversation_id.get(), seq, encode(entry)?],
                )?;
            }
            let mut settled_submission_ids = std::collections::HashSet::new();
            for (submission_id, settlement) in submission_settlements {
                if !settled_submission_ids.insert(submission_id) {
                    bail!("task phase settled submission {submission_id} more than once");
                }
                let submission = load_submission(transaction, submission_id)?;
                if submission.conversation_id != task.conversation_id {
                    bail!("task phase settled a submission from another conversation");
                }
                settle_submission_tx(transaction, submission_id, settlement)?;
            }
            if let TaskState::Terminal { outcome } = &next {
                settle_generation_submission_tx(transaction, &task, outcome)?;
            }
            match &next {
                TaskState::Running { .. } => {}
                TaskState::Waiting { on, .. } => {
                    if on.is_empty() {
                        bail!("waiting task must name at least one dependency");
                    }
                    let mut unique = std::collections::HashSet::new();
                    for dependency in on {
                        if *dependency == id || !unique.insert(*dependency) {
                            bail!(
                                "task wait dependencies must be unique and cannot include itself"
                            );
                        }
                        let child = load_task(transaction, *dependency)?;
                        if child.conversation_id != task.conversation_id {
                            bail!("task wait dependency belongs to another conversation");
                        }
                    }
                }
                TaskState::Sleeping {
                    until_ms,
                    signals,
                    ..
                } => {
                    if until_ms.is_some_and(|deadline| deadline == 0) {
                        bail!("sleep deadline must be a positive timestamp");
                    }
                    if until_ms.is_none() && signals.is_empty() {
                        bail!("sleep must have a deadline or at least one signal key");
                    }
                    let mut unique = std::collections::HashSet::new();
                    for signal in signals {
                        validate_signal_key(signal)?;
                        if !unique.insert(signal) {
                            bail!("sleep signal keys must be unique");
                        }
                        if let Some(memo) = task.memos.get(&signal_memo_name(
                            &signal.signal,
                            &signal.key,
                        )) {
                            if memo.get("expired").and_then(Value::as_bool) == Some(true) {
                                bail!(
                                    "task {id} cannot sleep on expired signal {} key {}",
                                    signal.signal,
                                    signal.key
                                );
                            }
                            if memo.get("consumed").and_then(Value::as_bool) == Some(true) {
                                bail!(
                                    "task {id} cannot sleep on consumed signal {} key {}",
                                    signal.signal,
                                    signal.key
                                );
                            }
                        }
                    }
                }
                TaskState::Terminal { .. } => {}
                TaskState::Pending { .. } | TaskState::Completing { .. } => {
                    bail!("task invocation cannot directly commit pending or completing state");
                }
            }
            match next {
                TaskState::Terminal { outcome } => {
                    if !outcome.is_success() {
                        cascade_abort_owned_children(transaction, id, None, seq)?;
                    }
                    task.memos.clear();
                    task.state = if has_live_children(transaction, id)? {
                        TaskState::Completing { outcome }
                    } else {
                        task.ended_at_ms = Some(now_ms());
                        TaskState::Terminal { outcome }
                    };
                }
                state => task.state = state,
            }
            update_task(transaction, &task, seq)?;
            settle_completing_tasks(transaction, task.conversation_id, seq)?;
            load_task(transaction, id)
        })
    }

    /// Mark a task and its ordinary owned descendants for cooperative abort.
    /// Background conversation tasks are not included in an ancestor cascade.
    pub fn request_abort(&self, id: DurableTaskId) -> Result<usize> {
        self.transaction(|transaction| {
            let root = load_task(transaction, id)?;
            if root.state.is_terminal() {
                return Ok(0);
            }
            let seq = next_seq(transaction)?;
            cascade_abort(transaction, id, None, seq)
        })
    }

    /// Wake due sleeps and waits whose task dependencies now satisfy their join policy.
    pub fn wake_ready_tasks(&self, now_ms: u64) -> Result<usize> {
        self.transaction(|transaction| {
            let all = load_tasks_tx(transaction, None)?;
            let mut wake_records = Vec::new();
            let mut abort_ids = Vec::new();
            for task in &all {
                match &task.state {
                    TaskState::Sleeping { checkpoint, .. } => {
                        if let Some((wake, memos)) = sleeping_wake(task, now_ms)? {
                            wake_records.push((
                                task.id,
                                TaskState::Pending {
                                    checkpoint: checkpoint.clone(),
                                    wake: Some(wake),
                                },
                                Some(memos),
                            ));
                        }
                    }
                    TaskState::Waiting {
                        checkpoint,
                        on,
                        policy,
                    } => {
                        let mut ended = Vec::new();
                        let mut failed = Vec::new();
                        for dependency in on {
                            let child = load_task(transaction, *dependency)?;
                            if let TaskState::Terminal { outcome } = &child.state {
                                ended.push(child.id);
                                if !outcome.is_success() {
                                    failed.push(child.id);
                                }
                            }
                        }
                        let ready = match policy {
                            JoinPolicy::Any => !ended.is_empty(),
                            JoinPolicy::AllSettled => ended.len() == on.len(),
                            JoinPolicy::FailFast => !failed.is_empty() || ended.len() == on.len(),
                        };
                        if ready {
                            if *policy == JoinPolicy::FailFast && !failed.is_empty() {
                                abort_ids
                                    .extend(on.iter().copied().filter(|id| !ended.contains(id)));
                                wake_records.push((
                                    task.id,
                                    TaskState::Pending {
                                        checkpoint: checkpoint.clone(),
                                        wake: Some(ReplayWake::Tasks { ended: failed }),
                                    },
                                    None,
                                ));
                            } else {
                                wake_records.push((
                                    task.id,
                                    TaskState::Pending {
                                        checkpoint: checkpoint.clone(),
                                        wake: Some(ReplayWake::Tasks { ended }),
                                    },
                                    None,
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }

            if wake_records.is_empty() && abort_ids.is_empty() {
                return Ok(0);
            }
            let seq = next_seq(transaction)?;
            for dependency in abort_ids {
                cascade_abort(transaction, dependency, None, seq)?;
            }
            for (id, state, memos) in &wake_records {
                let mut task = load_task(transaction, *id)?;
                task.state = state.clone();
                if let Some(memos) = memos {
                    task.memos = memos.clone();
                }
                update_task(transaction, &task, seq)?;
            }
            settle_completing_tasks_all(transaction, seq)?;
            Ok(wake_records.len())
        })
    }

    /// Recover task invocations left by a process exit. Call before scheduling
    /// after startup; the store's owner lock ensures only one process can
    /// perform recovery or claim work at a time.
    pub fn recover_after_restart(&self, restart_limit: u32) -> Result<usize> {
        if restart_limit == 0 {
            bail!("task restart limit must be positive");
        }
        self.transaction(|transaction| {
            let tasks = load_tasks_tx(transaction, None)?;
            let seq = next_seq(transaction)?;
            let mut recovered = 0;
            let mut abort_roots = Vec::new();
            let mut failed_roots = Vec::new();
            for mut task in tasks {
                if task.state.is_terminal() {
                    continue;
                }
                let had_abort_mark = task.abort_requested;
                let abandon = task.abandon_on_restart == Some(true) && !had_abort_mark;
                match task.state.clone() {
                    TaskState::Running { checkpoint, wake } => {
                        task.restarts = task.restarts.saturating_add(1);
                        let exceeded_restart_limit = task.restarts >= restart_limit;
                        if exceeded_restart_limit {
                            let outcome = TaskOutcome::Faulted {
                                error: TaskOutcomeError {
                                    message: format!(
                                        "task exceeded the restart limit ({restart_limit})"
                                    ),
                                    detail: Some(serde_json::json!({
                                        "reason": "restart_limit"
                                    })),
                                },
                            };
                            settle_generation_submission_tx(transaction, &task, &outcome)?;
                            task.state = if has_live_children(transaction, task.id)? {
                                TaskState::Completing { outcome }
                            } else {
                                task.ended_at_ms = Some(now_ms());
                                TaskState::Terminal { outcome }
                            };
                            task.memos.clear();
                            failed_roots.push(task.id);
                        } else {
                            task.state = TaskState::Pending { checkpoint, wake };
                            if had_abort_mark || abandon {
                                abort_roots
                                    .push((task.id, if abandon { Some("restart") } else { None }));
                            }
                        }
                        update_task(transaction, &task, seq)?;
                        recovered += 1;
                    }
                    _ if had_abort_mark || abandon => {
                        abort_roots.push((task.id, if abandon { Some("restart") } else { None }));
                    }
                    _ => {}
                }
            }
            for (id, reason) in abort_roots {
                cascade_abort(transaction, id, reason, seq)?;
            }
            for id in failed_roots {
                cascade_abort_owned_children(transaction, id, None, seq)?;
            }
            settle_completing_tasks_all(transaction, seq)?;
            Ok(recovered)
        })
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.0
            .connection
            .lock()
            .map_err(|_| anyhow::anyhow!("Durable SQLite connection lock was poisoned"))
    }

    #[cfg(test)]
    fn committed_transactions(&self) -> u64 {
        self.0.commits.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn transaction<T>(&self, operation: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous_seq = read_next_seq(&transaction)?;
        let result = operation(&transaction)?;
        let next_seq = read_next_seq(&transaction)?;
        transaction.commit()?;
        #[cfg(test)]
        self.0
            .commits
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if next_seq != previous_seq {
            self.0
                .changes
                .send_modify(|revision| *revision = revision.wrapping_add(1));
        }
        Ok(result)
    }
}

/// Resolve relative and symbolic-link path aliases before deriving the process
/// owner lock. The database itself is still opened through the caller's path,
/// but those path aliases must contend on one lock file so restart recovery
/// cannot overlap a live owner.
fn canonical_database_path(path: &Path) -> Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let file_name = path.file_name().with_context(|| {
                format!("Durable database path has no file name: {}", path.display())
            })?;
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let canonical_parent = fs::canonicalize(parent).with_context(|| {
                format!(
                    "canonicalize Durable database directory {}",
                    parent.display()
                )
            })?;
            let candidate = canonical_parent.join(file_name);
            match fs::symlink_metadata(&candidate) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    let target = fs::read_link(&candidate).with_context(|| {
                        format!("read Durable database symlink {}", candidate.display())
                    })?;
                    let target = if target.is_absolute() {
                        target
                    } else {
                        canonical_parent.join(target)
                    };
                    canonical_database_path(&target)
                }
                Ok(_) => fs::canonicalize(&candidate).with_context(|| {
                    format!("canonicalize Durable database path {}", candidate.display())
                }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(candidate),
                Err(error) => Err(error).with_context(|| {
                    format!("inspect Durable database path {}", candidate.display())
                }),
            }
        }
        Err(error) => Err(error)
            .with_context(|| format!("canonicalize Durable database path {}", path.display())),
    }
}

fn read_next_seq(transaction: &Transaction<'_>) -> Result<i64> {
    transaction
        .query_row(
            "SELECT next_seq FROM durable_metadata WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .context("read Durable commit sequence")
}

fn append_entry_tx(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    draft: EntryDraft,
    by_task_id: Option<DurableTaskId>,
    seq: i64,
) -> Result<EntryRecord> {
    if draft.kind.trim().is_empty() {
        bail!("entry kind must not be empty");
    }
    ensure_conversation(transaction, conversation_id)?;
    if let Some(task_id) = by_task_id {
        let task = load_task(transaction, task_id)?;
        if task.conversation_id != conversation_id {
            bail!("entry task attribution belongs to another conversation");
        }
    }
    if let Some(EntryHead::Entry(head)) = draft.head {
        ensure_entry_in_conversation(transaction, head, conversation_id)?;
    }
    for edit in &draft.edits {
        ensure_entry_in_conversation(transaction, edit.target, conversation_id)?;
        if edit.action == crate::ContextEditAction::Replace && edit.messages.is_none() {
            bail!("replacement context edit must include messages");
        }
        if edit.action == crate::ContextEditAction::Omit && edit.messages.is_some() {
            bail!("omit context edit cannot include replacement messages");
        }
    }

    let id = EntryId::from_raw(next_id(transaction)?);
    let head = match draft.head {
        Some(EntryHead::Entry(head)) => Some(head),
        Some(EntryHead::SelfEntry) => Some(id),
        None => None,
    };
    let entry = EntryRecord {
        id,
        conversation_id,
        kind: draft.kind,
        model: draft.model,
        data: draft.data,
        head,
        edits: draft.edits,
        by_task_id,
    };
    transaction.execute(
        "INSERT INTO entries(id, conversation_id, commit_seq, record) VALUES(?1, ?2, ?3, ?4)",
        params![id.get(), conversation_id.get(), seq, encode(&entry)?],
    )?;
    Ok(entry)
}

fn validate_pending_entry(
    transaction: &Transaction<'_>,
    entry: &EntryRecord,
    pending_entry_ids: &std::collections::HashSet<EntryId>,
    pending_task_ids: &std::collections::HashSet<DurableTaskId>,
    owner_task_id: DurableTaskId,
    conversation_id: ConversationId,
) -> Result<()> {
    if entry.kind.trim().is_empty() || entry.conversation_id != conversation_id {
        bail!("task phase created an invalid transcript entry");
    }
    if let Some(task_id) = entry.by_task_id
        && task_id != owner_task_id
        && !pending_task_ids.contains(&task_id)
    {
        let task = load_task(transaction, task_id)?;
        if task.conversation_id != conversation_id {
            bail!("entry task attribution belongs to another conversation");
        }
    }
    if let Some(head) = entry.head
        && !pending_entry_ids.contains(&head)
    {
        ensure_entry_in_conversation(transaction, head, conversation_id)?;
    }
    for edit in &entry.edits {
        if !pending_entry_ids.contains(&edit.target) {
            ensure_entry_in_conversation(transaction, edit.target, conversation_id)?;
        }
        if edit.action == crate::ContextEditAction::Replace && edit.messages.is_none() {
            bail!("replacement context edit must include messages");
        }
        if edit.action == crate::ContextEditAction::Omit && edit.messages.is_some() {
            bail!("omit context edit cannot include replacement messages");
        }
    }
    Ok(())
}

fn insert_submission(
    transaction: &Transaction<'_>,
    record: &SubmissionRecord,
    seq: i64,
) -> Result<()> {
    transaction.execute(
        "INSERT INTO submissions(id, conversation_id, request_id, status, commit_seq, record)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            record.id.get(),
            record.conversation_id.get(),
            record.request_id,
            submission_status_str(record.status),
            seq,
            encode(record)?
        ],
    )?;
    Ok(())
}

fn new_submission(
    transaction: &Transaction<'_>,
    create: SubmissionCreate,
) -> Result<SubmissionRecord> {
    let id = SubmissionId::from_raw(next_id(transaction)?);
    let status = if create.kind == SubmissionKind::Continue {
        SubmissionStatus::Placed
    } else {
        SubmissionStatus::Queued
    };
    let record = SubmissionRecord {
        id,
        conversation_id: create.conversation_id,
        kind: create.kind,
        status,
        request_id: create.request_id,
        payload: create.payload,
        entry: None,
        answer: None,
        reason: None,
        detail: None,
        task_id: None,
    };
    let seq = next_seq(transaction)?;
    insert_submission(transaction, &record, seq)?;
    Ok(record)
}

fn ensure_submission_request_matches(
    existing: &SubmissionRecord,
    create: &SubmissionCreate,
) -> Result<()> {
    if existing.kind == create.kind && existing.payload == create.payload {
        return Ok(());
    }
    // Reusing a request ID with different content is the same conflict the
    // task-level request IDs report, so callers can map one error type.
    Err(TaskRequestConflict {
        request_id: create.request_id.clone().unwrap_or_default(),
    }
    .into())
}

fn entry_matches_draft(entry: &EntryRecord, draft: &EntryDraft) -> bool {
    let draft_head = match draft.head {
        Some(EntryHead::Entry(id)) => Some(id),
        Some(EntryHead::SelfEntry) => Some(entry.id),
        None => None,
    };
    entry.kind == draft.kind
        && entry.model == draft.model
        && entry.data == draft.data
        && entry.head == draft_head
        && entry.edits == draft.edits
}

fn settle_submission_tx(
    transaction: &Transaction<'_>,
    id: SubmissionId,
    settlement: SubmissionSettlement,
) -> Result<SubmissionRecord> {
    let mut submission = load_submission(transaction, id)?;
    if matches!(
        submission.status,
        SubmissionStatus::Done | SubmissionStatus::Unanswered
    ) {
        return Ok(submission);
    }
    match settlement {
        SubmissionSettlement::Done { answer } => {
            if submission.kind == SubmissionKind::Write
                || submission.status != SubmissionStatus::Placed
            {
                bail!("only a placed input or continue submission can be answered");
            }
            ensure_entry_in_conversation(transaction, answer, submission.conversation_id)?;
            submission.status = SubmissionStatus::Done;
            submission.answer = Some(answer);
            submission.reason = None;
            submission.detail = None;
        }
        SubmissionSettlement::Unanswered { reason, detail } => {
            if reason.is_empty() {
                bail!("unanswered submission reason must not be empty");
            }
            submission.status = SubmissionStatus::Unanswered;
            submission.answer = None;
            submission.reason = Some(reason);
            submission.detail = detail;
        }
    }
    let seq = next_seq(transaction)?;
    update_submission(transaction, &submission, seq)?;
    Ok(submission)
}

fn settle_generation_submission_tx(
    transaction: &Transaction<'_>,
    task: &TaskRecord,
    outcome: &TaskOutcome,
) -> Result<()> {
    if task.kind != GENERATION_TASK_KIND {
        return Ok(());
    }
    let Some(submission_id) = task
        .input
        .get("submissionId")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .map(SubmissionId::from_raw)
    else {
        return Ok(());
    };
    let Some(submission) = load_submission_optional(transaction, submission_id)? else {
        return Ok(());
    };
    if submission.task_id != Some(task.id)
        || submission.conversation_id != task.conversation_id
        || !matches!(
            submission.status,
            SubmissionStatus::Queued | SubmissionStatus::Placed
        )
    {
        return Ok(());
    }

    let reason = match outcome {
        TaskOutcome::Completed { .. } => "generation_completed_without_settlement",
        TaskOutcome::Failed { .. } => "generation_failed",
        TaskOutcome::Aborted { .. } => "generation_aborted",
        TaskOutcome::Orphaned { .. } => "generation_orphaned",
        TaskOutcome::Faulted { .. } => "generation_faulted",
    };
    settle_submission_tx(
        transaction,
        submission_id,
        SubmissionSettlement::Unanswered {
            reason: reason.to_owned(),
            detail: Some(serde_json::json!({ "taskOutcome": outcome })),
        },
    )?;
    Ok(())
}

fn update_submission(
    transaction: &Transaction<'_>,
    record: &SubmissionRecord,
    seq: i64,
) -> Result<()> {
    let changed = transaction.execute(
        "UPDATE submissions SET status = ?2, commit_seq = ?3, record = ?4 WHERE id = ?1",
        params![
            record.id.get(),
            submission_status_str(record.status),
            seq,
            encode(record)?
        ],
    )?;
    if changed != 1 {
        bail!("submission {} disappeared during update", record.id);
    }
    Ok(())
}

fn submission_status_str(status: SubmissionStatus) -> &'static str {
    match status {
        SubmissionStatus::Queued => "queued",
        SubmissionStatus::Placed => "placed",
        SubmissionStatus::Done => "done",
        SubmissionStatus::Unanswered => "unanswered",
    }
}

fn insert_task(transaction: &Transaction<'_>, task: &TaskRecord, seq: i64) -> Result<()> {
    transaction.execute(
        "INSERT INTO tasks(id, conversation_id, kind, status, abort_requested, background, owner_id, commit_seq, record)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            task.id.get(),
            task.conversation_id.get(),
            task.kind,
            task.state.status().as_str(),
            task.abort_requested,
            task.background,
            task.owner.map(DurableTaskId::get),
            seq,
            encode(task)?
        ],
    )?;
    Ok(())
}

fn update_task(transaction: &Transaction<'_>, task: &TaskRecord, seq: i64) -> Result<()> {
    let changed = transaction.execute(
        "UPDATE tasks
         SET conversation_id = ?2, kind = ?3, status = ?4, abort_requested = ?5,
             background = ?6, owner_id = ?7, commit_seq = ?8, record = ?9
         WHERE id = ?1",
        params![
            task.id.get(),
            task.conversation_id.get(),
            task.kind,
            task.state.status().as_str(),
            task.abort_requested,
            task.background,
            task.owner.map(DurableTaskId::get),
            seq,
            encode(task)?
        ],
    )?;
    if changed != 1 {
        bail!("task {} disappeared during update", task.id);
    }
    Ok(())
}

fn load_task(transaction: &Transaction<'_>, id: DurableTaskId) -> Result<TaskRecord> {
    let record = transaction
        .query_row(
            "SELECT record FROM tasks WHERE id = ?1",
            [id.get()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .with_context(|| format!("Durable task {id} does not exist"))?;
    decode(&record)
}

fn load_task_by_request(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    request_id: &str,
) -> Result<Option<TaskRecord>> {
    let record = transaction
        .query_row(
            "SELECT record FROM tasks
             WHERE conversation_id = ?1 AND json_extract(record, '$.requestId') = ?2",
            params![conversation_id.get(), request_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    record.map(|record| decode(&record)).transpose()
}

fn task_create_matches(record: &TaskRecord, create: &TaskCreate) -> bool {
    record.conversation_id == create.conversation_id
        && record.kind == create.kind
        && record.input == create.input
        && record.owner == create.owner
        && record.background == create.background
        && record.abandon_on_restart == Some(create.abandon_on_restart)
}

fn load_submission(transaction: &Transaction<'_>, id: SubmissionId) -> Result<SubmissionRecord> {
    load_submission_optional(transaction, id)?
        .with_context(|| format!("Durable submission {id} does not exist"))
}

fn load_submission_optional(
    transaction: &Transaction<'_>,
    id: SubmissionId,
) -> Result<Option<SubmissionRecord>> {
    let record = transaction
        .query_row(
            "SELECT record FROM submissions WHERE id = ?1",
            [id.get()],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    record.map(|record| decode(&record)).transpose()
}

fn load_submission_by_request(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    request_id: &str,
) -> Result<Option<SubmissionRecord>> {
    let record = transaction
        .query_row(
            "SELECT record FROM submissions WHERE conversation_id = ?1 AND request_id = ?2",
            params![conversation_id.get(), request_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    record.map(|record| decode(&record)).transpose()
}

fn load_entry(transaction: &Transaction<'_>, id: EntryId) -> Result<EntryRecord> {
    let record = transaction
        .query_row(
            "SELECT record FROM entries WHERE id = ?1",
            [id.get()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .with_context(|| format!("Durable entry {id} does not exist"))?;
    decode(&record)
}

fn load_tasks_tx(
    transaction: &Transaction<'_>,
    conversation_id: Option<ConversationId>,
) -> Result<Vec<TaskRecord>> {
    let mut tasks = Vec::new();
    if let Some(conversation_id) = conversation_id {
        let mut statement = transaction
            .prepare("SELECT record FROM tasks WHERE conversation_id = ?1 ORDER BY id")?;
        let rows = statement.query_map([conversation_id.get()], |row| row.get::<_, String>(0))?;
        for row in rows {
            tasks.push(decode(&row?)?);
        }
    } else {
        let mut statement = transaction.prepare("SELECT record FROM tasks ORDER BY id")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            tasks.push(decode(&row?)?);
        }
    }
    Ok(tasks)
}

fn ensure_conversation(transaction: &Transaction<'_>, id: ConversationId) -> Result<()> {
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)",
        [id.get()],
        |row| row.get(0),
    )?;
    if !exists {
        bail!("Durable conversation {id} does not exist");
    }
    Ok(())
}

fn ensure_entry_in_conversation(
    transaction: &Transaction<'_>,
    entry_id: EntryId,
    conversation_id: ConversationId,
) -> Result<()> {
    let owner = transaction
        .query_row(
            "SELECT conversation_id FROM entries WHERE id = ?1",
            [entry_id.get()],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .with_context(|| format!("Durable entry {entry_id} does not exist"))?;
    if owner != conversation_id.get() {
        bail!("Durable entry {entry_id} belongs to another conversation");
    }
    Ok(())
}

fn next_id(transaction: &Transaction<'_>) -> Result<i64> {
    let current: i64 = transaction.query_row(
        "SELECT next_id FROM durable_metadata WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    let next = current
        .checked_add(1)
        .context("Durable ID space is exhausted")?;
    transaction.execute(
        "UPDATE durable_metadata SET next_id = ?1 WHERE singleton = 1",
        [next],
    )?;
    Ok(current)
}

fn next_seq(transaction: &Transaction<'_>) -> Result<i64> {
    let current: i64 = transaction.query_row(
        "SELECT next_seq FROM durable_metadata WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    let next = current
        .checked_add(1)
        .context("Durable commit sequence space is exhausted")?;
    transaction.execute(
        "UPDATE durable_metadata SET next_seq = ?1 WHERE singleton = 1",
        [next],
    )?;
    Ok(current)
}

fn has_live_children(transaction: &Transaction<'_>, id: DurableTaskId) -> Result<bool> {
    transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE owner_id = ?1 AND background = 0 AND status <> 'terminal')",
            [id.get()],
            |row| row.get(0),
        )
        .context("check live Durable child tasks")
}

fn settle_completing_tasks_all(transaction: &Transaction<'_>, seq: i64) -> Result<()> {
    let conversations = transaction
        .prepare("SELECT DISTINCT conversation_id FROM tasks WHERE status = 'completing'")?
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for conversation_id in conversations {
        settle_completing_tasks(transaction, ConversationId::from_raw(conversation_id), seq)?;
    }
    Ok(())
}

fn settle_completing_tasks(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    seq: i64,
) -> Result<()> {
    loop {
        let tasks = load_tasks_tx(transaction, Some(conversation_id))?;
        let mut settled = false;
        for mut task in tasks {
            let TaskState::Completing { outcome } = task.state.clone() else {
                continue;
            };
            if has_live_children(transaction, task.id)? {
                continue;
            }
            task.state = TaskState::Terminal { outcome };
            task.ended_at_ms = Some(now_ms());
            update_task(transaction, &task, seq)?;
            settled = true;
        }
        if !settled {
            break;
        }
    }
    Ok(())
}

fn validate_signal_key(signal: &SignalKey) -> Result<()> {
    if signal.signal.is_empty() || signal.signal.contains('/') || signal.key.is_empty() {
        bail!("signal name must be non-empty and contain no slash; signal key must be non-empty");
    }
    Ok(())
}

fn sleeping_wake(
    task: &TaskRecord,
    now_ms: u64,
) -> Result<Option<(ReplayWake, std::collections::BTreeMap<String, Value>)>> {
    let TaskState::Sleeping {
        until_ms, signals, ..
    } = &task.state
    else {
        return Ok(None);
    };

    let mut memos = task.memos.clone();
    for signal in signals {
        let name = signal_memo_name(&signal.signal, &signal.key);
        let Some(memo) = memos.get(&name) else {
            continue;
        };
        if memo.get("expired").and_then(Value::as_bool) == Some(true)
            || memo.get("consumed").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let version = memo
            .get("version")
            .and_then(Value::as_u64)
            .context("stored Durable signal has no version")?;
        if version == 0 || version > u32::MAX as u64 || memo.get("value").is_none() {
            bail!("stored Durable signal has an invalid version or value");
        }
        let mut consumed = memo.clone();
        consumed
            .as_object_mut()
            .context("stored Durable signal is not an object")?
            .insert("consumed".to_owned(), Value::Bool(true));
        memos.insert(name, consumed);
        return Ok(Some((
            ReplayWake::Signal {
                signal: signal.signal.clone(),
                key: signal.key.clone(),
            },
            memos,
        )));
    }

    if !until_ms.is_some_and(|deadline| deadline <= now_ms) {
        return Ok(None);
    }
    if signals.is_empty() {
        return Ok(Some((ReplayWake::Time, memos)));
    }
    for signal in signals {
        let name = signal_memo_name(&signal.signal, &signal.key);
        memos
            .entry(name)
            .or_insert_with(|| serde_json::json!({ "expired": true }));
    }
    Ok(Some((ReplayWake::Expired, memos)))
}

fn cascade_abort(
    transaction: &Transaction<'_>,
    root: DurableTaskId,
    abort_reason: Option<&str>,
    seq: i64,
) -> Result<usize> {
    let tasks = load_tasks_tx(transaction, None)?;
    cascade_abort_from(transaction, &tasks, vec![root], abort_reason, seq)
}

fn cascade_abort_owned_children(
    transaction: &Transaction<'_>,
    owner: DurableTaskId,
    abort_reason: Option<&str>,
    seq: i64,
) -> Result<usize> {
    let tasks = load_tasks_tx(transaction, None)?;
    let children = tasks
        .iter()
        .filter(|task| task.owner == Some(owner) && !task.background && !task.state.is_terminal())
        .map(|task| task.id)
        .collect();
    cascade_abort_from(transaction, &tasks, children, abort_reason, seq)
}

fn cascade_abort_from(
    transaction: &Transaction<'_>,
    tasks: &[TaskRecord],
    roots: Vec<DurableTaskId>,
    abort_reason: Option<&str>,
    seq: i64,
) -> Result<usize> {
    let mut pending = roots;
    let mut seen = std::collections::HashSet::new();
    let mut changed = 0;
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(mut task) = tasks.iter().find(|task| task.id == id).cloned() else {
            bail!("Durable task {id} does not exist");
        };
        if !task.state.is_terminal() {
            let mut should_update = false;
            if !task.abort_requested {
                task.abort_requested = true;
                if let Some(reason) = abort_reason {
                    task.abort_reason = Some(reason.to_owned());
                }
                changed += 1;
                should_update = true;
            }
            task.state = match task.state {
                TaskState::Waiting { checkpoint, .. } | TaskState::Sleeping { checkpoint, .. } => {
                    should_update = true;
                    TaskState::Pending {
                        checkpoint,
                        wake: None,
                    }
                }
                state => state,
            };
            if should_update {
                update_task(transaction, &task, seq)?;
            }
        }
        for child in tasks.iter().filter(|child| child.owner == Some(id)) {
            if !child.background && !child.state.is_terminal() {
                pending.push(child.id);
            }
        }
    }
    Ok(changed)
}

fn encode(value: &impl Serialize) -> Result<String> {
    serde_json::to_string(value).context("serialize Durable record")
}

fn decode<T: DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).context("decode Durable record")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_durable_task_phase_commits_every_staged_entry_in_one_transaction() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let store =
            DurableStore::open(directory.path().join("durable.sqlite")).expect("open store");
        let conversation = store
            .create_conversation(None, None)
            .expect("create conversation");
        let pending = store
            .create_task(TaskCreate {
                conversation_id: conversation.id,
                request_id: None,
                kind: "test.phase".to_owned(),
                version: 1,
                input: serde_json::json!({}),
                initial_checkpoint: serde_json::json!({"step": 0}),
                owner: None,
                background: false,
                abandon_on_restart: false,
            })
            .expect("create task");
        let running = store
            .claim_task(
                &pending,
                1,
                serde_json::json!({}),
                serde_json::json!({"step": 0}),
            )
            .expect("claim task")
            .expect("pending task was claimed");
        let first_id = store.reserve_entry_id().expect("reserve first entry");
        let second_id = store.reserve_entry_id().expect("reserve second entry");
        let entries = vec![
            EntryRecord {
                id: first_id,
                conversation_id: conversation.id,
                kind: "message".to_owned(),
                model: None,
                data: Some(serde_json::json!({"type": "user", "payload": "one"})),
                head: None,
                edits: Vec::new(),
                by_task_id: Some(running.id),
            },
            EntryRecord {
                id: second_id,
                conversation_id: conversation.id,
                kind: "message".to_owned(),
                model: None,
                data: Some(serde_json::json!({"type": "assistant", "payload": "two"})),
                head: Some(first_id),
                edits: Vec::new(),
                by_task_id: Some(running.id),
            },
        ];
        let next = TaskState::Running {
            checkpoint: serde_json::json!({"step": 1}),
            wake: None,
        };

        let before = store.committed_transactions();
        let committed = store
            .commit_task_phase(running.id, next.clone(), entries, Vec::new(), Vec::new())
            .expect("commit the task phase");

        assert_eq!(
            store.committed_transactions() - before,
            1,
            "one task phase must commit its entries and checkpoint in one transaction"
        );
        assert_eq!(committed.state, next);
        assert_eq!(
            store
                .entries(conversation.id)
                .expect("read entries")
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![first_id, second_id]
        );
    }
}
