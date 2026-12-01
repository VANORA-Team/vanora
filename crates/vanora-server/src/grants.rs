//! Persistent bearer grants for access to individual Vanora sessions.
//!
//! The caller supplies the database path, normally below its `.vanora` data
//! directory. Raw bearer tokens are returned only by [`SessionGrantStore::create`];
//! the database stores only their SHA-256 digests.

use std::{
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Mutex, MutexGuard, atomic::AtomicI64},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::sync::DatabaseLock;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use vanora_core::SessionId;

const SCHEMA_VERSION: i64 = 2;
const BEARER_TOKEN_PREFIX: &str = "vgr_";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS session_grants (
    grant_id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL,
    permission TEXT NOT NULL CHECK (permission IN ('view', 'full')),
    token_hash BLOB NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    revoked_at_ms INTEGER CHECK (revoked_at_ms IS NULL OR revoked_at_ms >= 0),
    expires_at_ms INTEGER CHECK (expires_at_ms IS NULL OR expires_at_ms >= 0)
);
CREATE INDEX IF NOT EXISTS session_grants_by_active_session
    ON session_grants(session_id, created_at_ms, grant_id)
    WHERE revoked_at_ms IS NULL;
"#;

/// Stable identifier for a session grant.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct SessionGrantId(Uuid);

impl SessionGrantId {
    fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl std::fmt::Display for SessionGrantId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl FromStr for SessionGrantId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(value).map(Self)
    }
}

/// Access granted by a bearer token to one session.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SessionGrantPermission {
    View,
    Full,
}

impl SessionGrantPermission {
    const fn as_db_value(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Full => "full",
        }
    }
}

impl FromStr for SessionGrantPermission {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "view" => Ok(Self::View),
            "full" => Ok(Self::Full),
            _ => bail!("unknown session grant permission {value:?}"),
        }
    }
}

/// Persisted grant metadata. This contains no bearer token or token digest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct SessionGrant {
    pub(crate) id: SessionGrantId,
    pub(crate) session_id: SessionId,
    pub(crate) permission: SessionGrantPermission,
    pub(crate) created_at_ms: u64,
    pub(crate) revoked_at_ms: Option<u64>,
    pub(crate) expires_at_ms: Option<u64>,
}

/// Grant metadata and the one-time bearer token returned at creation.
///
/// This intentionally does not implement `Debug`, so formatting the return
/// value cannot accidentally print the bearer credential.
pub(crate) struct CreatedSessionGrant {
    pub(crate) grant: SessionGrant,
    pub(crate) bearer_token: String,
}

/// SQLite-backed session grants. One exclusive lock file prevents multiple
/// server processes from opening the same grant database; a mutex serializes
/// connection access among tasks in this process.
pub(crate) struct SessionGrantStore {
    // Keep the connection alive until before the process lock is released.
    connection: Mutex<Connection>,
    _process_lock: DatabaseLock,
    database_path: PathBuf,
    pub(crate) last_pairing_cleanup_ms: AtomicI64,
}

