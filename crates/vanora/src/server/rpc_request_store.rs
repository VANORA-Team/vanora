//! Persistent RPC request claims and session lifecycle metadata.
//!
//! SQLite holds request fingerprints, creation reservations, run outcomes,
//! and archives. The in-memory ledger handles replaying RPC responses within
//! the same server process.

use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::protocol::{SessionRunOutcome, SessionRunSummary};
use crate::runtime::SessionId;
use crate::server::sync::DatabaseLock;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

const SCHEMA_VERSION: i64 = 4;
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const RPC_REQUEST_LEDGER_CAPACITY: usize = 1024;
pub(super) const RPC_REQUEST_LEDGER_TTL: Duration = Duration::from_secs(15 * 60);

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS rpc_requests (
    session_id TEXT NOT NULL,
    request_key BLOB NOT NULL CHECK (length(request_key) = 32),
    fingerprint BLOB NOT NULL CHECK (length(fingerprint) = 32),
    state TEXT NOT NULL CHECK (state IN ('in_flight', 'completed', 'unknown')),
    updated_at_ms INTEGER NOT NULL CHECK (updated_at_ms >= 0),
    PRIMARY KEY (session_id, request_key)
);
CREATE INDEX IF NOT EXISTS rpc_requests_by_session_state_time
    ON rpc_requests(session_id, state, updated_at_ms);
CREATE INDEX IF NOT EXISTS rpc_requests_by_state_time
    ON rpc_requests(state, updated_at_ms);
"#;

/// Drop settled claims past the replay window. The schema allows only
/// `in_flight`, `completed`, and `unknown`; naming the settled states lets the
/// `(state, updated_at_ms)` index serve the range scan.
const DELETE_EXPIRED_REQUESTS_SQL: &str =
    "DELETE FROM rpc_requests WHERE state IN ('completed', 'unknown') AND updated_at_ms <= ?1";

const SESSION_RUN_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS session_runs (
    session_id TEXT NOT NULL PRIMARY KEY,
    active_run_id TEXT,
    last_run_id TEXT,
    last_outcome TEXT CHECK (last_outcome IN ('completed', 'aborted', 'failed', 'interrupted')),
    CHECK ((last_run_id IS NULL) = (last_outcome IS NULL))
);
"#;

const SESSION_ARCHIVE_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS session_archives (
    session_id TEXT NOT NULL PRIMARY KEY,
    archived_at_ms INTEGER NOT NULL CHECK (archived_at_ms >= 0)
);
"#;

