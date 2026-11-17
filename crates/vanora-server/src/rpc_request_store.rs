//! Durable request-ID claims for server RPC idempotency.
//!
//! The store keeps only request fingerprints and lifecycle metadata. RPC
//! prompts and replay responses stay out of SQLite; the in-memory ledger
//! remains responsible for same-process response replay.

use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use vanora_core::SessionId;

const SCHEMA_VERSION: i64 = 1;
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

/// One process-owned SQLite database shared by every session worker.
///
/// Its exclusive lock prevents two server processes from claiming the same
/// request IDs against a shared session directory.
pub(super) struct RpcRequestStore {
    connection: Mutex<Connection>,
    _process_lock: File,
    database_path: PathBuf,
}

/// Lazily opened database shared by cloned supervisors.
#[derive(Clone)]
pub(super) struct RpcRequestStoreFactory {
    database_path: PathBuf,
    store: Arc<OnceLock<std::result::Result<Arc<RpcRequestStore>, String>>>,
}

impl RpcRequestStoreFactory {
    pub(super) fn new(database_path: impl Into<PathBuf>) -> Self {
        Self {
            database_path: database_path.into(),
            store: Arc::new(OnceLock::new()),
        }
    }

    pub(super) fn open(&self) -> Result<Arc<RpcRequestStore>> {
        self.store
            .get_or_init(|| {
                RpcRequestStore::open(&self.database_path)
                    .map(Arc::new)
                    .map_err(|error| format!("{error:#}"))
            })
            .clone()
            .map_err(anyhow::Error::msg)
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
        FileExt::try_lock_exclusive(&process_lock).with_context(|| {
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
            0 => {
                connection.execute_batch(SCHEMA_SQL)?;
                connection.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            SCHEMA_VERSION => connection.execute_batch(SCHEMA_SQL)?,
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
            "DELETE FROM rpc_requests WHERE state != 'in_flight' AND updated_at_ms <= ?1",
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

        transaction.execute(
            "DELETE FROM rpc_requests WHERE state != 'in_flight' AND updated_at_ms <= ?1",
            params![expiry],
        )?;

        let existing = transaction
            .query_row(
                "SELECT fingerprint, state FROM rpc_requests WHERE session_id = ?1 AND request_key = ?2",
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

        let count: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM rpc_requests WHERE session_id = ?1",
            params![session_id.to_string()],
            |row| row.get(0),
        )?;
        if count >= i64::try_from(RPC_REQUEST_LEDGER_CAPACITY).unwrap_or(i64::MAX) {
            transaction.commit()?;
            return Ok(PersistentClaim::Full);
        }

        transaction.execute(
            "INSERT INTO rpc_requests (session_id, request_key, fingerprint, state, updated_at_ms) VALUES (?1, ?2, ?3, 'in_flight', ?4)",
            params![session_id.to_string(), request_key.as_slice(), fingerprint.as_slice(), now],
        )?;
        transaction.commit()?;
        Ok(PersistentClaim::New)
    }

    /// Mark a claimed request as completed before sending its response.
    pub(super) fn complete(&self, session_id: SessionId, request_id: &str) -> Result<()> {
        let request_key: [u8; 32] = Sha256::digest(request_id.as_bytes()).into();
        let changed = self.connection()?.execute(
            "UPDATE rpc_requests SET state = 'completed', updated_at_ms = ?3 WHERE session_id = ?1 AND request_key = ?2 AND state = 'in_flight'",
            params![session_id.to_string(), request_key.as_slice(), now_ms()?],
        )?;
        if changed != 1 {
            bail!(
                "RPC request database has no in-flight claim for session {session_id} request ID {request_id:?}"
            );
        }
        Ok(())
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