impl SessionGrantStore {
    /// Open or initialize the grant database at `database_path`.
    ///
    /// The parent directory is created if needed. Callers should pass a path
    /// inside the intended `.vanora` data directory.
    pub(crate) fn open(database_path: impl AsRef<Path>) -> Result<Self> {
        let database_path = database_path.as_ref().to_path_buf();
        if let Some(parent) = database_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).with_context(|| {
                format!("create grants database directory {}", parent.display())
            })?;
        }

        let lock_path = lock_path_for(&database_path);
        let process_lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("open grants database lock {}", lock_path.display()))?;
        let process_lock = DatabaseLock::try_acquire(process_lock).with_context(|| {
            format!(
                "grants database is already open: {}",
                database_path.display()
            )
        })?;

        let mut connection = Connection::open(&database_path)
            .with_context(|| format!("open grants database {}", database_path.display()))?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
        initialize_schema(&mut connection)?;
        connection.execute_batch(crate::pairing::SCHEMA_SQL)?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS desktop_shared_sessions (session_id TEXT PRIMARY KEY NOT NULL); \
             CREATE INDEX IF NOT EXISTS session_grants_by_full_session \
             ON session_grants(session_id) WHERE permission = 'full';",
        )?;

        Ok(Self {
            connection: Mutex::new(connection),
            _process_lock: process_lock,
            database_path,
            last_pairing_cleanup_ms: AtomicI64::new(0),
        })
    }

    /// Create an active grant and return its random bearer token once.
    pub(crate) fn create(
        &self,
        session_id: SessionId,
        permission: SessionGrantPermission,
        expires_in_ms: Option<u64>,
    ) -> Result<CreatedSessionGrant> {
        let id = SessionGrantId::new();
        let bearer_token = new_bearer_token();
        let digest = token_digest(&bearer_token);
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let created_at_ms = now_ms()?;
        let expires_at_ms = expires_in_ms
            .map(|duration| checked_expiry_at_ms(created_at_ms, duration))
            .transpose()?;

        transaction
            .execute(
                "INSERT INTO session_grants \
                    (grant_id, session_id, permission, token_hash, created_at_ms, revoked_at_ms, expires_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6)",
                params![
                    id.to_string(),
                    session_id.to_string(),
                    permission.as_db_value(),
                    digest.as_slice(),
                    created_at_ms,
                    expires_at_ms,
                ],
            )
            .with_context(|| {
                format!(
                    "persist grant for session {session_id} in {}",
                    self.database_path.display()
                )
            })?;
        transaction.commit()?;

        Ok(CreatedSessionGrant {
            grant: SessionGrant {
                id,
                session_id,
                permission,
                created_at_ms: created_at_ms as u64,
                revoked_at_ms: None,
                expires_at_ms: expires_at_ms.map(|timestamp| timestamp as u64),
            },
            bearer_token,
        })
    }

    /// Resolve an active grant by its bearer token.
    pub(crate) fn lookup_token(&self, token: &str) -> Result<Option<SessionGrant>> {
        let digest = token_digest(token);
        let connection = self.connection()?;
        let now_ms = now_ms()?;
        // Every grant-authenticated RPC and connection recheck runs this, so
        // its prepared statement is cached on the connection.
        let raw = connection
            .prepare_cached(
                "SELECT grant_id, session_id, permission, created_at_ms, revoked_at_ms, expires_at_ms \
                 FROM session_grants \
                 WHERE token_hash = ?1 AND revoked_at_ms IS NULL \
                   AND (expires_at_ms IS NULL OR expires_at_ms > ?2)",
            )?
            .query_row(params![digest.as_slice(), now_ms], read_grant_row)
            .optional()
            .with_context(|| {
                format!("look up session grant in {}", self.database_path.display())
            })?;
        raw.map(RawSessionGrant::decode).transpose()
    }

    /// List all active grants for `session_id`, ordered by creation time.
    pub(crate) fn list_active_grants_for_session(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<SessionGrant>> {
        let connection = self.connection()?;
        let now_ms = now_ms()?;
        let mut statement = connection.prepare(
            "SELECT grant_id, session_id, permission, created_at_ms, revoked_at_ms, expires_at_ms \
             FROM session_grants \
             WHERE session_id = ?1 AND revoked_at_ms IS NULL \
               AND (expires_at_ms IS NULL OR expires_at_ms > ?2) \
             ORDER BY created_at_ms, grant_id",
        )?;
        let rows = statement.query_map(params![session_id.to_string(), now_ms], read_grant_row)?;
        rows.map(|row| RawSessionGrant::decode(row?)).collect()
    }

    pub(crate) fn desktop_access_restricted(&self, session_id: SessionId) -> Result<bool> {
        Ok(self
            .connection()?
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM desktop_shared_sessions WHERE session_id = ?1) \
             OR EXISTS(SELECT 1 FROM session_grants WHERE session_id = ?1 AND permission = 'full')",
            )?
            .query_row(params![session_id.to_string()], |row| row.get(0))?)
    }

    pub(crate) fn record_desktop_shared_session(&self, session_id: SessionId) -> Result<()> {
        self.connection()?
            .prepare_cached(
                "INSERT OR IGNORE INTO desktop_shared_sessions (session_id) VALUES (?1)",
            )?
            .execute(params![session_id.to_string()])?;
        Ok(())
    }

    /// List session IDs accessible through `token`, excluding revoked grants.
    pub(crate) fn list_session_ids_for_token(&self, token: &str) -> Result<Vec<SessionId>> {
        let digest = token_digest(token);
        let connection = self.connection()?;
        let now_ms = now_ms()?;
        let mut statement = connection.prepare(
            "SELECT DISTINCT session_id \
             FROM session_grants \
             WHERE token_hash = ?1 AND revoked_at_ms IS NULL \
               AND (expires_at_ms IS NULL OR expires_at_ms > ?2) \
             ORDER BY session_id",
        )?;
        let rows = statement.query_map(params![digest.as_slice(), now_ms], |row| {
            row.get::<_, String>(0)
        })?;
        rows.map(|row| {
            let raw_id = row?;
            SessionId::from_str(&raw_id).with_context(|| {
                format!(
                    "decode session ID stored in {}",
                    self.database_path.display()
                )
            })
        })
        .collect()
    }

    /// Revoke a grant. Returns `false` if it does not exist or was revoked.
    pub(crate) fn revoke(&self, id: SessionGrantId) -> Result<bool> {
        let revoked_at_ms = now_ms()?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
            "UPDATE session_grants SET revoked_at_ms = ?2 \
             WHERE grant_id = ?1 AND revoked_at_ms IS NULL",
            params![id.to_string(), revoked_at_ms],
        )?;
        transaction.commit()?;
        Ok(changed != 0)
    }

    pub(crate) fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.connection.lock().map_err(|_| {
            anyhow::anyhow!(
                "grants database connection lock was poisoned: {}",
                self.database_path.display()
            )
        })
    }
}

struct RawSessionGrant {
    id: String,
    session_id: String,
    permission: String,
    created_at_ms: i64,
    revoked_at_ms: Option<i64>,
    expires_at_ms: Option<i64>,
}

