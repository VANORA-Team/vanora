//! Persistent RPC request claims and session lifecycle metadata.
//!
//! SQLite holds request fingerprints, creation reservations, run outcomes,
//! and archives. The in-memory ledger handles replaying RPC responses within
//! the same server process.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::protocol::{SessionRunOutcome, SessionRunSummary};
use crate::runtime::{SessionId, storage::state};
use crate::server::sync::CoreDatabase;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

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
    core: CoreDatabase,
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
        let core = CoreDatabase::acquire(database_path.as_ref())?;
        let connection = state::open(core.path())?;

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
            core,
        })
    }

    pub(super) fn core(&self) -> &CoreDatabase {
        &self.core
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
        self.reserve_session_request_with_id(request_id, fingerprint, None)
    }

    /// Commit an already known destination ID (for example a resumed session)
    /// for an idempotent request. A retry with the same fingerprint returns the
    /// stored ID; different parameters conflict.
    pub(super) fn reserve_existing_session_request(
        &self,
        request_id: &str,
        fingerprint: [u8; 32],
        session_id: SessionId,
    ) -> Result<SessionRequestReservation> {
        self.reserve_session_request_with_id(request_id, fingerprint, Some(session_id))
    }

    fn reserve_session_request_with_id(
        &self,
        request_id: &str,
        fingerprint: [u8; 32],
        preferred_id: Option<SessionId>,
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
            let session_id = preferred_id.unwrap_or_else(SessionId::new);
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

    fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.connection.lock().map_err(|error| {
            anyhow::anyhow!(
                "RPC request database mutex poisoned for {}: {error}",
                self.core.path().display()
            )
        })
    }
}

/// The archive marks of the user's saved sessions.
///
/// They live in the user's state database, beside the saved sessions they
/// describe, rather than in a Core's own runtime database: every Core of the
/// user, a private one (`--no-daemon`, a headless run) included, shows the
/// same archive and keeps what it archives. Unlike the runtime metadata, they
/// need no owner, so any Core opens the database for them.
pub(super) struct SessionArchives {
    database_path: PathBuf,
    connection: Mutex<Option<Connection>>,
}

impl SessionArchives {
    pub(super) fn new(database_path: impl Into<PathBuf>) -> Self {
        Self {
            database_path: database_path.into(),
            connection: Mutex::new(None),
        }
    }

    /// Runs `use_database` on the archive database, opening it on first use.
    ///
    /// Only archiving creates the database. Until then it reads as holding
    /// no archive marks, so looking a session up never creates the user's
    /// state directory, which may be one a caller expects to stay missing.
    fn with_connection<T>(
        &self,
        create: bool,
        use_database: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<Option<T>> {
        let mut connection = self.connection.lock().map_err(|error| {
            anyhow::anyhow!(
                "session archive database mutex poisoned for {}: {error}",
                self.database_path.display()
            )
        })?;
        if connection.is_none() {
            if !create && !self.database_path.try_exists()? {
                return Ok(None);
            }
            *connection = Some(state::open(&self.database_path)?);
        }
        use_database(connection.as_mut().expect("the connection was just opened")).map(Some)
    }

    /// Archive a session and return its original archive time on retries.
    pub(super) fn archive_session(&self, session_id: SessionId) -> Result<u64> {
        let session_id = session_id.to_string();
        self.with_connection(true, |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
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
        })
        .map(|archived_at| archived_at.expect("archiving opens the database"))
    }

    /// Restore a session to the active catalog.
    pub(super) fn restore_session(&self, session_id: SessionId) -> Result<()> {
        self.with_connection(false, |connection| {
            connection.execute(
                "DELETE FROM session_archives WHERE session_id = ?1",
                params![session_id.to_string()],
            )?;
            Ok(())
        })?;
        Ok(())
    }

    /// Read the archive marker for one session.
    pub(super) fn archived_at(&self, session_id: SessionId) -> Result<Option<u64>> {
        self.with_connection(false, |connection| {
            Ok(connection
                .prepare_cached(
                    "SELECT archived_at_ms FROM session_archives WHERE session_id = ?1",
                )?
                .query_row(params![session_id.to_string()], |row| row.get(0))
                .optional()?)
        })
        .map(Option::flatten)
    }

    /// Load the archived sessions and their timestamps for catalog filtering.
    pub(super) fn archived_sessions(&self) -> Result<HashMap<SessionId, u64>> {
        self.with_connection(false, |connection| {
            let mut statement =
                connection.prepare("SELECT session_id, archived_at_ms FROM session_archives")?;
            let rows =
                statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))?;
            rows.map(|row| {
                let (id, archived_at) = row?;
                let session_id = id.parse().context("parse archived session ID")?;
                Ok((session_id, archived_at))
            })
            .collect()
        })
        .map(Option::unwrap_or_default)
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

pub(super) fn initialize_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(SCHEMA_SQL)?;
    connection.execute_batch(SESSION_RUN_SCHEMA_SQL)?;
    connection.execute_batch(SESSION_ARCHIVE_SCHEMA_SQL)?;
    connection.execute_batch(SESSION_REQUEST_SCHEMA_SQL)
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
    fn upgrades_version_one_and_preserves_request_claims() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rpc-requests.sqlite");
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

        crate::runtime::storage::migration::migrate(directory.path(), None).unwrap();
        let store = RpcRequestStore::open(state::path(directory.path())).unwrap();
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
        let path = directory.path().join("rpc-requests.sqlite");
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

        crate::runtime::storage::migration::migrate(directory.path(), None).unwrap();
        let store = RpcRequestStore::open(state::path(directory.path())).unwrap();
        let archives = SessionArchives::new(state::path(directory.path()));
        assert!(archives.archived_sessions().unwrap().is_empty());
        archives.archive_session(session_id).unwrap();
        archives.restore_session(session_id).unwrap();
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
        let path = directory.path().join("rpc-requests.sqlite");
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

        crate::runtime::storage::migration::migrate(directory.path(), None).unwrap();
        let store = RpcRequestStore::open(state::path(directory.path())).unwrap();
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
        assert_eq!(
            SessionArchives::new(state::path(directory.path()))
                .archived_at(session_id)
                .unwrap(),
            Some(archived_at)
        );
        assert!(matches!(
            store.reserve_session_request(request_id, fingerprint).unwrap(),
            SessionRequestReservation::Reserved(id) if id != session_id
        ));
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

        store.begin_session_run(session_id, "replacement").unwrap();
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
