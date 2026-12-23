//! Durable bridge state: chat bindings, event deduplication, and the outbox.

use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc as std_mpsc},
    thread::JoinHandle,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::im::{
    binding::BindingKey,
    channel::{BridgeRecord, ChatKind},
};
use crate::protocol::{RpcCommand, request_submission_ref};
use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

/// How long inbound event IDs and prompt origins are kept for replay.
pub const SEEN_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Most outbox commands the writer applies in one transaction.
const OUTBOX_BATCH: usize = 256;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS bindings (
    instance TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (instance, chat_id, thread_id)
);
CREATE TABLE IF NOT EXISTS seen (
    instance TEXT NOT NULL,
    event_id TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    PRIMARY KEY (instance, event_id)
);
CREATE TABLE IF NOT EXISTS inbound_requests (
    instance TEXT NOT NULL,
    event_id TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (instance, event_id)
);
CREATE TABLE IF NOT EXISTS prompt_origins (
    session_id TEXT NOT NULL,
    submission_ref TEXT NOT NULL,
    instance TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    PRIMARY KEY (session_id, submission_ref)
);
CREATE TABLE IF NOT EXISTS outbox (
    action_id TEXT PRIMARY KEY,
    instance TEXT NOT NULL,
    payload TEXT NOT NULL,
    created_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS service_wakes (
    instance TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    service TEXT NOT NULL,
    chat_kind TEXT NOT NULL,
    owner TEXT NOT NULL,
    due_ms INTEGER NOT NULL,
    id TEXT NOT NULL,
    PRIMARY KEY (instance, chat_id, thread_id, service)
);
";

/// One outbound action that was persisted before it reached an adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxEntry {
    pub action_id: String,
    pub payload: String,
    pub created_ms: i64,
}

/// Scoped member identity recorded alongside a staged inbound delivery so
/// crash-recovery replays never escalate a group member's command onto the
/// owner session socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InboundMember {
    pub(crate) sender_id: String,
    pub(crate) name: String,
}

/// One durable timer a service plugin asked the bridge to fire for a chat.
///
/// A wake belongs to the binding that scheduled it. Rebinding the chat to a
/// different session drops the wake, so a timer never fires into a session its
/// owner did not choose. `id` names one scheduled occurrence; every
/// replacement gets a new value so a fired or cancelled timer is not revived.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServiceWake {
    pub key: BindingKey,
    pub chat_kind: ChatKind,
    pub session_id: String,
    pub service: String,
    pub owner: String,
    pub due_ms: i64,
    pub id: String,
}

/// The original wire command and session for an unacknowledged inbound event.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct InboundRequest {
    pub(crate) session_id: String,
    pub(crate) command: RpcCommand,
    pub(crate) first_attempt_ms: i64,
    /// Private idempotency key for new prompts. Old staged deliveries retain
    /// their previous deterministic key when this field is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) request_id: Option<String>,
    /// Preserve the original envelope on replay: changing it would change the
    /// server's idempotency fingerprint for this request ID.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) isolate_prompt: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) member: Option<InboundMember>,
}

impl InboundRequest {
    #[cfg(test)]
    pub(crate) fn new(session_id: String, command: RpcCommand) -> Self {
        Self::new_for_member(session_id, command, None)
    }

    pub(crate) fn new_for_member(
        session_id: String,
        command: RpcCommand,
        member: Option<InboundMember>,
    ) -> Self {
        let isolate_prompt = matches!(&command, RpcCommand::Prompt { .. });
        let request_id = isolate_prompt.then(|| format!("im-prompt-{}", uuid::Uuid::new_v4()));
        Self {
            session_id,
            command,
            first_attempt_ms: now_ms(),
            request_id,
            isolate_prompt,
            member,
        }
    }

    pub(crate) fn can_replay(&self) -> bool {
        // Leave margin within the server's 15-minute idempotency window.
        let age = now_ms().saturating_sub(self.first_attempt_ms);
        (0..14 * 60 * 1000).contains(&age)
    }
}

/// SQLite state shared by every binding actor.
///
/// Every outbound action writes the outbox twice, so the outbox has its own
/// connection on a dedicated thread: encoding and SQLite writes never run on
/// the async workers, and writes that queue up commit together.
pub struct State {
    connection: Mutex<Connection>,
    outbox: OutboxWriter,
}

/// The thread that owns the outbox writes, in the order they were queued.
struct OutboxWriter {
    /// `None` once the writer is shutting down.
    commands: Option<std_mpsc::Sender<OutboxCommand>>,
    thread: Option<JoinHandle<()>>,
}

enum OutboxCommand {
    Record {
        action_id: String,
        instance: String,
        record: BridgeRecord,
        done: oneshot::Sender<Result<()>>,
    },
    Complete {
        action_id: String,
    },
    Pending {
        instance: String,
        reply: oneshot::Sender<Result<Vec<OutboxEntry>>>,
    },
}

impl OutboxWriter {
    fn start(connection: Connection) -> Result<Self> {
        let (commands, received) = std_mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("vanora-im-outbox".to_owned())
            .spawn(move || run_outbox(connection, received))
            .context("start the IM outbox writer")?;
        Ok(Self {
            commands: Some(commands),
            thread: Some(thread),
        })
    }