impl RawSessionGrant {
    fn decode(self) -> Result<SessionGrant> {
        let id = Uuid::parse_str(&self.id)
            .with_context(|| format!("invalid grant ID {:?} in grants database", self.id))?;
        let session_id = SessionId::from_str(&self.session_id).with_context(|| {
            format!(
                "invalid session ID {:?} in grants database",
                self.session_id
            )
        })?;
        let created_at_ms = u64::try_from(self.created_at_ms)
            .context("negative creation timestamp in grants database")?;
        let revoked_at_ms = self
            .revoked_at_ms
            .map(u64::try_from)
            .transpose()
            .context("negative revocation timestamp in grants database")?;
        let expires_at_ms = self
            .expires_at_ms
            .map(u64::try_from)
            .transpose()
            .context("negative expiration timestamp in grants database")?;

        Ok(SessionGrant {
            id: SessionGrantId(id),
            session_id,
            permission: SessionGrantPermission::from_str(&self.permission)?,
            created_at_ms,
            revoked_at_ms,
            expires_at_ms,
        })
    }
}

fn read_grant_row(row: &Row<'_>) -> rusqlite::Result<RawSessionGrant> {
    Ok(RawSessionGrant {
        id: row.get(0)?,
        session_id: row.get(1)?,
        permission: row.get(2)?,
        created_at_ms: row.get(3)?,
        revoked_at_ms: row.get(4)?,
        expires_at_ms: row.get(5)?,
    })
}

fn initialize_schema(connection: &mut Connection) -> Result<()> {
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    match version {
        SCHEMA_VERSION => Ok(()),
        0 => {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            transaction.execute_batch(SCHEMA_SQL)?;
            migrate_expiry_column(&transaction)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
            Ok(())
        }
        1 => {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            migrate_expiry_column(&transaction)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
            Ok(())
        }
        version if version > SCHEMA_VERSION => bail!(
            "grants database schema version {version} is newer than supported version {SCHEMA_VERSION}"
        ),
        version => bail!("no migration is available for grants database schema version {version}"),
    }
}

fn migrate_expiry_column(connection: &Connection) -> Result<()> {
    let has_expiry_column = {
        let mut statement = connection.prepare("PRAGMA table_info(session_grants)")?;
        let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
        columns
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|column| column == "expires_at_ms")
    };
    if !has_expiry_column {
        connection.execute_batch(
            "ALTER TABLE session_grants ADD COLUMN expires_at_ms INTEGER \
             CHECK (expires_at_ms IS NULL OR expires_at_ms >= 0);",
        )?;
    }
    Ok(())
}

fn checked_expiry_at_ms(created_at_ms: i64, expires_in_ms: u64) -> Result<i64> {
    if expires_in_ms == 0 {
        return Err(anyhow::Error::new(InvalidGrantExpiry));
    }
    let duration =
        i64::try_from(expires_in_ms).map_err(|_| anyhow::Error::new(InvalidGrantExpiry))?;
    created_at_ms
        .checked_add(duration)
        .ok_or_else(|| anyhow::Error::new(InvalidGrantExpiry))
}

#[derive(Debug)]
pub(crate) struct InvalidGrantExpiry;

impl std::fmt::Display for InvalidGrantExpiry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("grant expiration must be positive and fit in a SQLite timestamp")
    }
}

impl std::error::Error for InvalidGrantExpiry {}

fn lock_path_for(database_path: &Path) -> PathBuf {
    let mut path = database_path.as_os_str().to_owned();
    path.push(".lock");
    PathBuf::from(path)
}

fn new_bearer_token() -> String {
    format!(
        "{BEARER_TOKEN_PREFIX}{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    )
}

pub(crate) fn token_digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

pub(crate) fn now_ms() -> Result<i64> {
    let milliseconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_millis();
    i64::try_from(milliseconds).context("system clock timestamp exceeds SQLite integer range")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_restriction_survives_worker_and_database_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("grants.sqlite");
        let viewed = SessionId::new();
        let fully_shared = SessionId::new();
        let paired_input = SessionId::new();
        {
            let grants = SessionGrantStore::open(&database).unwrap();
            grants
                .create(viewed, SessionGrantPermission::View, None)
                .unwrap();
            let full = grants
                .create(fully_shared, SessionGrantPermission::Full, None)
                .unwrap();
            assert!(grants.revoke(full.grant.id).unwrap());
            assert!(
                grants
                    .list_active_grants_for_session(fully_shared)
                    .unwrap()
                    .is_empty()
            );
            grants.record_desktop_shared_session(paired_input).unwrap();
            grants.record_desktop_shared_session(paired_input).unwrap();
        }
        let reopened = SessionGrantStore::open(&database).unwrap();
        assert!(!reopened.desktop_access_restricted(viewed).unwrap());
        assert!(reopened.desktop_access_restricted(fully_shared).unwrap());
        assert!(reopened.desktop_access_restricted(paired_input).unwrap());
    }
}