const SESSION_REQUEST_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS session_requests (
    request_key BLOB NOT NULL PRIMARY KEY CHECK (length(request_key) = 32),
    fingerprint BLOB NOT NULL CHECK (length(fingerprint) = 32),
    session_id TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS session_request_tombstones (
    session_id TEXT NOT NULL PRIMARY KEY
);
"#;

/// One process-owned SQLite database shared by every session worker.
///
/// Its exclusive lock gives one server control of the runtime metadata for
/// the shared session directory.
pub(super) struct RpcRequestStore {
    connection: Mutex<Connection>,
    _process_lock: DatabaseLock,
    database_path: PathBuf,
}

/// Lazily opened database shared by cloned supervisors.
#[derive(Clone)]
pub(super) struct RpcRequestStoreFactory {
    database_path: PathBuf,
    store: Arc<Mutex<Option<Arc<RpcRequestStore>>>>,
}

impl RpcRequestStoreFactory {
    pub(super) fn new(database_path: impl Into<PathBuf>) -> Self {
        Self {
            database_path: database_path.into(),
            store: Arc::new(Mutex::new(None)),
        }
    }

    pub(super) fn open(&self) -> Result<Arc<RpcRequestStore>> {
        let mut store = crate::server::sync::mutex_lock(&self.store);
        if let Some(open) = store.as_ref() {
            return Ok(Arc::clone(open));
        }
        let open = Arc::new(RpcRequestStore::open(&self.database_path)?);
        *store = Some(Arc::clone(&open));
        Ok(open)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ExistingRequestState {
    CompletedWithoutCachedResponse,
    OutcomeUnknownAfterRestart,
}

pub(super) enum PersistentClaim {
    New,
    Existing {
        fingerprint: [u8; 32],
        state: ExistingRequestState,
    },
    Conflict,
    Full,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SessionRequestReservation {
    Reserved(SessionId),
    Conflict,
}

impl RpcRequestStore {
    /// Open the store and convert leftover in-flight claims into unknown
    /// outcomes. A duplicate of either state is rejected without execution.
    pub(super) fn open(database_path: impl AsRef<Path>) -> Result<Self> {
        let database_path = database_path.as_ref().to_path_buf();
        if let Some(parent) = database_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).with_context(|| {
                format!("create RPC request database directory {}", parent.display())
            })?;
        }

        let lock_path = lock_path_for(&database_path);
        let process_lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("open RPC request database lock {}", lock_path.display()))?;
        let process_lock = DatabaseLock::try_acquire(process_lock).with_context(|| {
            format!(
                "RPC request database is already open: {}",
                database_path.display()
            )
        })?;

        let mut connection = Connection::open(&database_path)
            .with_context(|| format!("open RPC request database {}", database_path.display()))?;
        connection.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;

        let schema_version: i64 =
            connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match schema_version {
            0 | 1 | 2 | 3 | SCHEMA_VERSION => {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                transaction.execute_batch(SCHEMA_SQL)?;
                transaction.execute_batch(SESSION_RUN_SCHEMA_SQL)?;
                transaction.execute_batch(SESSION_ARCHIVE_SCHEMA_SQL)?;
                transaction.execute_batch(SESSION_REQUEST_SCHEMA_SQL)?;
                if schema_version != SCHEMA_VERSION {
                    transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                }
                transaction.commit()?;
            }
            version => bail!(
                "unsupported RPC request database schema version {version} in {}",
                database_path.display()
            ),
        }

        let now = now_ms()?;
        connection.execute(
            "UPDATE rpc_requests SET state = 'unknown', updated_at_ms = ?1 WHERE state = 'in_flight'",
            params![now],
        )?;
        connection.execute(
            DELETE_EXPIRED_REQUESTS_SQL,
            params![now.saturating_sub(request_ttl_ms())],
        )?;

        Ok(Self {
            connection: Mutex::new(connection),
            _process_lock: process_lock,
            database_path,
        })
    }

    /// Atomically check a previous claim or persist a new in-flight claim.
    pub(super) fn claim(
        &self,
        session_id: SessionId,
        request_id: &str,
        fingerprint: [u8; 32],
    ) -> Result<PersistentClaim> {
        let now = now_ms()?;
        let expiry = now.saturating_sub(request_ttl_ms());
        let request_key: [u8; 32] = Sha256::digest(request_id.as_bytes()).into();
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

        transaction
            .prepare_cached(DELETE_EXPIRED_REQUESTS_SQL)?
            .execute(params![expiry])?;

        let existing = transaction
            .prepare_cached(
                "SELECT fingerprint, state FROM rpc_requests WHERE session_id = ?1 AND request_key = ?2",
            )?
            .query_row(
                params![session_id.to_string(), request_key.as_slice()],
                |row| {
                    let fingerprint: Vec<u8> = row.get(0)?;
                    let state: String = row.get(1)?;
                    Ok((fingerprint, state))
                },
            )
            .optional()?;

        if let Some((stored_fingerprint, state)) = existing {
            let stored_fingerprint: [u8; 32] = stored_fingerprint
                .try_into()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let result = if stored_fingerprint != fingerprint {
                PersistentClaim::Conflict
            } else {
                PersistentClaim::Existing {
                    fingerprint: stored_fingerprint,
                    state: match state.as_str() {
                        "completed" => ExistingRequestState::CompletedWithoutCachedResponse,
                        // An in-flight row can remain only if the previous
                        // process failed before startup recovery could mark it.
                        "in_flight" | "unknown" => ExistingRequestState::OutcomeUnknownAfterRestart,
                        _ => return Err(rusqlite::Error::InvalidQuery.into()),
                    },
                }
            };
            transaction.commit()?;
            return Ok(result);
        }

        let count: i64 = transaction
            .prepare_cached("SELECT COUNT(*) FROM rpc_requests WHERE session_id = ?1")?
            .query_row(params![session_id.to_string()], |row| row.get(0))?;
        if count >= i64::try_from(RPC_REQUEST_LEDGER_CAPACITY).unwrap_or(i64::MAX) {
            transaction.commit()?;
            return Ok(PersistentClaim::Full);
        }

        transaction
            .prepare_cached(
                "INSERT INTO rpc_requests (session_id, request_key, fingerprint, state, updated_at_ms) VALUES (?1, ?2, ?3, 'in_flight', ?4)",
            )?
            .execute(params![
                session_id.to_string(),
                request_key.as_slice(),
                fingerprint.as_slice(),
                now
            ])?;
        transaction.commit()?;
        Ok(PersistentClaim::New)
    }

    /// Commit a destination ID for a creation request before writing the session file.
    pub(super) fn reserve_session_request(
        &self,
        request_id: &str,
        fingerprint: [u8; 32],
    ) -> Result<SessionRequestReservation> {
        let request_key: [u8; 32] = Sha256::digest(request_id.as_bytes()).into();
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = transaction
            .query_row(
                "SELECT fingerprint, session_id FROM session_requests WHERE request_key = ?1",
                params![request_key.as_slice()],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;

        let reservation = if let Some((stored_fingerprint, session_id)) = existing {
            let stored_fingerprint: [u8; 32] = stored_fingerprint
                .try_into()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            if stored_fingerprint == fingerprint {
                SessionRequestReservation::Reserved(
                    session_id.parse().context("parse reserved session ID")?,
                )
            } else {
                SessionRequestReservation::Conflict
            }
        } else {
            let session_id = SessionId::new();
            transaction.execute(
                "INSERT INTO session_requests (request_key, fingerprint, session_id)
                 VALUES (?1, ?2, ?3)",
                params![
                    request_key.as_slice(),
                    fingerprint.as_slice(),
                    session_id.to_string(),
                ],
            )?;
            SessionRequestReservation::Reserved(session_id)
        };
        transaction.commit()?;
        Ok(reservation)
    }

    /// Mark a claimed request as completed before sending its response.
    ///
    /// The mark is committed without its own fsync: losing it in an OS crash
    /// leaves the claim in flight, which the next start reports as an unknown
    /// outcome, so a retry is still never executed twice. The next durable
    /// commit or checkpoint syncs it with the rest of the log.
    pub(super) fn complete(&self, session_id: SessionId, request_id: &str) -> Result<()> {
        let request_key: [u8; 32] = Sha256::digest(request_id.as_bytes()).into();
        let now = now_ms()?;
        let connection = self.connection()?;
        let changed = with_relaxed_sync(&connection, |connection| {
            Ok(connection
                .prepare_cached(
                    "UPDATE rpc_requests SET state = 'completed', updated_at_ms = ?3 WHERE session_id = ?1 AND request_key = ?2 AND state = 'in_flight'",
                )?
                .execute(params![session_id.to_string(), request_key.as_slice(), now])?)
        })?;
        if changed != 1 {
            bail!(
                "RPC request database has no in-flight claim for session {session_id} request ID {request_id:?}"
            );
        }
        Ok(())
    }

    /// Persist a new run before starting it. The session worker serializes
    /// runs, so any older active marker is from an unrecorded settlement.
    pub(super) fn begin_session_run(&self, session_id: SessionId, run_id: &str) -> Result<()> {
        self.connection()?
            .prepare_cached(
                r#"
            INSERT INTO session_runs (session_id, active_run_id) VALUES (?1, ?2)
            ON CONFLICT (session_id) DO UPDATE SET
                last_run_id = COALESCE(session_runs.active_run_id, session_runs.last_run_id),
                last_outcome = CASE WHEN session_runs.active_run_id IS NOT NULL
                    THEN 'interrupted'
                    ELSE session_runs.last_outcome
                END,
                active_run_id = excluded.active_run_id
            WHERE session_runs.active_run_id IS NOT excluded.active_run_id
            "#,
            )?
            .execute(params![session_id.to_string(), run_id])?;
        Ok(())
    }

    /// Persist the result of the active run and remove its running marker.
    ///
    /// Like a completed request mark, the outcome is committed without its own
    /// fsync: an OS crash that loses it leaves the active marker, which
    /// recovery reports as an interrupted run.
    pub(super) fn complete_session_run(
        &self,
        session_id: SessionId,
        run_id: &str,
        outcome: SessionRunOutcome,
    ) -> Result<()> {
        let outcome = match outcome {
            SessionRunOutcome::Completed => "completed",
            SessionRunOutcome::Aborted => "aborted",
            SessionRunOutcome::Failed => "failed",
            SessionRunOutcome::Interrupted => "interrupted",
        };
        let connection = self.connection()?;
        let changed = with_relaxed_sync(&connection, |connection| {
            Ok(connection
                .prepare_cached(
                    r#"
            UPDATE session_runs
            SET active_run_id = NULL, last_run_id = ?2, last_outcome = ?3
            WHERE session_id = ?1 AND active_run_id = ?2
            "#,
                )?
                .execute(params![session_id.to_string(), run_id, outcome])?)
        })?;
        if changed != 1 {
            bail!("RPC request database has no active run {run_id:?} for session {session_id}");
        }
        Ok(())
    }

    /// Recover the most recent outcome for a session without a live worker.
    /// A leftover active marker means the previous outcome was unknown.
    pub(super) fn recover_session_run(
        &self,
        session_id: SessionId,
    ) -> Result<Option<SessionRunSummary>> {
        let session_id = session_id.to_string();
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            r#"
            UPDATE session_runs
            SET last_run_id = active_run_id, last_outcome = 'interrupted', active_run_id = NULL
            WHERE session_id = ?1 AND active_run_id IS NOT NULL
            "#,
            params![session_id],
        )?;
        let summary = transaction
            .query_row(
                "SELECT last_run_id, last_outcome FROM session_runs WHERE session_id = ?1 AND last_run_id IS NOT NULL",
                params![session_id],
                |row| {
                    let run_id = row.get(0)?;
                    let outcome = match row.get::<_, String>(1)?.as_str() {
                        "completed" => SessionRunOutcome::Completed,
                        "aborted" => SessionRunOutcome::Aborted,
                        "failed" => SessionRunOutcome::Failed,
                        "interrupted" => SessionRunOutcome::Interrupted,
                        _ => return Err(rusqlite::Error::InvalidQuery),
                    };
                    Ok(SessionRunSummary {
                        run_id,
                        outcome,
                        silent: false,
                    })
                },
            )
            .optional()?;
        transaction.commit()?;
        Ok(summary)
    }

    /// Remember IDs removed by the Core so retries or imports cannot restore them.
    pub(super) fn retire_session(&self, id: SessionId) -> Result<()> {
        self.connection()?.execute(
            "INSERT INTO session_request_tombstones (session_id)
             VALUES (?1)
             ON CONFLICT (session_id) DO NOTHING",
            params![id.to_string()],
        )?;
        Ok(())
    }

    pub(super) fn session_retired(&self, id: SessionId) -> Result<bool> {
        Ok(self.connection()?.query_row(
            "SELECT EXISTS (SELECT 1 FROM session_request_tombstones WHERE session_id = ?1)",
            params![id.to_string()],
            |row| row.get(0),
        )?)
    }

    pub(super) fn session_id_reserved(&self, id: SessionId) -> Result<bool> {
        Ok(self.connection()?.query_row(
            "SELECT EXISTS (SELECT 1 FROM session_requests WHERE session_id = ?1)",
            params![id.to_string()],
            |row| row.get(0),
        )?)
    }

    /// Archive a session and return its original archive time on retries.
    pub(super) fn archive_session(&self, session_id: SessionId) -> Result<u64> {
        let session_id = session_id.to_string();
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO session_archives (session_id, archived_at_ms) VALUES (?1, ?2)
             ON CONFLICT (session_id) DO NOTHING",
            params![session_id, now_ms()?],
        )?;
        let archived_at = transaction.query_row(
            "SELECT archived_at_ms FROM session_archives WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;
        transaction.commit()?;
        Ok(archived_at)
    }

    /// Restore a session to the active catalog.
    pub(super) fn restore_session(&self, session_id: SessionId) -> Result<()> {
        self.connection()?.execute(
            "DELETE FROM session_archives WHERE session_id = ?1",
            params![session_id.to_string()],
        )?;
        Ok(())
    }

    /// Read the archive marker for one session.
    pub(super) fn archived_at(&self, session_id: SessionId) -> Result<Option<u64>> {
        Ok(self
            .connection()?
            .prepare_cached("SELECT archived_at_ms FROM session_archives WHERE session_id = ?1")?
            .query_row(params![session_id.to_string()], |row| row.get(0))
            .optional()?)
    }

    /// Load the archived sessions and their timestamps for catalog filtering.
    pub(super) fn archived_sessions(&self) -> Result<HashMap<SessionId, u64>> {
        let connection = self.connection()?;
        let mut statement =
            connection.prepare("SELECT session_id, archived_at_ms FROM session_archives")?;
        let rows = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))?;
        rows.map(|row| {
            let (id, archived_at) = row?;
            let session_id = id.parse().context("parse archived session ID")?;
            Ok((session_id, archived_at))
        })
        .collect()
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.connection.lock().map_err(|error| {
            anyhow::anyhow!(
                "RPC request database mutex poisoned for {}: {error}",
                self.database_path.display()
            )
        })
    }
}

