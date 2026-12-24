//! Shared SQLite storage for local application state.

use std::{
    fs::{self, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, ErrorCode, TransactionBehavior};
use serde::{Deserialize, Serialize};

use super::schema;

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct StoredRelayIdentity {
    pub(crate) device_seed: [u8; 32],
}

const VERSION: i64 = 3;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA: &str = "
CREATE TABLE workspace_trust (
    workspace TEXT PRIMARY KEY NOT NULL,
    trusted INTEGER NOT NULL CHECK (trusted IN (0, 1))
);
CREATE TABLE paired_hosts (
    name TEXT PRIMARY KEY NOT NULL,
    credentials TEXT NOT NULL
);
CREATE TABLE relay_identity (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    identity TEXT NOT NULL
);
CREATE TABLE migrated_remote (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    payload TEXT NOT NULL
);
CREATE TABLE workflow_runs (
    session_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    call_id TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL,
    record TEXT NOT NULL,
    PRIMARY KEY (session_id, run_id)
);
CREATE INDEX workflow_runs_by_session_time
    ON workflow_runs (session_id, started_at_ms DESC, run_id DESC);
CREATE TABLE team_boards (
    team TEXT PRIMARY KEY NOT NULL,
    board TEXT NOT NULL
);
CREATE TABLE team_rosters (team TEXT PRIMARY KEY NOT NULL);
CREATE TABLE team_members (
    team TEXT NOT NULL,
    id TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    registration TEXT NOT NULL,
    PRIMARY KEY (team, id)
);
CREATE INDEX team_members_by_expiry ON team_members (updated_at);
";

pub fn path(directory: &Path) -> PathBuf {
    directory.join("state.sqlite")
}

pub(crate) fn lock_path(database: &Path) -> PathBuf {
    let mut name = database.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

#[derive(Clone)]
pub(crate) struct WorkflowStorage {
    pub database: PathBuf,
    pub session: crate::runtime::SessionId,
}

pub(crate) fn open_existing(path: &Path) -> Result<Option<Connection>> {
    if path.try_exists()? {
        return open(path).map(Some);
    }
    Ok(None)
}

pub(crate) fn open(path: &Path) -> Result<Connection> {
    let mut connection = open_private(path)?;
    if version(&connection)? == VERSION {
        return Ok(connection);
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Another process may have upgraded the database while we waited for the lock.
    match version(&transaction)? {
        0 => {
            transaction.execute_batch(SCHEMA)?;
            schema::initialize(&transaction)?;
        }
        // Only later v1 databases included the Relay allowlist used by both pairing routes.
        1 => {
            transaction.execute_batch(schema::PAIRING)?;
            transaction.execute_batch(schema::TEAM_MEMBERSHIPS)?;
            transaction.execute_batch(schema::TEAM_MEMBERSHIP_BACKFILL)?;
        }
        // Version 3 added the lasting team memberships of sessions whose workers closed.
        2 => {
            transaction.execute_batch(schema::TEAM_MEMBERSHIPS)?;
            transaction.execute_batch(schema::TEAM_MEMBERSHIP_BACKFILL)?;
        }
        VERSION => {
            transaction.commit()?;
            return Ok(connection);
        }
        other => bail!("unsupported state database version {other}"),
    }
    transaction.pragma_update(None, "user_version", VERSION)?;
    transaction.commit()?;
    Ok(connection)
}

fn version(connection: &Connection) -> rusqlite::Result<i64> {
    connection.pragma_query_value(None, "user_version", |row| row.get(0))
}

pub(super) fn open_private(path: &Path) -> Result<Connection> {
    if let Some(directory) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(directory)?;
    }
    // The state database can contain pairing keys and bearer credentials.
    // Restrict a new file before SQLite can create its journal files.
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("create {}", path.display())),
    }
    #[cfg(unix)]
    for suffix in ["", "-wal", "-shm"] {
        use std::os::unix::fs::PermissionsExt;
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let restrict = || -> std::io::Result<()> {
            let permissions = fs::metadata(&name)?.permissions();
            if permissions.mode() & 0o077 != 0 {
                fs::set_permissions(
                    &name,
                    fs::Permissions::from_mode(permissions.mode() & !0o077),
                )?;
            }
            Ok(())
        };
        if let Err(error) = restrict()
            && error.kind() != ErrorKind::NotFound
        {
            return Err(error)
                .with_context(|| format!("restrict access to {}", Path::new(&name).display()));
        }
    }
    let connection = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    enable_wal(&connection)?;
    connection.execute_batch("PRAGMA synchronous=FULL;")?;
    Ok(connection)
}

/// Several processes can open a new database at once. SQLite does not apply the busy timeout to
/// the switch of its journal mode, but fails if another connection is just using the file.
pub(crate) fn enable_wal(connection: &Connection) -> rusqlite::Result<()> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        match connection.execute_batch("PRAGMA journal_mode=WAL;") {
            Err(error)
                if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

#[cfg(test)]
#[test]
fn upgrading_keeps_the_team_members_that_are_still_online() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = path(directory.path());
    let connection = open_private(&database)?;
    connection.execute_batch(SCHEMA)?;
    connection.execute_batch(schema::PAIRING)?;
    connection.pragma_update(None, "user_version", 2)?;
    connection.execute_batch(
        "INSERT INTO team_members (team, id, updated_at, registration) VALUES
         ('vanora-1a2b3c4d', 'online', CAST(strftime('%s','now') AS INTEGER),
          '{\"id\":\"online\",\"updated_at\":1}'),
         ('release-crew', 'gone', CAST(strftime('%s','now') AS INTEGER) - 1200,
          '{\"id\":\"gone\",\"updated_at\":1}')",
    )?;
    drop(connection);

    let connection = open(&database)?;
    let mut query =
        connection.prepare("SELECT id, team, name FROM team_memberships ORDER BY id")?;
    let rows = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(
        rows,
        [(
            "online".to_owned(),
            "vanora-1a2b3c4d".to_owned(),
            "vanora".to_owned()
        )],
        "the online member keeps its place, named after its team; the one that is gone does not"
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn a_new_database_can_be_opened_by_several_at_once() -> Result<()> {
    // Most rounds, but not all, make one opener meet another that switches the journal mode.
    for _ in 0..10 {
        let directory = tempfile::tempdir()?;
        let database = path(directory.path());
        let start = std::sync::Barrier::new(8);
        thread::scope(|scope| {
            let openers = [(); 8].map(|()| {
                scope.spawn(|| {
                    start.wait();
                    open(&database).map(drop)
                })
            });
            openers
                .into_iter()
                .try_for_each(|opener| opener.join().expect("the opener finishes"))
        })?;
    }
    Ok(())
}
