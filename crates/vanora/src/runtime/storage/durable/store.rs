use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, Params, Transaction, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::sync::watch;

use crate::runtime::storage::durable::types::signal_memo_name;
use crate::runtime::storage::durable::{
    ConversationId, ConversationOwner, ConversationParent, ConversationRecord, DurableTaskId,
    EntryDraft, EntryHead, EntryId, EntryRecord, GENERATION_TASK_KIND, JoinPolicy,
    ROOT_CONVERSATION_ID, ReplayWake, SignalDelivery, SignalKey, SubmissionCreate,
    SubmissionDispatch, SubmissionId, SubmissionKind, SubmissionRecord, SubmissionSettlement,
    SubmissionStatus, TaskCreate, TaskOutcome, TaskOutcomeError, TaskRecord, TaskRequestConflict,
    TaskState, TaskStatus,
};

const SCHEMA_VERSION: i64 = crate::runtime::storage::durable::DURABLE_SCHEMA_VERSION as i64;
/// IDs reserved per write of `durable_metadata.next_id`. A restart skips the
/// unused rest of the block, so IDs stay unique and increasing but not dense.
const ID_BLOCK_SIZE: i64 = 32;
/// The hot paths reuse a few dozen distinct statements; rusqlite's default
/// cache of 16 would keep evicting and re-preparing them.
const STATEMENT_CACHE_CAPACITY: usize = 64;
/// Version 2 added `tasks.wake_at_ms` and moved memos out of task records into
/// `task_memos`. The tables below are the current shape; `open` migrates an
/// older database in place before creating `SCHEMA_INDEX_SQL`.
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
CREATE INDEX IF NOT EXISTS entries_by_commit ON entries(conversation_id, commit_seq, id);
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
    record TEXT NOT NULL CHECK (json_valid(record)),
    wake_at_ms INTEGER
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
CREATE TABLE IF NOT EXISTS task_memos (
    task_id INTEGER NOT NULL REFERENCES tasks(id),
    name TEXT NOT NULL,
    value TEXT NOT NULL CHECK (json_valid(value)),
    PRIMARY KEY (task_id, name)
) WITHOUT ROWID;
"#;
/// Indexes over columns that a version 1 database gains during migration.
const SCHEMA_INDEX_SQL: &str = r#"
CREATE INDEX IF NOT EXISTS tasks_by_wake ON tasks(wake_at_ms) WHERE wake_at_ms IS NOT NULL;
"#;

/// Selects the sleeping and waiting tasks a wake pass must inspect. A sleeper
/// qualifies once its deadline passes or once it holds any signal memo, which
/// covers every sleeper `sleeping_wake` can wake. Signal memo names start with
/// `pi.signal.`, and `/` sorts directly after `.`, so the name range below is
/// exactly that prefix.
const WAKE_CANDIDATES_SQL: &str = "SELECT record, id FROM tasks WHERE status = 'waiting'
     UNION ALL
     SELECT record, id FROM tasks
     WHERE status = 'sleeping'
       AND (wake_at_ms <= ?1
            OR EXISTS (SELECT 1 FROM task_memos
                       WHERE task_memos.task_id = tasks.id
                         AND task_memos.name >= 'pi.signal.'
                         AND task_memos.name < 'pi.signal/'))
     ORDER BY id";

/// A task's ordinary (non-background) live children, in creation order.
const OWNED_LIVE_CHILDREN_SQL: &str = "SELECT id FROM tasks
     WHERE owner_id = ?1 AND background = 0 AND status <> 'terminal'
     ORDER BY id";

/// A task plus its ordinary live descendants.
const ABORT_TREE_SQL: &str = "WITH RECURSIVE tree(id) AS (
         SELECT ?1
         UNION
         SELECT child.id FROM tasks AS child JOIN tree ON child.owner_id = tree.id
         WHERE child.background = 0 AND child.status <> 'terminal'
     )
     SELECT id FROM tree";

/// A task's ordinary live children plus their ordinary live descendants.
const OWNED_ABORT_TREE_SQL: &str = "WITH RECURSIVE tree(id) AS (
         SELECT id FROM tasks
         WHERE owner_id = ?1 AND background = 0 AND status <> 'terminal'
         UNION
         SELECT child.id FROM tasks AS child JOIN tree ON child.owner_id = tree.id
         WHERE child.background = 0 AND child.status <> 'terminal'
     )
     SELECT id FROM tree";

/// Completing tasks whose ordinary owned children have all settled.
const SETTLEABLE_COMPLETING_SQL: &str = "SELECT record FROM tasks AS parent
     WHERE parent.status = 'completing'
       AND (?1 IS NULL OR parent.conversation_id = ?1)
       AND NOT EXISTS (
           SELECT 1 FROM tasks AS child
           WHERE child.owner_id = parent.id AND child.background = 0
             AND child.status <> 'terminal')
     ORDER BY parent.id";

/// Durable IDs already reserved in `durable_metadata.next_id` but not yet
/// handed out.
///
/// Every ID comes from this one in-memory block, whether a transaction
/// allocates it or a running task stages a record before its phase commits,
/// so IDs keep increasing in allocation order and transcript order stays the
/// order entries were created. Handing out an ID from the block costs no
/// write; reserving a new block costs one, inside whatever transaction needs
/// it. A block is only used after the transaction that reserved it commits,
/// so a crash can skip IDs but never reissue one.
#[derive(Clone, Copy, Debug, Default)]
struct IdReservation {
    next: i64,
    end: i64,
}

impl IdReservation {
    fn take(&mut self) -> Option<i64> {
        if self.next < self.end {
            let id = self.next;
            self.next += 1;
            Some(id)
        } else {
            None
        }
    }
}

struct Db {
    connection: Connection,
    ids: IdReservation,
}

struct OwnerLock(File);