/// Commit `write` with `synchronous=NORMAL`, then restore the connection's
/// `FULL` durability.
///
/// In WAL mode a `NORMAL` commit is not synced on its own; the next `FULL`
/// commit or checkpoint syncs the log including it. Use this only for writes
/// whose loss in an OS crash degrades to a state the store already reports
/// safely.
fn with_relaxed_sync<T>(
    connection: &Connection,
    write: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    // SQLite numbers the levels: 1 is NORMAL and 2 is FULL.
    connection.pragma_update(None, "synchronous", 1)?;
    let result = write(connection);
    let restored = connection.pragma_update(None, "synchronous", 2);
    let value = result?;
    restored?;
    Ok(value)
}

fn lock_path_for(database_path: &Path) -> PathBuf {
    let mut path = database_path.as_os_str().to_owned();
    path.push(".lock");
    PathBuf::from(path)
}

fn now_ms() -> Result<i64> {
    let milliseconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_millis();
    i64::try_from(milliseconds).context("system time is outside the SQLite timestamp range")
}

fn request_ttl_ms() -> i64 {
    i64::try_from(RPC_REQUEST_LEDGER_TTL.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_can_retry_after_the_previous_owner_closes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("requests.sqlite");
        let owner = RpcRequestStore::open(&path).unwrap();
        let next = RpcRequestStoreFactory::new(&path);
        assert!(next.open().is_err());
        drop(owner);
        let open = next.open().unwrap();
        assert!(Arc::ptr_eq(&open, &next.clone().open().unwrap()));
    }

    #[test]
    fn upgrades_version_one_and_preserves_request_claims() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("requests.sqlite");
        let session_id = SessionId::new();
        let request_id = "existing-request";
        let fingerprint = [42; 32];
        {
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch(SCHEMA_SQL).unwrap();
            connection.pragma_update(None, "user_version", 1).unwrap();
            let request_key: [u8; 32] = Sha256::digest(request_id.as_bytes()).into();
            connection
                .execute(
                    r#"
                    INSERT INTO rpc_requests (session_id, request_key, fingerprint, state, updated_at_ms)
                    VALUES (?1, ?2, ?3, 'completed', ?4)
                    "#,
                    params![
                        session_id.to_string(),
                        request_key.as_slice(),
                        fingerprint.as_slice(),
                        now_ms().unwrap(),
                    ],
                )
                .unwrap();
        }

        let store = RpcRequestStore::open(&path).unwrap();
        let version: i64 = store
            .connection()
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert!(matches!(
            store.claim(session_id, request_id, fingerprint).unwrap(),
            PersistentClaim::Existing {
                fingerprint: stored,
                state: ExistingRequestState::CompletedWithoutCachedResponse
            } if stored == fingerprint
        ));
        assert_eq!(store.recover_session_run(session_id).unwrap(), None);
        store.begin_session_run(session_id, "new-run").unwrap();
    }

    #[test]
    fn upgrades_version_two_and_preserves_request_claims_and_run_outcomes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("requests.sqlite");
        let session_id = SessionId::new();
        let request_id = "existing-request";
        let fingerprint = [57; 32];
        let run_id = "finished-run";
        {
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch(SCHEMA_SQL).unwrap();
            connection.execute_batch(SESSION_RUN_SCHEMA_SQL).unwrap();
            connection.pragma_update(None, "user_version", 2).unwrap();
            let request_key: [u8; 32] = Sha256::digest(request_id.as_bytes()).into();
            connection
                .execute(
                    "INSERT INTO rpc_requests (session_id, request_key, fingerprint, state, updated_at_ms)
                     VALUES (?1, ?2, ?3, 'completed', ?4)",
                    params![
                        session_id.to_string(),
                        request_key.as_slice(),
                        fingerprint.as_slice(),
                        now_ms().unwrap(),
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO session_runs (session_id, last_run_id, last_outcome)
                     VALUES (?1, ?2, 'aborted')",
                    params![session_id.to_string(), run_id],
                )
                .unwrap();
        }

        let store = RpcRequestStore::open(&path).unwrap();
        let version: i64 = store
            .connection()
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert!(store.archived_sessions().unwrap().is_empty());
        store.archive_session(session_id).unwrap();
        store.restore_session(session_id).unwrap();
        assert!(matches!(
            store.claim(session_id, request_id, fingerprint).unwrap(),
            PersistentClaim::Existing {
                fingerprint: stored,
                state: ExistingRequestState::CompletedWithoutCachedResponse
            } if stored == fingerprint
        ));
        assert_eq!(
            store.recover_session_run(session_id).unwrap(),
            Some(SessionRunSummary {
                run_id: run_id.to_owned(),
                outcome: SessionRunOutcome::Aborted,
                silent: false,
            })
        );
    }

    #[test]
    fn upgrades_version_three_and_preserves_runtime_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("requests.sqlite");
        let session_id = SessionId::new();
        let request_id = "existing-request";
        let fingerprint = [63; 32];
        let run_id = "finished-run";
        let archived_at = 123;
        {
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch(SCHEMA_SQL).unwrap();
            connection.execute_batch(SESSION_RUN_SCHEMA_SQL).unwrap();
            connection
                .execute_batch(SESSION_ARCHIVE_SCHEMA_SQL)
                .unwrap();
            connection.pragma_update(None, "user_version", 3).unwrap();
            let request_key: [u8; 32] = Sha256::digest(request_id.as_bytes()).into();
            let session_id = session_id.to_string();
            connection
                .execute(
                    "INSERT INTO rpc_requests (session_id, request_key, fingerprint, state, updated_at_ms)
                     VALUES (?1, ?2, ?3, 'completed', ?4)",
                    params![
                        session_id,
                        request_key.as_slice(),
                        fingerprint.as_slice(),
                        now_ms().unwrap(),
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO session_runs (session_id, last_run_id, last_outcome)
                     VALUES (?1, ?2, 'completed')",
                    params![session_id, run_id],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO session_archives (session_id, archived_at_ms) VALUES (?1, ?2)",
                    params![session_id, archived_at],
                )
                .unwrap();
        }

        let store = RpcRequestStore::open(&path).unwrap();
        let version: i64 = store
            .connection()
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert!(matches!(
            store.claim(session_id, request_id, fingerprint).unwrap(),
            PersistentClaim::Existing {
                fingerprint: stored,
                state: ExistingRequestState::CompletedWithoutCachedResponse
            } if stored == fingerprint
        ));
        assert_eq!(
            store.recover_session_run(session_id).unwrap(),
            Some(SessionRunSummary {
                run_id: run_id.to_owned(),
                outcome: SessionRunOutcome::Completed,
                silent: false,
            })
        );
        assert_eq!(store.archived_at(session_id).unwrap(), Some(archived_at));
        assert!(matches!(
            store.reserve_session_request(request_id, fingerprint).unwrap(),
            SessionRequestReservation::Reserved(id) if id != session_id
        ));
    }

    #[test]
    fn reserves_one_session_id_per_request_across_restarts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("requests.sqlite");
        let fingerprint = [91; 32];
        let request_id = "create-or-fork";
        let first = {
            let store = RpcRequestStore::open(&path).unwrap();
            let first = store
                .reserve_session_request(request_id, fingerprint)
                .unwrap();
            assert!(matches!(first, SessionRequestReservation::Reserved(_)));
            assert_eq!(
                store
                    .reserve_session_request(request_id, fingerprint)
                    .unwrap(),
                first
            );
            first
        };

        let store = RpcRequestStore::open(&path).unwrap();
        assert_eq!(
            store.reserve_session_request(request_id, [92; 32]).unwrap(),
            SessionRequestReservation::Conflict
        );
        assert_eq!(
            store
                .reserve_session_request(request_id, fingerprint)
                .unwrap(),
            first
        );
        let second = store
            .reserve_session_request("another-request", fingerprint)
            .unwrap();
        assert!(matches!(second, SessionRequestReservation::Reserved(_)));
        assert_ne!(first, second);
        assert_eq!(
            store
                .reserve_session_request("another-request", fingerprint)
                .unwrap(),
            second
        );
    }

    #[test]
    fn persists_archive_markers_and_preserves_the_first_archive_time() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("requests.sqlite");
        let first = SessionId::new();
        let second = SessionId::new();
        let first_archived_at = 42;
        let second_archived_at = {
            let store = RpcRequestStore::open(&path).unwrap();
            store
                .connection()
                .unwrap()
                .execute(
                    "INSERT INTO session_archives (session_id, archived_at_ms) VALUES (?1, ?2)",
                    params![first.to_string(), first_archived_at],
                )
                .unwrap();
            assert_eq!(store.archive_session(first).unwrap(), first_archived_at);
            assert_eq!(store.archived_at(second).unwrap(), None);
            let archived_at = store.archive_session(second).unwrap();
            assert!(archived_at > 0);
            archived_at
        };

        {
            let store = RpcRequestStore::open(&path).unwrap();
            assert_eq!(store.archived_at(first).unwrap(), Some(first_archived_at));
            assert_eq!(
                store.archived_sessions().unwrap(),
                HashMap::from([(first, first_archived_at), (second, second_archived_at)])
            );
            store.restore_session(first).unwrap();
            store.restore_session(first).unwrap();
            assert_eq!(store.archived_at(first).unwrap(), None);
        }

        let store = RpcRequestStore::open(&path).unwrap();
        assert_eq!(
            store.archived_sessions().unwrap(),
            HashMap::from([(second, second_archived_at)])
        );
    }

    #[test]
    fn recovers_an_interrupted_run_and_preserves_another_sessions_outcome() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("requests.sqlite");
        let interrupted = SessionId::new();
        let finished = SessionId::new();
        {
            let store = RpcRequestStore::open(&path).unwrap();
            store.begin_session_run(interrupted, "unfinished").unwrap();
            store.begin_session_run(finished, "failed").unwrap();
            store
                .complete_session_run(finished, "failed", SessionRunOutcome::Failed)
                .unwrap();
        }

        let store = RpcRequestStore::open(&path).unwrap();
        let result = Some(SessionRunSummary {
            run_id: "unfinished".to_owned(),
            outcome: SessionRunOutcome::Interrupted,
            silent: false,
        });
        assert_eq!(store.recover_session_run(interrupted).unwrap(), result);
        assert_eq!(store.recover_session_run(interrupted).unwrap(), result);
        assert!(
            store
                .complete_session_run(interrupted, "unfinished", SessionRunOutcome::Completed)
                .is_err()
        );
        assert_eq!(
            store.recover_session_run(finished).unwrap(),
            Some(SessionRunSummary {
                run_id: "failed".to_owned(),
                outcome: SessionRunOutcome::Failed,
                silent: false,
            })
        );
    }

    #[test]
    fn completion_restores_full_durability_and_settled_claims_expire() {
        let directory = tempfile::tempdir().unwrap();
        let store = RpcRequestStore::open(directory.path().join("requests.sqlite")).unwrap();
        let session_id = SessionId::new();
        assert!(matches!(
            store.claim(session_id, "first", [1; 32]).unwrap(),
            PersistentClaim::New
        ));
        store.complete(session_id, "first").unwrap();
        let synchronous: i64 = store
            .connection()
            .unwrap()
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        assert_eq!(synchronous, 2, "claims keep FULL durability");
        assert!(matches!(
            store.claim(session_id, "first", [1; 32]).unwrap(),
            PersistentClaim::Existing {
                state: ExistingRequestState::CompletedWithoutCachedResponse,
                ..
            }
        ));

        // Age the settled claim past the replay window; the next claim drops
        // it while an in-flight claim stays.
        store
            .connection()
            .unwrap()
            .execute("UPDATE rpc_requests SET updated_at_ms = 0", params![])
            .unwrap();
        assert!(matches!(
            store.claim(session_id, "second", [2; 32]).unwrap(),
            PersistentClaim::New
        ));
        store
            .connection()
            .unwrap()
            .execute("UPDATE rpc_requests SET updated_at_ms = 0", params![])
            .unwrap();
        assert!(matches!(
            store.claim(session_id, "third", [3; 32]).unwrap(),
            PersistentClaim::New
        ));
        let remaining: i64 = store
            .connection()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM rpc_requests", params![], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(remaining, 2, "only the in-flight claims remain");
    }

    #[test]
    fn retains_the_previous_result_and_rejects_stale_completion() {
        let directory = tempfile::tempdir().unwrap();
        let store = RpcRequestStore::open(directory.path().join("requests.sqlite")).unwrap();
        let session_id = SessionId::new();

        store.begin_session_run(session_id, "finished").unwrap();
        store
            .complete_session_run(session_id, "finished", SessionRunOutcome::Aborted)
            .unwrap();
        store.begin_session_run(session_id, "current").unwrap();
        store.begin_session_run(session_id, "current").unwrap();
        let markers = || {
            store
                .connection()
                .unwrap()
                .query_row(
                    "SELECT active_run_id, last_run_id, last_outcome FROM session_runs WHERE session_id = ?1",
                    params![session_id.to_string()],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
                )
                .unwrap()
        };
        assert_eq!(
            markers(),
            ("current".into(), "finished".into(), "aborted".into())
        );

        store.begin_session_run(session_id, "replacement").unwrap();
        assert_eq!(
            markers(),
            ("replacement".into(), "current".into(), "interrupted".into())
        );
        assert!(
            store
                .complete_session_run(session_id, "current", SessionRunOutcome::Failed)
                .is_err()
        );
        store
            .complete_session_run(session_id, "replacement", SessionRunOutcome::Completed)
            .unwrap();
        assert_eq!(
            store.recover_session_run(session_id).unwrap(),
            Some(SessionRunSummary {
                run_id: "replacement".to_owned(),
                outcome: SessionRunOutcome::Completed,
                silent: false,
            })
        );
    }
}