    fn send(&self, command: OutboxCommand) -> Result<()> {
        self.commands
            .as_ref()
            .and_then(|commands| commands.send(command).ok())
            .ok_or_else(|| anyhow!("the IM outbox writer stopped"))
    }
}

impl Drop for OutboxWriter {
    fn drop(&mut self) {
        // Closing the queue lets the thread finish the writes already queued.
        self.commands.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_outbox(mut connection: Connection, commands: std_mpsc::Receiver<OutboxCommand>) {
    while let Ok(first) = commands.recv() {
        let mut batch = vec![first];
        while batch.len() < OUTBOX_BATCH {
            match commands.try_recv() {
                Ok(next) => batch.push(next),
                Err(_) => break,
            }
        }
        apply_outbox(&mut connection, batch);
    }
}

/// Apply one batch of outbox commands in a single transaction.
fn apply_outbox(connection: &mut Connection, batch: Vec<OutboxCommand>) {
    let transaction = match read_write(connection) {
        Ok(transaction) => transaction,
        Err(error) => {
            fail_outbox(batch, &format!("begin an IM outbox transaction: {error}"));
            return;
        }
    };
    let mut recorded = Vec::new();
    let mut reads = Vec::new();
    for command in batch {
        match command {
            OutboxCommand::Record {
                action_id,
                instance,
                record,
                done,
            } => {
                let result = serde_json::to_string(&record)
                    .context("encode IM outbound action")
                    .and_then(|payload| {
                        transaction
                            .execute(
                                "INSERT OR REPLACE INTO outbox \
                                 (action_id, instance, payload, created_ms) \
                                 VALUES (?1, ?2, ?3, ?4)",
                                params![action_id, instance, payload, now_ms()],
                            )
                            .context("record IM outbound action")
                    });
                recorded.push((done, result.map(|_| ())));
            }
            OutboxCommand::Complete { action_id } => {
                if let Err(error) = transaction.execute(
                    "DELETE FROM outbox WHERE action_id = ?1",
                    params![action_id],
                ) {
                    eprintln!("vanora im: complete action {action_id}: {error}");
                }
            }
            OutboxCommand::Pending { instance, reply } => {
                reads.push((reply, read_pending(&transaction, &instance)));
            }
        }
    }
    let committed = transaction.commit().map_err(|error| error.to_string());
    if let Err(error) = &committed {
        eprintln!("vanora im: commit the IM outbox: {error}");
    }
    for (done, result) in recorded {
        let result = match &committed {
            Ok(()) => result,
            Err(error) => Err(anyhow!("commit the IM outbox: {error}")),
        };
        let _ = done.send(result);
    }
    for (reply, entries) in reads {
        let _ = reply.send(entries);
    }
}

fn fail_outbox(batch: Vec<OutboxCommand>, error: &str) {
    eprintln!("vanora im: {error}");
    for command in batch {
        match command {
            OutboxCommand::Record { done, .. } => {
                let _ = done.send(Err(anyhow!("{error}")));
            }
            OutboxCommand::Pending { reply, .. } => {
                let _ = reply.send(Err(anyhow!("{error}")));
            }
            OutboxCommand::Complete { .. } => {}
        }
    }
}

fn read_pending(connection: &Connection, instance: &str) -> Result<Vec<OutboxEntry>> {
    let mut statement = connection
        .prepare(
            "SELECT action_id, payload, created_ms FROM outbox \
             WHERE instance = ?1 ORDER BY created_ms, action_id",
        )
        .context("prepare IM outbox read")?;
    let entries = statement
        .query_map(params![instance], |row| {
            Ok(OutboxEntry {
                action_id: row.get(0)?,
                payload: row.get(1)?,
                created_ms: row.get(2)?,
            })
        })
        .context("read IM outbox")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collect IM outbox")?;
    Ok(entries)
}

/// Begin a transaction that reads before it writes.
///
/// It takes the write lock now, waiting for it if need be. A deferred
/// transaction would take it at the first write, and SQLite fails that at once
/// when the outbox connection has committed since the read.
fn read_write(connection: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
    connection.transaction_with_behavior(TransactionBehavior::Immediate)
}

/// Settings every connection to the state database needs.
fn configure(connection: &Connection) -> Result<()> {
    connection
        .busy_timeout(Duration::from_secs(5))
        .context("configure IM state busy timeout")?;
    connection
        .pragma_update(None, "synchronous", "NORMAL")
        .context("configure IM state sync mode")
}

impl State {
    /// Open the bridge database, create its schema, and prune old event IDs.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create IM state directory {}", parent.display()))?;
        }
        let connection = Connection::open(path)
            .with_context(|| format!("open IM state database {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("restrict permissions on {}", path.display()))?;
        }
        configure(&connection)?;
        // Write-ahead logging with normal sync avoids an fsync per write and
        // lets the outbox connection write while this one reads.
        let _mode: String = connection
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .context("enable IM state write-ahead logging")?;
        connection
            .execute_batch(SCHEMA)
            .context("create IM state schema")?;
        connection
            .execute(
                "DELETE FROM seen WHERE at_ms < ?1",
                params![now_ms() - SEEN_RETENTION_MS],
            )
            .context("prune IM seen events")?;
        connection
            .execute(
                "DELETE FROM prompt_origins WHERE at_ms < ?1",
                params![now_ms() - SEEN_RETENTION_MS],
            )
            .context("prune IM prompt origins")?;
        // An adapter can still have an accepted event on disk after its
        // safe server retry window expires. Keep the original attempt so a
        // restart cannot submit that event as a new command.
        let outbox_connection = Connection::open(path)
            .with_context(|| format!("open IM state database {}", path.display()))?;
        configure(&outbox_connection)?;
        Ok(Self {
            connection: Mutex::new(connection),
            outbox: OutboxWriter::start(outbox_connection)?,
        })
    }

    /// The session bound to one chat, when a binding was persisted.
    pub fn binding(
        &self,
        instance: &str,
        chat_id: &str,
        thread_id: &str,
    ) -> Result<Option<String>> {
        let connection = self.connection();
        connection
            .query_row(
                "SELECT session_id FROM bindings \
                 WHERE instance = ?1 AND chat_id = ?2 AND thread_id = ?3",
                params![instance, chat_id, thread_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .context("read IM chat binding")
    }

    /// Remember the session a chat drives.
    ///
    /// Moving the chat to another session drops the service timers scheduled
    /// for the previous one: they would otherwise fire into a session their
    /// owner never chose, and switching back must not revive them.
    pub fn bind(
        &self,
        instance: &str,
        chat_id: &str,
        thread_id: &str,
        session_id: &str,
    ) -> Result<()> {
        let mut connection = self.connection();
        let transaction = read_write(&mut connection).context("write IM chat binding")?;
        let previous: Option<String> = transaction
            .query_row(
                "SELECT session_id FROM bindings \
                 WHERE instance = ?1 AND chat_id = ?2 AND thread_id = ?3",
                params![instance, chat_id, thread_id],
                |row| row.get(0),
            )
            .optional()
            .context("read IM chat binding")?;
        transaction
            .execute(
                "INSERT INTO bindings (instance, chat_id, thread_id, session_id, updated_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT (instance, chat_id, thread_id) \
                 DO UPDATE SET session_id = excluded.session_id, updated_ms = excluded.updated_ms",
                params![instance, chat_id, thread_id, session_id, now_ms()],
            )
            .context("write IM chat binding")?;
        if let Some(previous) = previous
            .as_deref()
            .filter(|previous| *previous != session_id)
        {
            // Only the timers bound to the session being replaced are obsolete;
            // a narrower, newer write for another session must survive.
            transaction
                .execute(
                    "DELETE FROM service_wakes \
                     WHERE instance = ?1 AND chat_id = ?2 AND thread_id = ?3 AND session_id = ?4",
                    params![instance, chat_id, thread_id, previous],
                )
                .context("clear IM service wakes of the previous session")?;
        }
        transaction.commit().context("commit IM chat binding")?;
        Ok(())
    }

    pub(crate) fn was_seen(&self, instance: &str, event_id: &str) -> Result<bool> {
        let connection = self.connection();
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM seen WHERE instance = ?1 AND event_id = ?2)",
                params![instance, event_id],
                |row| row.get(0),
            )
            .context("check whether the IM event was delivered")
    }

    pub(crate) fn pending_inbound(
        &self,
        instance: &str,
        event_id: &str,
    ) -> Result<Option<InboundRequest>> {
        let connection = self.connection();
        let payload = connection
            .query_row(
                "SELECT payload FROM inbound_requests WHERE instance = ?1 AND event_id = ?2",
                params![instance, event_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .context("read the previous IM delivery attempt")?;
        payload
            .map(|payload| serde_json::from_str(&payload).context("decode IM delivery"))
            .transpose()
    }

    /// Record a delivery before it is sent. A prompt that moves to another
    /// session is recorded again.
    pub(crate) fn stage_inbound(
        &self,
        binding: &BindingKey,
        event_id: &str,
        request: &InboundRequest,
    ) -> Result<()> {
        let payload = serde_json::to_string(request).context("encode IM delivery")?;
        let mut connection = self.connection();
        let transaction = connection.transaction().context("stage IM delivery")?;
        transaction
            .execute(
                "INSERT OR REPLACE INTO inbound_requests (instance, event_id, created_ms, payload) VALUES (?1, ?2, ?3, ?4)",
                params![binding.instance, event_id, request.first_attempt_ms, payload],
            )
            .context("record IM delivery before sending")?;
        if let Some(request_id) = &request.request_id
            && matches!(&request.command, RpcCommand::Prompt { .. })
        {
            // Record this before sending; an interaction can arrive before the prompt reply,
            // or be replayed after the original delivery has already been acknowledged.
            transaction
                .execute(
                    "INSERT INTO prompt_origins (session_id, submission_ref, instance, chat_id, thread_id, at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![request.session_id, request_submission_ref(request_id), binding.instance, binding.chat_id, binding.thread_id, request.first_attempt_ms],
                )
                .context("record IM prompt origin")?;
        }
        transaction.commit().context("commit staged IM delivery")?;
        Ok(())
    }

    fn owns_prompt(
        &self,
        binding: &BindingKey,
        session_id: &str,
        submission_ref: &str,
    ) -> Result<bool> {
        self.connection()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM prompt_origins
                 WHERE session_id = ?1 AND submission_ref = ?2
                   AND instance = ?3 AND chat_id = ?4 AND thread_id = ?5 AND at_ms >= ?6)",
                params![
                    session_id,
                    submission_ref,
                    binding.instance,
                    binding.chat_id,
                    binding.thread_id,
                    now_ms() - SEEN_RETENTION_MS
                ],
                |row| row.get(0),
            )
            .context("check the IM prompt origin")
    }

    pub(crate) async fn owns_prompt_async(
        self: &Arc<Self>,
        binding: BindingKey,
        session_id: String,
        submission_ref: String,
    ) -> Result<bool> {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            state.owns_prompt(&binding, &session_id, &submission_ref)
        })
        .await
        .context("join IM prompt origin lookup")?
    }

    /// Upsert or clear one service timer for the chat's current session.
    ///
    /// The timer only exists while the chat is bound to `session_id`, so this
    /// refuses a write for any other session. `due_ms` of `None` clears the
    /// timer. Every write mints a new `id` for the stored occurrence.
    fn schedule_wake(
        &self,
        key: &BindingKey,
        session_id: &str,
        service: &str,
        owner: &str,
        due_ms: Option<(i64, ChatKind)>,
    ) -> Result<()> {
        // Check and write in one transaction so a concurrent rebind cannot slip
        // between the ownership check and the insert.
        let mut connection = self.connection();
        let transaction = read_write(&mut connection).context("schedule IM service wake")?;
        let bound: Option<String> = transaction
            .query_row(
                "SELECT session_id FROM bindings \
                 WHERE instance = ?1 AND chat_id = ?2 AND thread_id = ?3",
                params![key.instance, key.chat_id, key.thread_id],
                |row| row.get(0),
            )
            .optional()
            .context("read IM chat binding")?;
        if bound.as_deref() != Some(session_id) {
            transaction.commit().context("commit IM service wake")?;
            return Err(anyhow!(
                "chat {}/{} is not bound to session {session_id}",
                key.chat_id,
                key.thread_id
            ));
        }
        match due_ms {
            Some((due_ms, kind)) => {
                transaction
                    .execute(
                        "INSERT INTO service_wakes \
                         (instance, chat_id, thread_id, session_id, service, owner, due_ms, id, chat_kind) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
                         ON CONFLICT (instance, chat_id, thread_id, service) \
                         DO UPDATE SET session_id = excluded.session_id, owner = excluded.owner, \
                         due_ms = excluded.due_ms, id = excluded.id, chat_kind = excluded.chat_kind",
                        params![
                            key.instance,
                            key.chat_id,
                            key.thread_id,
                            session_id,
                            service,
                            owner,
                            due_ms,
                            uuid::Uuid::new_v4().to_string(),serde_json::to_string(&kind)?
                        ],
                    )
                    .context("write IM service wake")?;
            }
            None => {
                transaction
                    .execute(
                        "DELETE FROM service_wakes \
                         WHERE instance = ?1 AND chat_id = ?2 AND thread_id = ?3 \
                           AND service = ?4 AND session_id = ?5",
                        params![
                            key.instance,
                            key.chat_id,
                            key.thread_id,
                            service,
                            session_id
                        ],
                    )
                    .context("clear IM service wake")?;
            }
        }
        transaction.commit().context("commit IM service wake")?;
        Ok(())
    }

    fn read_wake(row: &rusqlite::Row<'_>) -> rusqlite::Result<ServiceWake> {
        let raw: String = row.get(8)?;
        let chat_kind = serde_json::from_str(&raw).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                8,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        Ok(ServiceWake {
            key: BindingKey {
                instance: row.get(0)?,
                chat_id: row.get(1)?,
                thread_id: row.get(2)?,
            },
            session_id: row.get(3)?,
            service: row.get(4)?,
            owner: row.get(5)?,
            due_ms: row.get(6)?,
            id: row.get(7)?,
            chat_kind,
        })
    }

    /// Every pending timer of one service on one instance, earliest first.
    fn service_wakes(&self, instance: &str, service: &str) -> Result<Vec<ServiceWake>> {
        let connection = self.connection();
        let mut statement = connection
            .prepare(
                "SELECT wakes.instance, wakes.chat_id, wakes.thread_id, wakes.session_id, \
                 wakes.service, wakes.owner, wakes.due_ms, wakes.id, wakes.chat_kind FROM service_wakes AS wakes \
                 JOIN bindings ON bindings.instance = wakes.instance \
                   AND bindings.chat_id = wakes.chat_id \
                   AND bindings.thread_id = wakes.thread_id \
                   AND bindings.session_id = wakes.session_id \
                 WHERE wakes.instance = ?1 AND wakes.service = ?2 \
                 ORDER BY wakes.due_ms, wakes.id",
            )
            .context("prepare IM service wake read")?;
        let wakes = statement
            .query_map(params![instance, service], Self::read_wake)
            .context("read IM service wakes")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("collect IM service wakes")?;
        Ok(wakes)
    }

    /// The timer one service holds for a chat, if the chat is still bound to
    /// the session that scheduled it.
    fn current_wake(&self, key: &BindingKey, service: &str) -> Result<Option<ServiceWake>> {
        let connection = self.connection();
        connection
            .query_row(
                "SELECT wakes.instance, wakes.chat_id, wakes.thread_id, wakes.session_id, \
                 wakes.service, wakes.owner, wakes.due_ms, wakes.id, wakes.chat_kind FROM service_wakes AS wakes \
                 JOIN bindings ON bindings.instance = wakes.instance \
                   AND bindings.chat_id = wakes.chat_id \
                   AND bindings.thread_id = wakes.thread_id \
                   AND bindings.session_id = wakes.session_id \
                 WHERE wakes.instance = ?1 AND wakes.chat_id = ?2 AND wakes.thread_id = ?3 \
                   AND wakes.service = ?4",
                params![key.instance, key.chat_id, key.thread_id, service],
                Self::read_wake,
            )
            .optional()
            .context("read IM service wake")
    }

    /// Non-blocking [`Self::schedule_wake`] offloaded onto Tokio's blocking pool.
    pub(crate) async fn schedule_wake_async(
        self: &Arc<Self>,
        key: BindingKey,
        session_id: String,
        service: String,
        owner: String,
        due_ms: Option<(i64, ChatKind)>,
    ) -> Result<()> {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            state.schedule_wake(&key, &session_id, &service, &owner, due_ms)
        })
        .await
        .context("join IM service wake write")?
    }

    /// Non-blocking [`Self::service_wakes`] offloaded onto Tokio's blocking pool.
    pub(crate) async fn service_wakes_async(
        self: &Arc<Self>,
        instance: String,
        service: String,
    ) -> Result<Vec<ServiceWake>> {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || state.service_wakes(&instance, &service))
            .await
            .context("join IM service wake read")?
    }

    /// Non-blocking [`Self::current_wake`] offloaded onto Tokio's blocking pool.
    pub(crate) async fn current_wake_async(
        self: &Arc<Self>,
        key: BindingKey,
        service: String,
    ) -> Result<Option<ServiceWake>> {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || state.current_wake(&key, &service))
            .await
            .context("join IM service wake lookup")?
    }

    /// Record a handled inbound event, clearing any attempt in the same transaction.
    pub fn mark_seen(&self, instance: &str, event_id: &str) -> Result<bool> {
        let mut connection = self.connection();
        let transaction = connection.transaction().context("settle IM delivery")?;
        let inserted = transaction
            .execute(
                "INSERT OR IGNORE INTO seen (instance, event_id, at_ms) VALUES (?1, ?2, ?3)",
                params![instance, event_id, now_ms()],
            )
            .context("record handled IM event")?;
        transaction
            .execute(
                "DELETE FROM inbound_requests WHERE instance = ?1 AND event_id = ?2",
                params![instance, event_id],
            )
            .context("clear settled IM delivery")?;
        transaction.commit().context("commit IM delivery")?;
        Ok(inserted == 1)
    }

    /// Queue persistence of one outbound action immediately upon enqueue on the
    /// dedicated outbox writer thread without blocking the async caller.
    ///
    /// Awaiting the returned receiver resolves once the SQLite transaction
    /// commits so the caller can guarantee durability before handing the action
    /// to an adapter.
    pub fn enqueue_outbox(
        &self,
        action_id: &str,
        instance: &str,
        record: BridgeRecord,
    ) -> Result<oneshot::Receiver<Result<()>>> {
        let (done, finished) = oneshot::channel();
        self.outbox.send(OutboxCommand::Record {
            action_id: action_id.to_owned(),
            instance: instance.to_owned(),
            record,
            done,
        })?;
        Ok(finished)
    }

    /// Persist one outbound action before the adapter sees it.
    ///
    /// The outbox thread encodes and writes the record; this resolves once
    /// the row is committed.
    pub async fn record_outbox(
        &self,
        action_id: &str,
        instance: &str,
        record: BridgeRecord,
    ) -> Result<()> {
        let finished = self.enqueue_outbox(action_id, instance, record)?;
        finished
            .await
            .map_err(|_| anyhow!("the IM outbox writer stopped"))?
    }

    /// Non-blocking [`Self::binding`] offloaded onto Tokio's blocking pool.
    pub async fn binding_async(
        self: &Arc<Self>,
        instance: String,
        chat_id: String,
        thread_id: String,
    ) -> Result<Option<String>> {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || state.binding(&instance, &chat_id, &thread_id))
            .await
            .context("join IM binding lookup")?
    }

    /// Non-blocking [`Self::bind`] offloaded onto Tokio's blocking pool.
    pub async fn bind_async(
        self: &Arc<Self>,
        instance: String,
        chat_id: String,
        thread_id: String,
        session_id: String,
    ) -> Result<()> {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            state.bind(&instance, &chat_id, &thread_id, &session_id)
        })
        .await
        .context("join IM binding write")?
    }

    /// Non-blocking [`Self::was_seen`] offloaded onto Tokio's blocking pool.
    pub(crate) async fn was_seen_async(
        self: &Arc<Self>,
        instance: String,
        event_id: String,
    ) -> Result<bool> {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || state.was_seen(&instance, &event_id))
            .await
            .context("join IM seen lookup")?
    }

    /// Non-blocking [`Self::pending_inbound`] offloaded onto Tokio's blocking pool.
    pub(crate) async fn pending_inbound_async(
        self: &Arc<Self>,
        instance: String,
        event_id: String,
    ) -> Result<Option<InboundRequest>> {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || state.pending_inbound(&instance, &event_id))
            .await
            .context("join IM pending inbound lookup")?
    }

    /// Non-blocking [`Self::stage_inbound`] offloaded onto Tokio's blocking pool.
    pub(crate) async fn stage_inbound_async(
        self: &Arc<Self>,
        binding: BindingKey,
        event_id: String,
        request: InboundRequest,
    ) -> Result<()> {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || state.stage_inbound(&binding, &event_id, &request))
            .await
            .context("join IM inbound stage write")?
    }

    /// Non-blocking [`Self::mark_seen`] offloaded onto Tokio's blocking pool.
    pub async fn mark_seen_async(
        self: &Arc<Self>,
        instance: String,
        event_id: String,
    ) -> Result<bool> {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || state.mark_seen(&instance, &event_id))
            .await
            .context("join IM seen write")?
    }

    /// Drop an outbound action that the adapter acknowledged or that cannot
    /// be delivered. The delete queues behind earlier outbox writes and never
    /// waits; the outbox thread reports a failure.
    pub fn complete_outbox(&self, action_id: &str) {
        let queued = self.outbox.send(OutboxCommand::Complete {
            action_id: action_id.to_owned(),
        });
        if let Err(error) = queued {
            eprintln!("vanora im: complete action {action_id}: {error:#}");
        }
    }

    /// Outbound actions that were persisted but never acknowledged, oldest
    /// first. The read sees every outbox write queued before it.
    pub async fn pending_outbox(&self, instance: &str) -> Result<Vec<OutboxEntry>> {
        let (reply, entries) = oneshot::channel();
        self.outbox.send(OutboxCommand::Pending {
            instance: instance.to_owned(),
            reply,
        })?;
        entries
            .await
            .map_err(|_| anyhow!("the IM outbox writer stopped"))?
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> (tempfile::TempDir, State) {
        let directory = tempfile::tempdir().expect("state directory");
        let state = State::open(&directory.path().join("state.sqlite")).expect("open state");
        (directory, state)
    }

    #[cfg(unix)]
    #[test]
    fn the_state_database_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("state.sqlite");
        let _state = State::open(&path).expect("open state");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn bindings_are_keyed_by_instance_chat_and_thread() {
        let (_directory, state) = state();
        assert_eq!(state.binding("echo", "chat", "").expect("read"), None);
        state.bind("echo", "chat", "", "session-a").expect("bind");
        state
            .bind("echo", "chat", "topic", "session-b")
            .expect("bind");
        assert_eq!(
            state.binding("echo", "chat", "").expect("read"),
            Some("session-a".to_owned())
        );
        assert_eq!(
            state.binding("echo", "chat", "topic").expect("read"),
            Some("session-b".to_owned())
        );
        state.bind("echo", "chat", "", "session-c").expect("rebind");
        assert_eq!(
            state.binding("echo", "chat", "").expect("read"),
            Some("session-c".to_owned())
        );
    }

    #[test]
    fn a_repeated_event_id_is_reported_once() {
        let (_directory, state) = state();
        assert!(state.mark_seen("echo", "event").expect("first"));
        assert!(!state.mark_seen("echo", "event").expect("second"));
        assert!(state.mark_seen("other", "event").expect("other instance"));
    }

    fn typing(id: &str) -> BridgeRecord {
        BridgeRecord::Typing(crate::im::channel::TypingAction {
            id: id.to_owned(),
            chat: crate::im::channel::ChatRef {
                id: "chat".to_owned(),
                thread_id: None,
                kind: crate::im::channel::ChatKind::Dm,
                title: None,
            },
        })
    }

    #[tokio::test]
    async fn outbox_entries_are_persisted_and_removed() {
        let (_directory, state) = state();
        state
            .record_outbox("a1", "echo", typing("a1"))
            .await
            .expect("record");
        state
            .record_outbox("a2", "echo", typing("a2"))
            .await
            .expect("record");
        let pending = state.pending_outbox("echo").await.expect("pending");
        assert_eq!(pending.len(), 2);
        let decoded: BridgeRecord =
            serde_json::from_str(&pending[0].payload).expect("decode the payload");
        assert_eq!(decoded.action_id(), Some("a1"));
        state.complete_outbox("a1");
        let pending = state.pending_outbox("echo").await.expect("pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].action_id, "a2");
        assert!(
            state
                .pending_outbox("other")
                .await
                .expect("pending")
                .is_empty()
        );
    }

    /// The outbox commits on a connection of its own. Moving a chat reads the
    /// old binding and writes the new one, and must not fail because an
    /// outbound message was recorded between the two.
    #[tokio::test]
    async fn a_chat_can_be_rebound_while_the_outbox_writes() {
        let (_directory, state) = state();
        for round in 0..400 {
            let recorded = state
                .enqueue_outbox("a1", "echo", typing("a1"))
                .expect("queue");
            state
                .bind("echo", "chat", "", &format!("session-{round}"))
                .expect("rebind");
            recorded.await.expect("outbox writer").expect("record");
        }
    }

    #[tokio::test]
    async fn queued_outbox_writes_survive_closing_the_state() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("state.sqlite");
        {
            let state = State::open(&path).expect("open state");
            state
                .record_outbox("a1", "echo", typing("a1"))
                .await
                .expect("record");
            state.complete_outbox("a1");
            state
                .record_outbox("a2", "echo", typing("a2"))
                .await
                .expect("record");
            // Dropping the state waits for the queued writes.
        }
        let state = State::open(&path).expect("reopen state");
        let pending = state.pending_outbox("echo").await.expect("pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].action_id, "a2");
    }

    #[test]
    fn inbound_delivery_survives_reopening_until_acknowledged() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("state.sqlite");
        let request = InboundRequest::new(
            "session-a".to_owned(),
            RpcCommand::Prompt {
                id: Some("im-rpc".to_owned()),
                message: "original text".to_owned(),
                images: Vec::new(),
                streaming_behavior: Some(crate::protocol::StreamingBehavior::Steer),
                intent: None,
            },
        );
        let origin = BindingKey {
            instance: "echo".to_owned(),
            chat_id: "chat".to_owned(),
            thread_id: "topic".to_owned(),
        };
        {
            let state = State::open(&path).expect("open state");
            state
                .stage_inbound(&origin, "event-a", &request)
                .expect("stage delivery");
        }

        let state = State::open(&path).expect("reopen state");
        assert!(!state.was_seen("echo", "event-a").expect("seen"));
        let staged = state
            .pending_inbound("echo", "event-a")
            .expect("load delivery")
            .expect("unacknowledged delivery");
        assert_eq!(staged, request);
        assert!(staged.can_replay());

        state.mark_seen("echo", "event-a").expect("acknowledge");
        assert!(state.was_seen("echo", "event-a").expect("seen"));
        assert_eq!(
            state.pending_inbound("echo", "event-a").expect("load"),
            None
        );
        let submission_ref = request_submission_ref(staged.request_id.as_deref().unwrap());
        assert!(
            state
                .owns_prompt(&origin, "session-a", &submission_ref)
                .unwrap()
        );
        assert!(!state.owns_prompt(&origin, "session-a", "im-rpc").unwrap());
        assert!(
            !state
                .owns_prompt(
                    &origin,
                    "session-a",
                    &request_submission_ref(&submission_ref)
                )
                .unwrap()
        );
        for other in [
            BindingKey {
                instance: "other".to_owned(),
                ..origin.clone()
            },
            BindingKey {
                chat_id: "other".to_owned(),
                ..origin.clone()
            },
            BindingKey {
                thread_id: "other".to_owned(),
                ..origin.clone()
            },
        ] {
            assert!(
                !state
                    .owns_prompt(&other, "session-a", &submission_ref)
                    .unwrap()
            );
        }
        assert!(
            !state
                .owns_prompt(&origin, "another-session", &submission_ref)
                .unwrap()
        );
    }

    #[test]
    fn opening_prunes_old_event_ids() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("state.sqlite");
        {
            let state = State::open(&path).expect("open state");
            state.mark_seen("echo", "recent").expect("mark");
            let connection = state.connection();
            connection
                .execute(
                    "INSERT INTO seen (instance, event_id, at_ms) VALUES ('echo', 'old', ?1)",
                    params![now_ms() - SEEN_RETENTION_MS - 1],
                )
                .expect("insert stale event");
        }
        let state = State::open(&path).expect("reopen state");
        assert!(!state.mark_seen("echo", "recent").expect("seen"));
        assert!(state.mark_seen("echo", "old").expect("pruned"));
    }

    fn key(chat_id: &str, thread_id: &str) -> BindingKey {
        BindingKey {
            instance: "echo".to_owned(),
            chat_id: chat_id.to_owned(),
            thread_id: thread_id.to_owned(),
        }
    }

    async fn bind_session(state: &Arc<State>, key: &BindingKey, session_id: &str) {
        state
            .bind_async(
                key.instance.clone(),
                key.chat_id.clone(),
                key.thread_id.clone(),
                session_id.to_owned(),
            )
            .await
            .expect("bind");
    }

    async fn schedule(state: &Arc<State>, key: &BindingKey, due_ms: Option<i64>) -> Result<()> {
        state
            .schedule_wake_async(
                key.clone(),
                "session-a".to_owned(),
                "alpha".to_owned(),
                "owner-a".to_owned(),
                due_ms.map(|due| (due, ChatKind::Dm)),
            )
            .await
    }

    #[tokio::test]
    async fn a_service_wake_is_replaced_in_place_with_a_new_id() {
        let (_directory, db) = state();
        let state = Arc::new(db);
        let chat = key("chat", "");
        bind_session(&state, &chat, "session-a").await;
        schedule(&state, &chat, Some(1_000))
            .await
            .expect("schedule");
        let first = state
            .current_wake_async(chat.clone(), "alpha".to_owned())
            .await
            .expect("current")
            .expect("scheduled wake");
        assert_eq!(first.key, chat);
        assert_eq!(first.session_id, "session-a");
        assert_eq!(first.owner, "owner-a");
        assert_eq!(first.due_ms, 1_000);

        schedule(&state, &chat, Some(2_000))
            .await
            .expect("reschedule");
        let second = state
            .current_wake_async(chat.clone(), "alpha".to_owned())
            .await
            .expect("current")
            .expect("rescheduled wake");
        assert_eq!(second.due_ms, 2_000);
        assert_ne!(first.id, second.id);
        assert_eq!(
            state
                .service_wakes_async("echo".to_owned(), "alpha".to_owned())
                .await
                .expect("wakes")
                .len(),
            1
        );

        schedule(&state, &chat, None).await.expect("clear");
        assert_eq!(
            state
                .current_wake_async(chat.clone(), "alpha".to_owned())
                .await
                .expect("current"),
            None
        );
        assert!(
            state
                .service_wakes_async("echo".to_owned(), "alpha".to_owned())
                .await
                .expect("wakes")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn service_wakes_are_listed_by_due_time_for_one_instance() {
        let (_directory, db) = state();
        let state = Arc::new(db);
        let later = key("chat", "topic");
        let earlier = key("chat", "");
        bind_session(&state, &later, "session-a").await;
        bind_session(&state, &earlier, "session-a").await;
        schedule(&state, &later, Some(2_000)).await.expect("later");
        schedule(&state, &earlier, Some(1_000))
            .await
            .expect("earlier");

        let wakes = state
            .service_wakes_async("echo".to_owned(), "alpha".to_owned())
            .await
            .expect("wakes");
        let keys: Vec<BindingKey> = wakes.into_iter().map(|wake| wake.key).collect();
        assert_eq!(keys, vec![earlier, later]);
        assert!(
            state
                .service_wakes_async("echo".to_owned(), "beta".to_owned())
                .await
                .expect("other service")
                .is_empty()
        );
        assert!(
            state
                .service_wakes_async("other".to_owned(), "alpha".to_owned())
                .await
                .expect("other instance")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn scheduling_requires_the_current_session() {
        let (_directory, db) = state();
        let state = Arc::new(db);
        let chat = key("chat", "");
        assert!(schedule(&state, &chat, Some(1_000)).await.is_err());
        bind_session(&state, &chat, "session-a").await;
        schedule(&state, &chat, Some(1_000))
            .await
            .expect("schedule");
        bind_session(&state, &chat, "session-b").await;
        // The stored wake is dropped on rebind, and a stale write is refused.
        assert!(schedule(&state, &chat, Some(2_000)).await.is_err());
        assert_eq!(
            state
                .current_wake_async(chat, "alpha".to_owned())
                .await
                .expect("current"),
            None
        );
    }

    #[tokio::test]
    async fn rebinding_clears_wakes_without_reviving_them() {
        let (_directory, db) = state();
        let state = Arc::new(db);
        let chat = key("chat", "");
        bind_session(&state, &chat, "session-a").await;
        schedule(&state, &chat, Some(1_000))
            .await
            .expect("schedule");
        let first = state
            .current_wake_async(chat.clone(), "alpha".to_owned())
            .await
            .expect("current")
            .expect("scheduled wake");

        // Re-writing the same session keeps the timer.
        bind_session(&state, &chat, "session-a").await;
        assert_eq!(
            state
                .current_wake_async(chat.clone(), "alpha".to_owned())
                .await
                .expect("current"),
            Some(first.clone())
        );

        bind_session(&state, &chat, "session-b").await;
        assert_eq!(
            state
                .current_wake_async(chat.clone(), "alpha".to_owned())
                .await
                .expect("current"),
            None
        );
        assert!(
            state
                .service_wakes_async("echo".to_owned(), "alpha".to_owned())
                .await
                .expect("wakes")
                .is_empty()
        );

        // Switching back does not restore the wake the chat abandoned.
        bind_session(&state, &chat, "session-a").await;
        assert_eq!(
            state
                .current_wake_async(chat, "alpha".to_owned())
                .await
                .expect("current"),
            None
        );
    }

    #[tokio::test]
    async fn service_wakes_survive_reopening_the_state() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("state.sqlite");
        let chat = key("chat", "");
        {
            let state = Arc::new(State::open(&path).expect("open state"));
            bind_session(&state, &chat, "session-a").await;
            schedule(&state, &chat, Some(1_000))
                .await
                .expect("schedule");
        }
        let state = Arc::new(State::open(&path).expect("reopen state"));
        let wake = state
            .current_wake_async(chat, "alpha".to_owned())
            .await
            .expect("current")
            .expect("durable wake");
        assert_eq!(wake.session_id, "session-a");
        assert_eq!(wake.due_ms, 1_000);
    }
}