impl Drop for OwnerLock {
    fn drop(&mut self) {
        // A child spawned while the store was open may still hold the file descriptor.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

struct Inner {
    // Rust drops these fields in declaration order, closing SQLite before unlocking.
    db: Mutex<Db>,
    _owner_lock: OwnerLock,
    changes: watch::Sender<u64>,
    active: Mutex<HashMap<DurableTaskId, watch::Sender<bool>>>,
    // Test-only count of committed transactions. It pins that one task phase
    // commits its checkpoint and every staged entry in a single commit.
    #[cfg(test)]
    commits: std::sync::atomic::AtomicU64,
}

/// SQLite-backed Durable state. A store takes an exclusive process lock for
/// its lifetime; clients in one process should share clones of this handle.
#[derive(Clone)]
pub struct DurableStore(Arc<Inner>);

pub(crate) struct ActiveTaskGuard {
    store: DurableStore,
    id: DurableTaskId,
    sender: watch::Sender<bool>,
}

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        let mut active = self
            .store
            .0
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A newly woken invocation may already have replaced this one.
        if active
            .get(&self.id)
            .is_some_and(|current| current.same_channel(&self.sender))
        {
            active.remove(&self.id);
        }
    }
}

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
        let owner_lock = OwnerLock(owner_lock);

        let mut connection = Connection::open(path)
            .with_context(|| format!("open Durable SQLite database {}", path.display()))?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
        )?;
        connection.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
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
        if version < 1 {
            bail!("no migration is available for Durable schema version {version}");
        }
        // Checked on every open rather than only for version 1, so a database
        // whose first open stopped before recording its version still gains
        // the column.
        ensure_task_wake_column(&transaction)?;
        if version < 2 {
            move_record_memos_to_table(&transaction)?;
            transaction.execute(
                "UPDATE durable_schema SET version = 2 WHERE singleton = 1",
                [],
            )?;
        }
        transaction.execute_batch(SCHEMA_INDEX_SQL)?;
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
            db: Mutex::new(Db {
                connection,
                ids: IdReservation::default(),
            }),
            _owner_lock: owner_lock,
            changes,
            active: Mutex::default(),
            #[cfg(test)]
            commits: std::sync::atomic::AtomicU64::new(0),
        })))
    }

    pub(crate) fn register_invocation(
        &self,
        id: DurableTaskId,
        sender: watch::Sender<bool>,
    ) -> ActiveTaskGuard {
        self.0
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, sender.clone());
        ActiveTaskGuard {
            store: self.clone(),
            id,
            sender,
        }
    }

    fn signal_aborts(&self, affected: &[DurableTaskId]) {
        if affected.is_empty() {
            return;
        }
        let active = self
            .0
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for id in affected {
            if let Some(sender) = active.get(id) {
                sender.send_replace(true);
            }
        }
    }

    pub(crate) fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.0.changes.subscribe()
    }

    /// Return a stored conversation by its stable ID.
    pub fn conversation(&self, id: ConversationId) -> Result<Option<ConversationRecord>> {
        let db = self.db()?;
        let record = db
            .connection
            .prepare_cached("SELECT record FROM conversations WHERE id = ?1")?
            .query_row([id.get()], |row| row.get::<_, String>(0))
            .optional()?;
        record.map(|record| decode(&record)).transpose()
    }

    /// Create a child conversation with optional transcript ancestry and task ownership.
    pub fn create_conversation(
        &self,
        parent: Option<ConversationParent>,
        owner: Option<ConversationOwner>,
    ) -> Result<ConversationRecord> {
        self.transaction_with_ids(|transaction, ids| {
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
            let id = ConversationId::from_raw(next_id(transaction, ids)?);
            let record = ConversationRecord {
                id,
                parent,
                owner,
                created_at_ms: now_ms(),
            };
            transaction
                .prepare_cached("INSERT INTO conversations(id, record) VALUES(?1, ?2)")?
                .execute(params![id.get(), encode(&record)?])?;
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
        self.transaction_with_ids(|transaction, ids| {
            let seq = next_seq(transaction)?;
            append_entry_tx(transaction, ids, conversation_id, draft, by_task_id, seq)
        })
    }

    /// Hand out the ID of an entry a running task stages before its phase
    /// commits. This usually comes from the reserved block without touching
    /// SQLite, so staging does not add commits to a phase.
    pub(crate) fn reserve_entry_id(&self) -> Result<EntryId> {
        self.reserve_id().map(EntryId::from_raw)
    }

    /// Hand out the ID of a child task staged before its phase commits.
    pub(crate) fn reserve_task_id(&self) -> Result<DurableTaskId> {
        self.reserve_id().map(DurableTaskId::from_raw)
    }

    fn reserve_id(&self) -> Result<i64> {
        let reserved = self.db()?.ids.take();
        if let Some(id) = reserved {
            return Ok(id);
        }
        // The block is used up: reserving the next one is its own commit.
        self.transaction_with_ids(next_id)
    }

    /// Read one conversation's entries in commit order.
    pub fn entries(&self, conversation_id: ConversationId) -> Result<Vec<EntryRecord>> {
        let db = self.db()?;
        load_entries(
            &db.connection,
            "SELECT record FROM entries WHERE conversation_id = ?1 ORDER BY commit_seq, id",
            [conversation_id.get()],
        )
    }

    /// Read up to `limit` entries of one conversation that follow the
    /// exclusive `after` cursor, in commit order. This is a keyset read over
    /// the commit sequence and entry ID. A slow phase may commit an ID it
    /// reserved before entries that are already visible to a reader.
    pub fn entries_page(
        &self,
        conversation_id: ConversationId,
        after: Option<EntryId>,
        limit: usize,
    ) -> Result<Vec<EntryRecord>> {
        let db = self.db()?;
        load_entries(
            &db.connection,
            "SELECT record FROM entries WHERE conversation_id = ?1 AND (commit_seq, id) > (
                 CASE WHEN ?2 IS NULL THEN 0 ELSE (
                     SELECT commit_seq FROM entries WHERE conversation_id = ?1 AND id = ?2
                 ) END, COALESCE(?2, 0)
             ) ORDER BY commit_seq, id LIMIT ?3",
            params![
                conversation_id.get(),
                after.map(EntryId::get),
                sql_limit(limit)
            ],
        )
    }

    /// Read the ID-ordered transcript used by clients that require increasing numeric cursors.
    pub fn entries_page_by_id(
        &self,
        conversation_id: ConversationId,
        after: Option<EntryId>,
        limit: usize,
    ) -> Result<Vec<EntryRecord>> {
        let db = self.db()?;
        load_entries(
            &db.connection,
            "SELECT record FROM entries WHERE conversation_id = ?1 AND id > ?2 ORDER BY id LIMIT ?3",
            params![
                conversation_id.get(),
                after.map_or(0, EntryId::get),
                sql_limit(limit)
            ],
        )
    }

    /// Read one transcript entry by its stable ID.
    pub fn entry(&self, id: EntryId) -> Result<Option<EntryRecord>> {
        let db = self.db()?;
        load_entry_optional(&db.connection, id)
    }

    /// Whether `id` names an entry of `conversation_id`, without decoding it.
    pub fn entry_in_conversation(
        &self,
        conversation_id: ConversationId,
        id: EntryId,
    ) -> Result<bool> {
        let db = self.db()?;
        let exists = db
            .connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM entries WHERE id = ?1 AND conversation_id = ?2)",
            )?
            .query_row(params![id.get(), conversation_id.get()], |row| row.get(0))
            .context("check Durable entry conversation")?;
        Ok(exists)
    }

    /// Admit a submission. A repeated request ID in one conversation replays
    /// the original record only when its kind and payload match.
    pub fn admit_submission(&self, create: SubmissionCreate) -> Result<SubmissionRecord> {
        self.transaction_with_ids(|transaction, ids| {
            ensure_conversation(transaction, create.conversation_id)?;
            if let Some(request_id) = create.request_id.as_deref()
                && let Some(record) =
                    load_submission_by_request(transaction, create.conversation_id, request_id)?
            {
                ensure_submission_request_matches(&record, &create)?;
                return Ok(record);
            }

            let id = SubmissionId::from_raw(next_id(transaction, ids)?);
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

        self.transaction_with_ids(|transaction, ids| {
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
                    None => (new_submission(transaction, ids, create.clone())?, false),
                }
            } else {
                (new_submission(transaction, ids, create.clone())?, false)
            };

            let mut placed_entry = None;
            if submission.status == SubmissionStatus::Queued {
                let draft = placement
                    .clone()
                    .context("queued submission has no transcript entry draft")?;
                let seq = next_seq(transaction)?;
                let entry = append_entry_tx(
                    transaction,
                    ids,
                    submission.conversation_id,
                    draft,
                    None,
                    seq,
                )?;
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
                    scheduled_task = Some(load_task_with_memos(transaction, task_id)?);
                } else {
                    let (kind, version) = task_definition
                        .as_ref()
                        .context("placed submission has no generation task definition")?;
                    if kind.trim().is_empty() || *version == 0 {
                        bail!("generation task definition has an invalid kind or version");
                    }
                    let task_id = DurableTaskId::from_raw(next_id(transaction, ids)?);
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
                scheduled_task = Some(load_task_with_memos(transaction, task_id)?);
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
        let db = self.db()?;
        load_submission_by_request(&db.connection, conversation_id, request_id)
    }

    /// Read a durable submission by ID.
    pub fn submission(&self, id: SubmissionId) -> Result<Option<SubmissionRecord>> {
        let db = self.db()?;
        load_submission_optional(&db.connection, id)
    }

    /// Place queued input/write into the transcript and update its submission
    /// in the same transaction. Repeating placement returns the existing entry.
    pub fn place_submission(
        &self,
        id: SubmissionId,
        draft: EntryDraft,
        by_task_id: Option<DurableTaskId>,
    ) -> Result<EntryRecord> {
        self.transaction_with_ids(|transaction, ids| {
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
                ids,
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
        self.transaction_with_ids(|transaction, ids| {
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
            let id = DurableTaskId::from_raw(next_id(transaction, ids)?);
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

    /// Read one task record, including its memos.
    pub fn task(&self, id: DurableTaskId) -> Result<Option<TaskRecord>> {
        let db = self.db()?;
        let Some(mut task) = load_task_optional(&db.connection, id)? else {
            return Ok(None);
        };
        attach_memos(&db.connection, std::slice::from_mut(&mut task))?;
        Ok(Some(task))
    }

    /// Find a task by its conversation-scoped idempotency key.
    pub fn task_by_request(
        &self,
        conversation_id: ConversationId,
        request_id: &str,
    ) -> Result<Option<TaskRecord>> {
        let db = self.db()?;
        load_task_by_request(&db.connection, conversation_id, request_id)
    }

    /// Read or establish a task's first-writer-wins memo while it is running.
    ///
    /// Memos live in `task_memos` keyed by task and name, so storing one
    /// writes one row instead of re-encoding the task record and every
    /// earlier memo with it.
    pub(crate) fn task_memo(
        &self,
        id: DurableTaskId,
        name: &str,
        candidate: Option<Value>,
    ) -> Result<Option<Value>> {
        let Some(candidate) = candidate else {
            // A read changes nothing, so it skips the write transaction. The
            // connection mutex keeps the two queries consistent with writers.
            let db = self.db()?;
            ensure_task_memo_access(&db.connection, id, false)?;
            return load_task_memo(&db.connection, id, name);
        };
        self.transaction(|transaction| {
            ensure_task_memo_access(transaction, id, true)?;
            if let Some(value) = load_task_memo(transaction, id, name)? {
                return Ok(Some(value));
            }
            let seq = next_seq(transaction)?;
            put_task_memo(transaction, id, name, &candidate)?;
            touch_task(transaction, id, seq)?;
            Ok(Some(candidate))
        })
    }

    /// Deliver a JSON signal value to a live task. Signals are kept in the task's
    /// memos so an early delivery survives until the task sleeps on its key.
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
            let Some(task) = load_task_optional(transaction, id)? else {
                return Ok(SignalDelivery::NotFound);
            };
            if task.abort_requested
                || matches!(
                    &task.state,
                    TaskState::Completing { .. } | TaskState::Terminal { .. }
                )
            {
                return Ok(SignalDelivery::Closed);
            }
            let memo_name = signal_memo_name(signal, key);
            if let Some(existing) = load_task_memo(transaction, id, &memo_name)? {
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
                let seq = next_seq(transaction)?;
                put_task_memo(
                    transaction,
                    id,
                    &memo_name,
                    &serde_json::json!({ "expired": true }),
                )?;
                touch_task(transaction, id, seq)?;
                return Ok(SignalDelivery::Closed);
            }
            let seq = next_seq(transaction)?;
            put_task_memo(
                transaction,
                id,
                &memo_name,
                &serde_json::json!({ "version": version, "value": value }),
            )?;
            touch_task(transaction, id, seq)?;
            Ok(SignalDelivery::Delivered)
        })
    }

    /// Read task records in creation order, optionally scoped to one conversation.
    pub fn tasks(&self, conversation_id: Option<ConversationId>) -> Result<Vec<TaskRecord>> {
        let db = self.db()?;
        let mut tasks = match conversation_id {
            Some(conversation_id) => load_tasks(
                &db.connection,
                "SELECT record FROM tasks WHERE conversation_id = ?1 ORDER BY id",
                [conversation_id.get()],
            )?,
            None => load_tasks(&db.connection, "SELECT record FROM tasks ORDER BY id", [])?,
        };
        attach_memos(&db.connection, &mut tasks)?;
        Ok(tasks)
    }

    /// Read up to `limit` tasks created after the exclusive `after` cursor, in
    /// creation order. Task IDs only grow, so this keyset read pages the same
    /// list `tasks(None)` returns.
    pub fn tasks_page(
        &self,
        after: Option<DurableTaskId>,
        limit: usize,
    ) -> Result<Vec<TaskRecord>> {
        let db = self.db()?;
        let mut tasks = load_tasks(
            &db.connection,
            "SELECT record FROM tasks WHERE id > ?1 ORDER BY id LIMIT ?2",
            params![after.map_or(0, DurableTaskId::get), sql_limit(limit)],
        )?;
        attach_memos(&db.connection, &mut tasks)?;
        Ok(tasks)
    }

    /// Live tasks directly owned by `owner`, in creation order.
    pub(crate) fn owned_live_tasks(&self, owner: DurableTaskId) -> Result<Vec<TaskRecord>> {
        let db = self.db()?;
        let mut tasks = load_tasks(
            &db.connection,
            "SELECT record FROM tasks WHERE owner_id = ?1 AND status <> 'terminal' ORDER BY id",
            [owner.get()],
        )?;
        attach_memos(&db.connection, &mut tasks)?;
        Ok(tasks)
    }

    /// A page of pending tasks in creation order, read through the status index.
    ///
    /// The records omit memos: the scheduler only claims them, and a claim
    /// compares against a record loaded the same way.
    pub(crate) fn pending_tasks(
        &self,
        after: Option<DurableTaskId>,
        limit: usize,
    ) -> Result<Vec<TaskRecord>> {
        let db = self.db()?;
        load_tasks(
            &db.connection,
            "SELECT record FROM tasks WHERE status = 'pending' AND id > ?1 ORDER BY id LIMIT ?2",
            params![after.map_or(0, DurableTaskId::get), sql_limit(limit)],
        )
    }

    /// The earliest deadline of any sleeping task, from the `tasks_by_wake` index.
    pub(crate) fn next_wake_deadline(&self) -> Result<Option<u64>> {
        let db = self.db()?;
        let deadline: Option<i64> = db
            .connection
            .prepare_cached("SELECT MIN(wake_at_ms) FROM tasks WHERE wake_at_ms IS NOT NULL")?
            .query_row([], |row| row.get(0))?;
        Ok(deadline.map(|deadline| u64::try_from(deadline).unwrap_or_default()))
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
            let children = task_ids(transaction, OWNED_LIVE_CHILDREN_SQL, id)?;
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
        let mut affected = Vec::new();
        let committed = self.transaction(|transaction| {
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
                insert_entry(transaction, entry, seq)?;
            }
            let mut settled_submission_ids = HashSet::new();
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
                    let mut unique = HashSet::new();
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
                    until_ms, signals, ..
                } => {
                    if until_ms.is_some_and(|deadline| deadline == 0) {
                        bail!("sleep deadline must be a positive timestamp");
                    }
                    if until_ms.is_none() && signals.is_empty() {
                        bail!("sleep must have a deadline or at least one signal key");
                    }
                    let mut unique = HashSet::new();
                    for signal in signals {
                        validate_signal_key(signal)?;
                        if !unique.insert(signal) {
                            bail!("sleep signal keys must be unique");
                        }
                        if let Some(memo) = load_task_memo(
                            transaction,
                            id,
                            &signal_memo_name(&signal.signal, &signal.key),
                        )? {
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
                        affected = cascade_abort_owned_children(transaction, id, None, seq)?;
                    }
                    clear_task_memos(transaction, id)?;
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
            settle_completing_tasks(transaction, Some(task.conversation_id), seq)?;
            load_task_with_memos(transaction, id)
        })?;
        self.signal_aborts(&affected);
        Ok(committed)
    }

    /// Mark a task and its ordinary owned descendants for cooperative abort.
    /// Background conversation tasks are not included in an ancestor cascade.
    pub fn request_abort(&self, id: DurableTaskId) -> Result<usize> {
        let (changed, affected) = self.request_abort_tree(id)?;
        self.signal_aborts(&affected);
        Ok(changed)
    }

    /// Mark a task and its ordinary live descendants for abort, and return
    /// how many marks changed together with the IDs of that whole task tree,
    /// so the scheduler can signal any of them that are running.
    fn request_abort_tree(&self, id: DurableTaskId) -> Result<(usize, Vec<DurableTaskId>)> {
        self.transaction(|transaction| {
            let root = load_task(transaction, id)?;
            let tree = task_ids(transaction, ABORT_TREE_SQL, id)?;
            if root.state.is_terminal() {
                return Ok((0, tree));
            }
            let seq = next_seq(transaction)?;
            let changed = abort_tasks(transaction, &tree, None, seq)?;
            Ok((changed, tree))
        })
    }

    /// Wake due sleeps and waits whose task dependencies now satisfy their join policy.
    ///
    /// Only waiting tasks and sleepers that can be due are read, and a wait
    /// checks just the status of the tasks it depends on.
    pub fn wake_ready_tasks(&self, now_ms: u64) -> Result<usize> {
        let mut affected = Vec::new();
        let woken = self.transaction(|transaction| {
            let candidates = load_tasks(transaction, WAKE_CANDIDATES_SQL, [sql_time(now_ms)])?;
            let mut wake_records = Vec::new();
            let mut abort_ids = Vec::new();
            for task in &candidates {
                match &task.state {
                    TaskState::Sleeping { checkpoint, .. } => {
                        if let Some((wake, memos)) = sleeping_wake(transaction, task, now_ms)? {
                            wake_records.push((
                                task.id,
                                TaskState::Pending {
                                    checkpoint: checkpoint.clone(),
                                    wake: Some(wake),
                                },
                                memos,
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
                            if let Some(succeeded) = dependency_outcome(transaction, *dependency)? {
                                ended.push(*dependency);
                                if !succeeded {
                                    failed.push(*dependency);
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
                                    WakeMemos::default(),
                                ));
                            } else {
                                wake_records.push((
                                    task.id,
                                    TaskState::Pending {
                                        checkpoint: checkpoint.clone(),
                                        wake: Some(ReplayWake::Tasks { ended }),
                                    },
                                    WakeMemos::default(),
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
                affected.extend(cascade_abort(transaction, dependency, None, seq)?);
            }
            let woken = wake_records.len();
            for (id, state, memos) in wake_records {
                let mut task = load_task(transaction, id)?;
                task.state = state;
                update_task(transaction, &task, seq)?;
                memos.apply(transaction, id)?;
            }
            settle_completing_tasks(transaction, None, seq)?;
            Ok(woken)
        })?;
        self.signal_aborts(&affected);
        Ok(woken)
    }

    /// Recover task invocations left by a process exit. Call before scheduling
    /// after startup; the store's owner lock ensures only one process can
    /// perform recovery or claim work at a time.
    pub fn recover_after_restart(&self, restart_limit: u32) -> Result<usize> {
        if restart_limit == 0 {
            bail!("task restart limit must be positive");
        }
        self.transaction(|transaction| {
            let tasks = load_tasks(
                transaction,
                "SELECT record FROM tasks WHERE status <> 'terminal' ORDER BY id",
                [],
            )?;
            let seq = next_seq(transaction)?;
            let mut recovered = 0;
            let mut abort_roots = Vec::new();
            let mut failed_roots = Vec::new();
            for mut task in tasks {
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
                            clear_task_memos(transaction, task.id)?;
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
            settle_completing_tasks(transaction, None, seq)?;
            Ok(recovered)
        })
    }

    /// Run synchronous store work on Tokio's blocking pool.
    ///
    /// Store calls hold the connection mutex while SQLite reads and fsyncs, so
    /// async callers go through here instead of blocking a runtime worker.
    /// Each caller awaits one call before issuing the next, which keeps every
    /// caller's store operations in program order.
    pub(crate) async fn blocking<T, F>(&self, operation: F) -> Result<T>
    where
        F: FnOnce(&DurableStore) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let store = self.clone();
        tokio::task::spawn_blocking(move || operation(&store))
            .await
            .context("join Durable store operation")?
    }

    fn db(&self) -> Result<MutexGuard<'_, Db>> {
        self.0
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Durable SQLite connection lock was poisoned"))
    }

    #[cfg(test)]
    fn committed_transactions(&self) -> u64 {
        self.0.commits.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn transaction<T>(&self, operation: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        self.transaction_with_ids(|transaction, _ids| operation(transaction))
    }

    /// Run `operation` in one IMMEDIATE transaction with access to the ID
    /// reservation, which only this connection's mutex guards.
    fn transaction_with_ids<T>(
        &self,
        operation: impl FnOnce(&Transaction<'_>, &mut IdReservation) -> Result<T>,
    ) -> Result<T> {
        let mut db = self.db()?;
        let Db { connection, ids } = &mut *db;
        let before = *ids;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let staged = read_next_seq(&transaction).and_then(|previous_seq| {
            let result = operation(&transaction, ids)?;
            Ok((previous_seq, result, read_next_seq(&transaction)?))
        });
        let (previous_seq, result, next_seq) = match staged {
            Ok(staged) => staged,
            Err(error) => {
                // Dropping the transaction rolls it back, so every ID it
                // handed out or reserved is unused and can be handed out again.
                *ids = before;
                return Err(error);
            }
        };
        if let Err(error) = transaction.commit() {
            // A failed commit may or may not have reached the disk. Keep the
            // high-water mark so no ID this transaction used is issued twice.
            ids.next = ids.end;
            return Err(error.into());
        }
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

/// Add `tasks.wake_at_ms` to a database created before it existed and fill it
/// from the sleeping tasks' stored deadlines.
fn ensure_task_wake_column(transaction: &Transaction<'_>) -> Result<()> {
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tasks') WHERE name = 'wake_at_ms')",
        [],
        |row| row.get(0),
    )?;
    if exists {
        return Ok(());
    }
    // `TaskState` renames its variants but not their fields, so the stored
    // deadline is `until_ms`. CAST clamps an out-of-range value to an integer.
    transaction.execute_batch(
        "ALTER TABLE tasks ADD COLUMN wake_at_ms INTEGER;
         UPDATE tasks
         SET wake_at_ms = CAST(json_extract(record, '$.state.until_ms') AS INTEGER)
         WHERE status = 'sleeping' AND json_extract(record, '$.state.until_ms') IS NOT NULL;",
    )?;
    Ok(())
}

/// Move memos that version 1 kept inside task records into `task_memos`, and
/// rewrite those records without them. Only live tasks carry memos, so this
/// touches few rows.
fn move_record_memos_to_table(transaction: &Transaction<'_>) -> Result<()> {
    let mut statement = transaction.prepare(
        "SELECT id, record FROM tasks WHERE json_extract(record, '$.memos') IS NOT NULL",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, record) in rows {
        let mut task: TaskRecord = decode(&record)?;
        for (name, value) in std::mem::take(&mut task.memos) {
            transaction.execute(
                "INSERT OR REPLACE INTO task_memos(task_id, name, value) VALUES(?1, ?2, ?3)",
                params![id, name, encode(&value)?],
            )?;
        }
        transaction.execute(
            "UPDATE tasks SET record = ?2 WHERE id = ?1",
            params![id, encode(&task)?],
        )?;
    }
    Ok(())
}

fn read_next_seq(transaction: &Transaction<'_>) -> Result<i64> {
    transaction
        .prepare_cached("SELECT next_seq FROM durable_metadata WHERE singleton = 1")?
        .query_row([], |row| row.get(0))
        .context("read Durable commit sequence")
}

/// Convert a page size for a SQL `LIMIT`.
fn sql_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

/// Convert a millisecond timestamp for comparison with stored deadlines.
fn sql_time(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}

fn append_entry_tx(
    transaction: &Transaction<'_>,
    ids: &mut IdReservation,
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
        if edit.action == crate::runtime::storage::durable::ContextEditAction::Replace
            && edit.messages.is_none()
        {
            bail!("replacement context edit must include messages");
        }
        if edit.action == crate::runtime::storage::durable::ContextEditAction::Omit
            && edit.messages.is_some()
        {
            bail!("omit context edit cannot include replacement messages");
        }
    }

    let id = EntryId::from_raw(next_id(transaction, ids)?);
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
    insert_entry(transaction, &entry, seq)?;
    Ok(entry)
}

fn insert_entry(transaction: &Transaction<'_>, entry: &EntryRecord, seq: i64) -> Result<()> {
    transaction
        .prepare_cached(
            "INSERT INTO entries(id, conversation_id, commit_seq, record) VALUES(?1, ?2, ?3, ?4)",
        )?
        .execute(params![
            entry.id.get(),
            entry.conversation_id.get(),
            seq,
            encode(entry)?
        ])?;
    Ok(())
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
        if edit.action == crate::runtime::storage::durable::ContextEditAction::Replace
            && edit.messages.is_none()
        {
            bail!("replacement context edit must include messages");
        }
        if edit.action == crate::runtime::storage::durable::ContextEditAction::Omit
            && edit.messages.is_some()
        {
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
    transaction
        .prepare_cached(
            "INSERT INTO submissions(id, conversation_id, request_id, status, commit_seq, record)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        )?
        .execute(params![
            record.id.get(),
            record.conversation_id.get(),
            record.request_id,
            submission_status_str(record.status),
            seq,
            encode(record)?
        ])?;
    Ok(())
}

fn new_submission(
    transaction: &Transaction<'_>,
    ids: &mut IdReservation,
    create: SubmissionCreate,
) -> Result<SubmissionRecord> {
    let id = SubmissionId::from_raw(next_id(transaction, ids)?);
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
    let changed = transaction
        .prepare_cached(
            "UPDATE submissions SET status = ?2, commit_seq = ?3, record = ?4 WHERE id = ?1",
        )?
        .execute(params![
            record.id.get(),
            submission_status_str(record.status),
            seq,
            encode(record)?
        ])?;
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
    let record = encode_task(task)?;
    transaction
        .prepare_cached(
            "INSERT INTO tasks(id, conversation_id, kind, status, abort_requested, background, owner_id, commit_seq, wake_at_ms, record)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?
        .execute(params![
            task.id.get(),
            task.conversation_id.get(),
            task.kind,
            task.state.status().as_str(),
            task.abort_requested,
            task.background,
            task.owner.map(DurableTaskId::get),
            seq,
            task_wake_at_ms(&task.state),
            record
        ])?;
    Ok(())
}

fn update_task(transaction: &Transaction<'_>, task: &TaskRecord, seq: i64) -> Result<()> {
    let record = encode_task(task)?;
    let changed = transaction
        .prepare_cached(
            "UPDATE tasks
             SET conversation_id = ?2, kind = ?3, status = ?4, abort_requested = ?5,
                 background = ?6, owner_id = ?7, commit_seq = ?8, wake_at_ms = ?9, record = ?10
             WHERE id = ?1",
        )?
        .execute(params![
            task.id.get(),
            task.conversation_id.get(),
            task.kind,
            task.state.status().as_str(),
            task.abort_requested,
            task.background,
            task.owner.map(DurableTaskId::get),
            seq,
            task_wake_at_ms(&task.state),
            record
        ])?;
    if changed != 1 {
        bail!("task {} disappeared during update", task.id);
    }
    Ok(())
}

/// Encode a task record for the `tasks` table.
fn encode_task(task: &TaskRecord) -> Result<String> {
    // Memos live in `task_memos`. A record that carried them would hold a
    // second copy that goes stale, so internal records are always loaded and
    // written without them.
    if !task.memos.is_empty() {
        bail!("Durable task {} record must not carry memos", task.id);
    }
    encode(task)
}

/// The deadline column kept in step with a task's state, so the scheduler can
/// find due and upcoming sleeps through an index instead of decoding records.
fn task_wake_at_ms(state: &TaskState) -> Option<i64> {
    match state {
        TaskState::Sleeping {
            until_ms: Some(deadline),
            ..
        } => Some(sql_time(*deadline)),
        _ => None,
    }
}

/// Mark a task row as changed at `seq` without rewriting its record, for
/// writes that only touch its memos.
fn touch_task(transaction: &Transaction<'_>, id: DurableTaskId, seq: i64) -> Result<()> {
    transaction
        .prepare_cached("UPDATE tasks SET commit_seq = ?2 WHERE id = ?1")?
        .execute(params![id.get(), seq])?;
    Ok(())
}

/// Load a task record without its memos. Records written by this version
/// never contain memos; see `encode_task`.
fn load_task_optional(connection: &Connection, id: DurableTaskId) -> Result<Option<TaskRecord>> {
    let record = connection
        .prepare_cached("SELECT record FROM tasks WHERE id = ?1")?
        .query_row([id.get()], |row| row.get::<_, String>(0))
        .optional()?;
    record.map(|record| decode(&record)).transpose()
}

fn load_task(connection: &Connection, id: DurableTaskId) -> Result<TaskRecord> {
    load_task_optional(connection, id)?.with_context(|| format!("Durable task {id} does not exist"))
}

/// Load a task record as callers outside the store see it, memos included.
fn load_task_with_memos(connection: &Connection, id: DurableTaskId) -> Result<TaskRecord> {
    let mut task = load_task(connection, id)?;
    attach_memos(connection, std::slice::from_mut(&mut task))?;
    Ok(task)
}

/// Load task records (without memos) from a query whose first column is the record.
fn load_tasks<P: Params>(connection: &Connection, sql: &str, params: P) -> Result<Vec<TaskRecord>> {
    let mut statement = connection.prepare_cached(sql)?;
    let rows = statement
        .query_map(params, |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.iter().map(|record| decode(record)).collect()
}

/// Fill in the memos of `tasks` from `task_memos` with one range read.
fn attach_memos(connection: &Connection, tasks: &mut [TaskRecord]) -> Result<()> {
    let (Some(low), Some(high)) = (
        tasks.iter().map(|task| task.id.get()).min(),
        tasks.iter().map(|task| task.id.get()).max(),
    ) else {
        return Ok(());
    };
    let positions = tasks
        .iter()
        .enumerate()
        .map(|(position, task)| (task.id.get(), position))
        .collect::<HashMap<_, _>>();
    let mut statement = connection.prepare_cached(
        "SELECT task_id, name, value FROM task_memos WHERE task_id BETWEEN ?1 AND ?2",
    )?;
    let rows = statement.query_map([low, high], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (task_id, name, value) = row?;
        if let Some(&position) = positions.get(&task_id) {
            tasks[position].memos.insert(name, decode(&value)?);
        }
    }
    Ok(())
}

/// Check that a running invocation may read, or with `writing` change, a memo.
fn ensure_task_memo_access(
    connection: &Connection,
    id: DurableTaskId,
    writing: bool,
) -> Result<()> {
    let (status, abort_requested) = connection
        .prepare_cached("SELECT status, abort_requested FROM tasks WHERE id = ?1")?
        .query_row([id.get()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
        })
        .optional()?
        .with_context(|| format!("Durable task {id} does not exist"))?;
    if status != TaskStatus::Running.as_str() {
        bail!("Durable task {id} has no active invocation");
    }
    if writing && abort_requested {
        return Err(crate::runtime::storage::durable::TaskAborting { task_id: id }.into());
    }
    Ok(())
}

fn load_task_memo(connection: &Connection, id: DurableTaskId, name: &str) -> Result<Option<Value>> {
    let value = connection
        .prepare_cached("SELECT value FROM task_memos WHERE task_id = ?1 AND name = ?2")?
        .query_row(params![id.get(), name], |row| row.get::<_, String>(0))
        .optional()?;
    value.map(|value| decode(&value)).transpose()
}

fn put_task_memo(
    transaction: &Transaction<'_>,
    id: DurableTaskId,
    name: &str,
    value: &Value,
) -> Result<()> {
    transaction
        .prepare_cached(
            "INSERT INTO task_memos(task_id, name, value) VALUES(?1, ?2, ?3)
             ON CONFLICT(task_id, name) DO UPDATE SET value = excluded.value",
        )?
        .execute(params![id.get(), name, encode(value)?])?;
    Ok(())
}

fn clear_task_memos(transaction: &Transaction<'_>, id: DurableTaskId) -> Result<()> {
    transaction
        .prepare_cached("DELETE FROM task_memos WHERE task_id = ?1")?
        .execute([id.get()])?;
    Ok(())
}

fn load_task_by_request(
    connection: &Connection,
    conversation_id: ConversationId,
    request_id: &str,
) -> Result<Option<TaskRecord>> {
    let record = connection
        .prepare_cached(
            "SELECT record FROM tasks
             WHERE conversation_id = ?1 AND json_extract(record, '$.requestId') = ?2",
        )?
        .query_row(params![conversation_id.get(), request_id], |row| {
            row.get::<_, String>(0)
        })
        .optional()?;
    let Some(record) = record else {
        return Ok(None);
    };
    let mut task: TaskRecord = decode(&record)?;
    attach_memos(connection, std::slice::from_mut(&mut task))?;
    Ok(Some(task))
}

fn task_create_matches(record: &TaskRecord, create: &TaskCreate) -> bool {
    record.conversation_id == create.conversation_id
        && record.kind == create.kind
        && record.input == create.input
        && record.owner == create.owner
        && record.background == create.background
        && record.abandon_on_restart == Some(create.abandon_on_restart)
}

fn load_submission(connection: &Connection, id: SubmissionId) -> Result<SubmissionRecord> {
    load_submission_optional(connection, id)?
        .with_context(|| format!("Durable submission {id} does not exist"))
}

fn load_submission_optional(
    connection: &Connection,
    id: SubmissionId,
) -> Result<Option<SubmissionRecord>> {
    let record = connection
        .prepare_cached("SELECT record FROM submissions WHERE id = ?1")?
        .query_row([id.get()], |row| row.get::<_, String>(0))
        .optional()?;
    record.map(|record| decode(&record)).transpose()
}

fn load_submission_by_request(
    connection: &Connection,
    conversation_id: ConversationId,
    request_id: &str,
) -> Result<Option<SubmissionRecord>> {
    let record = connection
        .prepare_cached(
            "SELECT record FROM submissions WHERE conversation_id = ?1 AND request_id = ?2",
        )?
        .query_row(params![conversation_id.get(), request_id], |row| {
            row.get::<_, String>(0)
        })
        .optional()?;
    record.map(|record| decode(&record)).transpose()
}

fn load_entry_optional(connection: &Connection, id: EntryId) -> Result<Option<EntryRecord>> {
    let record = connection
        .prepare_cached("SELECT record FROM entries WHERE id = ?1")?
        .query_row([id.get()], |row| row.get::<_, String>(0))
        .optional()?;
    record.map(|record| decode(&record)).transpose()
}

fn load_entry(connection: &Connection, id: EntryId) -> Result<EntryRecord> {
    load_entry_optional(connection, id)?
        .with_context(|| format!("Durable entry {id} does not exist"))
}

/// Load entry records from a query whose first column is the record.
fn load_entries<P: Params>(
    connection: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<EntryRecord>> {
    let mut statement = connection.prepare_cached(sql)?;
    let rows = statement
        .query_map(params, |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.iter().map(|record| decode(record)).collect()
}

fn ensure_conversation(connection: &Connection, id: ConversationId) -> Result<()> {
    let exists: bool = connection
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)")?
        .query_row([id.get()], |row| row.get(0))?;
    if !exists {
        bail!("Durable conversation {id} does not exist");
    }
    Ok(())
}

fn ensure_entry_in_conversation(
    connection: &Connection,
    entry_id: EntryId,
    conversation_id: ConversationId,
) -> Result<()> {
    let owner = connection
        .prepare_cached("SELECT conversation_id FROM entries WHERE id = ?1")?
        .query_row([entry_id.get()], |row| row.get::<_, i64>(0))
        .optional()?
        .with_context(|| format!("Durable entry {entry_id} does not exist"))?;
    if owner != conversation_id.get() {
        bail!("Durable entry {entry_id} belongs to another conversation");
    }
    Ok(())
}

/// Allocate the next Durable ID inside `transaction`, reserving a new block
/// in the same transaction when the current one is used up.
///
/// `transaction_with_ids` forgets a block reserved by a transaction that rolls
/// back, so IDs from it are only ever handed out after it committed.
fn next_id(transaction: &Transaction<'_>, ids: &mut IdReservation) -> Result<i64> {
    if let Some(id) = ids.take() {
        return Ok(id);
    }
    let persisted: i64 = transaction
        .prepare_cached("SELECT next_id FROM durable_metadata WHERE singleton = 1")?
        .query_row([], |row| row.get(0))?;
    // After a failed commit the persisted value can trail IDs this process
    // already used, so never start below the in-memory high-water mark.
    let start = persisted.max(ids.end);
    let end = start
        .checked_add(ID_BLOCK_SIZE)
        .context("Durable ID space is exhausted")?;
    transaction
        .prepare_cached("UPDATE durable_metadata SET next_id = ?1 WHERE singleton = 1")?
        .execute([end])?;
    *ids = IdReservation {
        next: start + 1,
        end,
    };
    Ok(start)
}

fn next_seq(transaction: &Transaction<'_>) -> Result<i64> {
    let current: i64 = transaction
        .prepare_cached("SELECT next_seq FROM durable_metadata WHERE singleton = 1")?
        .query_row([], |row| row.get(0))?;
    let next = current
        .checked_add(1)
        .context("Durable commit sequence space is exhausted")?;
    transaction
        .prepare_cached("UPDATE durable_metadata SET next_seq = ?1 WHERE singleton = 1")?
        .execute([next])?;
    Ok(current)
}

fn has_live_children(connection: &Connection, id: DurableTaskId) -> Result<bool> {
    let live = connection
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE owner_id = ?1 AND background = 0 AND status <> 'terminal')",
        )?
        .query_row([id.get()], |row| row.get(0))
        .context("check live Durable child tasks")?;
    Ok(live)
}

/// Settle completing tasks whose ordinary children have all settled, until
/// none remain; settling a child can release its completing parent. Only
/// completing rows are read, through the status index.
fn settle_completing_tasks(
    transaction: &Transaction<'_>,
    conversation_id: Option<ConversationId>,
    seq: i64,
) -> Result<()> {
    let conversation_id = conversation_id.map(ConversationId::get);
    loop {
        let ready = load_tasks(transaction, SETTLEABLE_COMPLETING_SQL, [conversation_id])?;
        if ready.is_empty() {
            return Ok(());
        }
        for mut task in ready {
            let TaskState::Completing { outcome } = task.state else {
                continue;
            };
            task.state = TaskState::Terminal { outcome };
            task.ended_at_ms = Some(now_ms());
            update_task(transaction, &task, seq)?;
        }
    }
}

/// Whether a wait dependency has settled and, if so, whether it succeeded.
/// Reads two columns instead of decoding a record that may carry a large
/// tool result.
fn dependency_outcome(connection: &Connection, id: DurableTaskId) -> Result<Option<bool>> {
    let (status, outcome) = connection
        .prepare_cached(
            "SELECT status, json_extract(record, '$.state.outcome.status') FROM tasks WHERE id = ?1",
        )?
        .query_row([id.get()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .optional()?
        .with_context(|| format!("Durable task {id} does not exist"))?;
    // `TaskOutcome` tags its variants with `status`; only `completed` succeeds.
    Ok((status == TaskStatus::Terminal.as_str()).then(|| outcome.as_deref() == Some("completed")))
}

/// Read the IDs of a recursive task-tree query.
fn task_ids(connection: &Connection, sql: &str, id: DurableTaskId) -> Result<Vec<DurableTaskId>> {
    let mut statement = connection.prepare_cached(sql)?;
    let ids = statement
        .query_map([id.get()], |row| row.get::<_, i64>(0))?
        .map(|row| row.map(DurableTaskId::from_raw))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

fn validate_signal_key(signal: &SignalKey) -> Result<()> {
    if signal.signal.is_empty() || signal.signal.contains('/') || signal.key.is_empty() {
        bail!("signal name must be non-empty and contain no slash; signal key must be non-empty");
    }
    Ok(())
}

/// Memo changes that go with waking a sleeper: a consumed signal replaces its
/// memo, while an expiry only fills signal keys that have no memo yet.
#[derive(Default)]
struct WakeMemos {
    consumed: Option<(String, Value)>,
    expired: Vec<String>,
}

impl WakeMemos {
    fn apply(self, transaction: &Transaction<'_>, id: DurableTaskId) -> Result<()> {
        if let Some((name, value)) = self.consumed {
            put_task_memo(transaction, id, &name, &value)?;
        }
        if !self.expired.is_empty() {
            let mut statement = transaction.prepare_cached(
                "INSERT OR IGNORE INTO task_memos(task_id, name, value) VALUES(?1, ?2, ?3)",
            )?;
            let expired = encode(&serde_json::json!({ "expired": true }))?;
            for name in &self.expired {
                statement.execute(params![id.get(), name, expired])?;
            }
        }
        Ok(())
    }
}

fn sleeping_wake(
    connection: &Connection,
    task: &TaskRecord,
    now_ms: u64,
) -> Result<Option<(ReplayWake, WakeMemos)>> {
    let TaskState::Sleeping {
        until_ms, signals, ..
    } = &task.state
    else {
        return Ok(None);
    };

    for signal in signals {
        let name = signal_memo_name(&signal.signal, &signal.key);
        let Some(memo) = load_task_memo(connection, task.id, &name)? else {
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
        let mut consumed = memo;
        consumed
            .as_object_mut()
            .context("stored Durable signal is not an object")?
            .insert("consumed".to_owned(), Value::Bool(true));
        return Ok(Some((
            ReplayWake::Signal {
                signal: signal.signal.clone(),
                key: signal.key.clone(),
            },
            WakeMemos {
                consumed: Some((name, consumed)),
                expired: Vec::new(),
            },
        )));
    }

    if !until_ms.is_some_and(|deadline| deadline <= now_ms) {
        return Ok(None);
    }
    if signals.is_empty() {
        return Ok(Some((ReplayWake::Time, WakeMemos::default())));
    }
    let expired = signals
        .iter()
        .map(|signal| signal_memo_name(&signal.signal, &signal.key))
        .collect();
    Ok(Some((
        ReplayWake::Expired,
        WakeMemos {
            consumed: None,
            expired,
        },
    )))
}

/// Mark `root` and its ordinary live descendants for abort.
fn cascade_abort(
    transaction: &Transaction<'_>,
    root: DurableTaskId,
    abort_reason: Option<&str>,
    seq: i64,
) -> Result<Vec<DurableTaskId>> {
    let tree = task_ids(transaction, ABORT_TREE_SQL, root)?;
    abort_tasks(transaction, &tree, abort_reason, seq)?;
    Ok(tree)
}

/// Mark the ordinary live children of `owner`, and their descendants, for abort.
fn cascade_abort_owned_children(
    transaction: &Transaction<'_>,
    owner: DurableTaskId,
    abort_reason: Option<&str>,
    seq: i64,
) -> Result<Vec<DurableTaskId>> {
    let tree = task_ids(transaction, OWNED_ABORT_TREE_SQL, owner)?;
    abort_tasks(transaction, &tree, abort_reason, seq)?;
    Ok(tree)
}

/// Mark each live task in `ids` for abort and move its wait or sleep back to
/// pending so its abort handler runs. Returns how many abort marks were new.
fn abort_tasks(
    transaction: &Transaction<'_>,
    ids: &[DurableTaskId],
    abort_reason: Option<&str>,
    seq: i64,
) -> Result<usize> {
    let mut changed = 0;
    for &id in ids {
        let mut task = load_task(transaction, id)?;
        if task.state.is_terminal() {
            continue;
        }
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
    use serde_json::json;

    fn task_create(conversation_id: ConversationId, kind: &str) -> TaskCreate {
        TaskCreate {
            conversation_id,
            request_id: None,
            kind: kind.to_owned(),
            version: 1,
            input: json!({}),
            initial_checkpoint: json!({"step": 0}),
            owner: None,
            background: false,
            abandon_on_restart: false,
        }
    }

    fn claim(store: &DurableStore, id: DurableTaskId) -> TaskRecord {
        let pending = load_task(&store.db().unwrap().connection, id).expect("read task to claim");
        let checkpoint = pending
            .state
            .checkpoint()
            .cloned()
            .expect("pending task has a checkpoint");
        store
            .claim_task(&pending, pending.version, pending.input.clone(), checkpoint)
            .expect("claim task")
            .expect("pending task was claimed")
    }

    #[test]
    fn pending_tasks_limit_the_page_and_skip_claimed_tasks() {
        let directory = tempfile::tempdir().unwrap();
        let store = DurableStore::open(directory.path().join("durable.sqlite")).unwrap();
        let create = || {
            store
                .create_task(task_create(
                    crate::runtime::storage::durable::ROOT_CONVERSATION_ID,
                    "test",
                ))
                .unwrap()
        };
        let first = create();
        let second = create();
        let third = create();
        claim(&store, second.id);

        assert_eq!(
            store.pending_tasks(None, 1).unwrap(),
            std::slice::from_ref(&first)
        );
        assert_eq!(
            store.pending_tasks(Some(first.id), 1).unwrap(),
            std::slice::from_ref(&third)
        );
        assert!(store.pending_tasks(Some(third.id), 1).unwrap().is_empty());
    }

    fn child(store: &DurableStore, owner: &TaskRecord, background: bool) -> TaskRecord {
        TaskRecord {
            id: store.reserve_task_id().expect("reserve child task ID"),
            conversation_id: owner.conversation_id,
            request_id: None,
            kind: "test.child".to_owned(),
            version: 1,
            input: json!({}),
            state: TaskState::Pending {
                checkpoint: json!({"step": 0}),
                wake: None,
            },
            owner: Some(owner.id),
            background,
            abort_requested: false,
            abort_reason: None,
            abandon_on_restart: Some(false),
            started_at_ms: None,
            ended_at_ms: None,
            restarts: 0,
            blocked_reason: None,
            memos: Default::default(),
        }
    }

    fn raw_task_record(store: &DurableStore, id: DurableTaskId) -> String {
        store
            .db()
            .expect("lock store")
            .connection
            .query_row(
                "SELECT record FROM tasks WHERE id = ?1",
                [id.get()],
                |row| row.get(0),
            )
            .expect("read raw task record")
    }

    #[test]
    fn staged_ids_come_from_reserved_blocks_and_stay_increasing_across_reopen() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("durable.sqlite");
        let store = DurableStore::open(&path).expect("open store");
        let mut previous = store.reserve_entry_id().expect("reserve first ID").get();
        let before = store.committed_transactions();
        for _ in 0..ID_BLOCK_SIZE * 2 {
            let id = store.reserve_entry_id().expect("reserve ID").get();
            assert!(id > previous, "{id} follows {previous}");
            previous = id;
        }
        assert!(
            store.committed_transactions() - before <= 2,
            "staging IDs commits once per block, not once per ID"
        );

        // Transaction allocations continue the same increasing sequence.
        let conversation = store
            .create_conversation(None, None)
            .expect("create conversation");
        assert!(conversation.id.get() > previous);
        let highest = conversation.id.get();
        #[cfg(unix)]
        let _inherited = store
            .0
            ._owner_lock
            .0
            .try_clone()
            .expect("duplicate owner lock");
        drop(store);

        let reopened = DurableStore::open(&path).expect("reopen store");
        let after_restart = reopened.reserve_task_id().expect("reserve after reopen");
        assert!(
            after_restart.get() > highest,
            "a restart skips the unused block instead of reissuing it"
        );
    }

    #[test]
    fn a_rolled_back_transaction_releases_the_ids_it_allocated() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let store =
            DurableStore::open(directory.path().join("durable.sqlite")).expect("open store");
        let first = store
            .create_task(task_create(ROOT_CONVERSATION_ID, "test.request"))
            .expect("create task");

        // The submission and its entry take IDs before the empty task kind
        // fails the transaction.
        store
            .admit_submission_with_execution(
                SubmissionCreate {
                    conversation_id: ROOT_CONVERSATION_ID,
                    kind: SubmissionKind::Input,
                    request_id: None,
                    payload: None,
                },
                Some(EntryDraft {
                    kind: "message".to_owned(),
                    ..EntryDraft::default()
                }),
                Some((String::new(), 1)),
                false,
                |_| Ok(json!(null)),
            )
            .expect_err("an empty generation task kind fails the admission");
        assert!(
            store
                .entries(ROOT_CONVERSATION_ID)
                .expect("read entries")
                .is_empty()
        );

        let second = store
            .create_task(task_create(ROOT_CONVERSATION_ID, "test.request"))
            .expect("create second task");
        assert_eq!(second.id.get(), first.id.get() + 1);
    }

    #[test]
    fn memos_live_outside_the_task_record_and_clear_when_the_task_settles() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let store =
            DurableStore::open(directory.path().join("durable.sqlite")).expect("open store");
        let created = store
            .create_task(task_create(ROOT_CONVERSATION_ID, "test.memo"))
            .expect("create task");
        let running = claim(&store, created.id);
        for step in 0..3 {
            let name = format!("generation.step.{step}");
            assert_eq!(
                store
                    .task_memo(running.id, &name, Some(json!({"step": step})))
                    .expect("store memo"),
                Some(json!({"step": step}))
            );
        }
        assert_eq!(
            store
                .task_memo(running.id, "generation.step.0", Some(json!("late")))
                .expect("first writer wins"),
            Some(json!({"step": 0}))
        );
        assert_eq!(
            store
                .task_memo(running.id, "generation.step.9", None)
                .expect("read missing memo"),
            None
        );
        assert!(
            !raw_task_record(&store, running.id).contains("memos"),
            "storing a memo does not rewrite the task record"
        );
        assert_eq!(
            store
                .task(running.id)
                .expect("read task")
                .expect("task exists")
                .memos
                .len(),
            3
        );

        store
            .commit_task_state(
                running.id,
                TaskState::Terminal {
                    outcome: TaskOutcome::Completed { result: json!({}) },
                },
            )
            .expect("settle task");
        assert!(
            store
                .task(running.id)
                .expect("read task")
                .expect("task exists")
                .memos
                .is_empty()
        );
    }

    #[test]
    fn sleep_deadlines_are_indexed_and_cleared_on_wake() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let store =
            DurableStore::open(directory.path().join("durable.sqlite")).expect("open store");
        assert_eq!(store.next_wake_deadline().expect("no deadline"), None);
        let created = store
            .create_task(task_create(ROOT_CONVERSATION_ID, "test.sleep"))
            .expect("create task");
        let running = claim(&store, created.id);
        let deadline = now_ms() + 60_000;
        store
            .commit_task_state(
                running.id,
                TaskState::Sleeping {
                    checkpoint: json!({"step": 1}),
                    until_ms: Some(deadline),
                    signals: Vec::new(),
                },
            )
            .expect("sleep");
        assert_eq!(
            store.next_wake_deadline().expect("read deadline"),
            Some(deadline)
        );
        assert_eq!(store.wake_ready_tasks(deadline - 1).expect("early pass"), 0);
        assert_eq!(store.wake_ready_tasks(deadline).expect("due pass"), 1);
        let woken = store
            .task(running.id)
            .expect("read task")
            .expect("task exists");
        assert_eq!(
            woken.state,
            TaskState::Pending {
                checkpoint: json!({"step": 1}),
                wake: Some(ReplayWake::Time),
            }
        );
        assert_eq!(store.next_wake_deadline().expect("deadline cleared"), None);
    }

    #[test]
    fn a_fail_fast_wait_wakes_on_a_failed_dependency_and_aborts_the_rest() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let store =
            DurableStore::open(directory.path().join("durable.sqlite")).expect("open store");
        let created = store
            .create_task(task_create(ROOT_CONVERSATION_ID, "test.parent"))
            .expect("create parent");
        let parent = claim(&store, created.id);
        let first = child(&store, &parent, false);
        let second = child(&store, &parent, false);
        store
            .commit_task_phase(
                parent.id,
                TaskState::Waiting {
                    checkpoint: json!({"step": 1}),
                    on: vec![first.id, second.id],
                    policy: JoinPolicy::FailFast,
                },
                Vec::new(),
                vec![first.clone(), second.clone()],
                Vec::new(),
            )
            .expect("wait on children");
        assert_eq!(store.wake_ready_tasks(now_ms()).expect("nothing ended"), 0);

        let running_sibling = claim(&store, second.id);
        let (sender, cancellation) = watch::channel(false);
        let _invocation = store.register_invocation(running_sibling.id, sender);
        let running_child = claim(&store, first.id);
        store
            .commit_task_state(
                running_child.id,
                TaskState::Terminal {
                    outcome: TaskOutcome::Failed {
                        error: TaskOutcomeError {
                            message: "child failed".to_owned(),
                            detail: None,
                        },
                        result: None,
                    },
                },
            )
            .expect("fail first child");
        assert_eq!(store.wake_ready_tasks(now_ms()).expect("wake parent"), 1);
        assert!(
            *cancellation.borrow(),
            "a running sibling observes the abort"
        );

        let woken = store.task(parent.id).expect("read parent").expect("parent");
        assert_eq!(
            woken.state,
            TaskState::Pending {
                checkpoint: json!({"step": 1}),
                wake: Some(ReplayWake::Tasks {
                    ended: vec![first.id]
                }),
            }
        );
        assert!(
            store
                .task(second.id)
                .expect("read sibling")
                .expect("sibling")
                .abort_requested,
            "fail-fast aborts the dependency that is still live"
        );
    }

    #[test]
    fn an_abort_cascades_to_ordinary_descendants_but_not_background_children() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let store =
            DurableStore::open(directory.path().join("durable.sqlite")).expect("open store");
        let created = store
            .create_task(task_create(ROOT_CONVERSATION_ID, "test.parent"))
            .expect("create parent");
        let parent = claim(&store, created.id);
        let ordinary = child(&store, &parent, false);
        let background = child(&store, &parent, true);
        store
            .commit_task_phase(
                parent.id,
                TaskState::Running {
                    checkpoint: json!({"step": 1}),
                    wake: None,
                },
                Vec::new(),
                vec![ordinary.clone(), background.clone()],
                Vec::new(),
            )
            .expect("spawn children");
        let running_child = claim(&store, ordinary.id);
        let grandchild = child(&store, &running_child, false);
        store
            .commit_task_phase(
                running_child.id,
                TaskState::Running {
                    checkpoint: json!({"step": 1}),
                    wake: None,
                },
                Vec::new(),
                vec![grandchild.clone()],
                Vec::new(),
            )
            .expect("spawn grandchild");

        let (changed, mut tree) = store.request_abort_tree(parent.id).expect("abort parent");
        tree.sort();
        assert_eq!(changed, 3);
        assert_eq!(tree, vec![parent.id, ordinary.id, grandchild.id]);
        for id in [parent.id, ordinary.id, grandchild.id] {
            assert!(
                store
                    .task(id)
                    .expect("read task")
                    .expect("task")
                    .abort_requested
            );
        }
        assert!(
            !store
                .task(background.id)
                .expect("read background task")
                .expect("background task")
                .abort_requested
        );
    }

    /// The version 1 schema, kept to build databases the migration upgrades.
    const VERSION_1_SCHEMA_SQL: &str = r#"
CREATE TABLE durable_schema (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), version INTEGER NOT NULL);
CREATE TABLE durable_metadata (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), next_id INTEGER NOT NULL CHECK (next_id > 0), next_seq INTEGER NOT NULL CHECK (next_seq > 0));
CREATE TABLE conversations (id INTEGER PRIMARY KEY, record TEXT NOT NULL CHECK (json_valid(record)));
CREATE TABLE entries (id INTEGER PRIMARY KEY, conversation_id INTEGER NOT NULL REFERENCES conversations(id), commit_seq INTEGER NOT NULL, record TEXT NOT NULL CHECK (json_valid(record)));
CREATE INDEX entries_by_conversation ON entries(conversation_id, id);
CREATE TABLE tasks (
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
CREATE INDEX tasks_by_status ON tasks(status, id);
CREATE INDEX tasks_by_conversation ON tasks(conversation_id, id);
CREATE INDEX tasks_by_owner ON tasks(owner_id, id);
CREATE UNIQUE INDEX tasks_by_request
    ON tasks(conversation_id, json_extract(record, '$.requestId'))
    WHERE json_extract(record, '$.requestId') IS NOT NULL;
CREATE TABLE submissions (id INTEGER PRIMARY KEY, conversation_id INTEGER NOT NULL REFERENCES conversations(id), request_id TEXT, status TEXT NOT NULL CHECK (status IN ('queued', 'placed', 'done', 'unanswered')), commit_seq INTEGER NOT NULL, record TEXT NOT NULL CHECK (json_valid(record)));
CREATE UNIQUE INDEX submissions_by_request ON submissions(conversation_id, request_id) WHERE request_id IS NOT NULL;
CREATE INDEX submissions_by_conversation ON submissions(conversation_id, id);
CREATE INDEX submissions_by_status ON submissions(status, id);
"#;

    #[test]
    fn a_version_1_database_preserves_entries_and_migrates_memos_and_deadlines() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("durable.sqlite");
        let deadline = 4_000_000_000_000_u64;
        let mut memos = std::collections::BTreeMap::new();
        memos.insert(
            signal_memo_name("go", "k"),
            json!({"version": 1, "value": {"approved": true}}),
        );
        let task = TaskRecord {
            id: DurableTaskId::from_raw(3),
            conversation_id: ROOT_CONVERSATION_ID,
            request_id: None,
            kind: "test.signal".to_owned(),
            version: 1,
            input: json!({}),
            state: TaskState::Sleeping {
                checkpoint: json!({"step": 1}),
                until_ms: Some(deadline),
                signals: vec![SignalKey {
                    signal: "go".to_owned(),
                    key: "k".to_owned(),
                }],
            },
            owner: None,
            background: false,
            abort_requested: false,
            abort_reason: None,
            abandon_on_restart: Some(false),
            started_at_ms: Some(1),
            ended_at_ms: None,
            restarts: 0,
            blocked_reason: None,
            memos: memos.clone(),
        };
        {
            let connection = Connection::open(&path).expect("create version 1 database");
            connection
                .execute_batch(VERSION_1_SCHEMA_SQL)
                .expect("create version 1 schema");
            connection
                .execute(
                    "INSERT INTO durable_schema(singleton, version) VALUES(1, 1)",
                    [],
                )
                .expect("record version 1");
            connection
                .execute(
                    "INSERT INTO durable_metadata(singleton, next_id, next_seq) VALUES(1, 10, 5)",
                    [],
                )
                .expect("record counters");
            let root = ConversationRecord {
                id: ROOT_CONVERSATION_ID,
                parent: None,
                owner: None,
                created_at_ms: 1,
            };
            connection
                .execute(
                    "INSERT INTO conversations(id, record) VALUES(1, ?1)",
                    [encode(&root).expect("encode root")],
                )
                .expect("insert root conversation");
            // Use the original on-disk JSON, not the current ID serializer.
            connection
                .execute(
                    "INSERT INTO entries(id, conversation_id, commit_seq, record) VALUES(2, 1, 3, ?1)",
                    [r#"{"id":2,"conversationId":1,"kind":"message","head":2}"#],
                )
                .expect("insert version 1 entry");
            connection
                .execute(
                    "INSERT INTO tasks(id, conversation_id, kind, status, abort_requested, background, owner_id, commit_seq, record)
                     VALUES(3, 1, 'test.signal', 'sleeping', 0, 0, NULL, 4, ?1)",
                    [serde_json::to_string(&task).expect("encode version 1 task")],
                )
                .expect("insert version 1 task");
        }

        let store = DurableStore::open(&path).expect("migrate store");
        let version: i64 = store
            .db()
            .expect("lock store")
            .connection
            .query_row("SELECT version FROM durable_schema", [], |row| row.get(0))
            .expect("read schema version");
        assert_eq!(version, SCHEMA_VERSION);
        let entries = store.entries(ROOT_CONVERSATION_ID).expect("read entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id.get(), 2);
        assert_eq!(entries[0].head, Some(entries[0].id));
        assert!(!raw_task_record(&store, task.id).contains("memos"));
        let migrated = store.task(task.id).expect("read task").expect("task");
        assert_eq!(migrated, task, "the migrated task reads back unchanged");
        assert_eq!(
            store.next_wake_deadline().expect("read deadline"),
            Some(deadline)
        );
        assert!(
            store
                .create_conversation(None, None)
                .expect("allocate after migration")
                .id
                .get()
                >= 10
        );

        // The delivered signal memo still wakes the sleeper.
        assert_eq!(store.wake_ready_tasks(now_ms()).expect("wake"), 1);
        let woken = store.task(task.id).expect("read task").expect("task");
        assert_eq!(
            woken.state,
            TaskState::Pending {
                checkpoint: json!({"step": 1}),
                wake: Some(ReplayWake::Signal {
                    signal: "go".to_owned(),
                    key: "k".to_owned(),
                }),
            }
        );
        assert_eq!(
            woken.memos[&signal_memo_name("go", "k")]["consumed"],
            json!(true)
        );
        drop(store);
        DurableStore::open(&path).expect("reopen a migrated store");
    }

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

        let concurrent = store
            .append_entry(
                conversation.id,
                EntryDraft {
                    kind: "message".into(),
                    data: None,
                    model: None,
                    head: None,
                    edits: Vec::new(),
                },
                None,
            )
            .expect("another writer commits before the staged phase");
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
            vec![concurrent.id, first_id, second_id]
        );
        let page = store
            .entries_page(conversation.id, Some(concurrent.id), 1)
            .unwrap();
        assert_eq!(page[0].id, first_id);
        let page = store
            .entries_page(conversation.id, Some(first_id), 1)
            .unwrap();
        assert_eq!(page[0].id, second_id);
    }
}
