//! Host task admission and lifecycle records.

use std::{
    collections::HashSet,
    path::Path,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::protocol::{
    host_capacity::{HostTaskLoad, HostTaskTiming},
    host_task::{HostTaskExecution, HostTaskRecord, HostTaskStatus},
};
use anyhow::{Context, Result};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};

use crate::runtime::storage::state;
use crate::server::sync::{CoreDatabase, mutex_lock};

use crate::service::task_directory::DirectoryIdentity;

const TASK_RECORDS: &str = "
CREATE TEMP VIEW task_records AS
SELECT *, (submitted_by = 'owner' OR submitted_by GLOB 'device:?*') AS supported
FROM main.host_tasks;
";

pub(super) struct Store {
    connection: Mutex<Connection>,
    _core: CoreDatabase,
}

pub(super) enum Reservation {
    Inserted(Box<HostTaskRecord>),
    Existing(Box<HostTaskRecord>),
    Conflict,
}

pub(super) enum SessionLink {
    Ordinary,
    Task(Box<HostTaskRecord>),
    Unavailable,
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

impl Store {
    pub(super) fn open(core: CoreDatabase) -> Result<Self> {
        let connection = state::open(core.path())?;
        connection.execute_batch("PRAGMA foreign_keys=ON;")?;
        connection.execute_batch(TASK_RECORDS)?;
        let store = Self {
            connection: Mutex::new(connection),
            _core: core,
        };
        store.recover()?;
        Ok(store)
    }

    fn recover(&self) -> Result<()> {
        let connection = mutex_lock(&self.connection);
        let mut statement = connection.prepare(
            "SELECT record FROM task_records WHERE supported
             AND status IN ('awaiting_input', 'queued', 'preparing', 'running', 'cancelling')",
        )?;
        let records = decode_records(statement.query_map([], |row| row.get(0))?)?;
        for mut record in records {
            record.status = HostTaskStatus::Interrupted;
            let notice = match record.request.execution {
                Some(HostTaskExecution::Directory { .. }) => {
                    "Core stopped before the task finished. The selected directory was left in place."
                }
                Some(HostTaskExecution::Temporary) => {
                    "Core stopped before the task finished. Any prepared directory and session are kept for inspection."
                }
                None => {
                    "Core stopped before the task finished. The checkout and session are kept for inspection."
                }
            };
            record.error = Some(notice.into());
            record.updated_at_ms = now_ms();
            record.finished_at_ms = Some(record.updated_at_ms);
            save(&connection, &record)?;
        }
        Ok(())
    }

    pub(super) fn existing(
        &self,
        id: &str,
        submitted_by: &str,
        fingerprint: &[u8],
    ) -> Result<Option<Reservation>> {
        existing(&mutex_lock(&self.connection), id, submitted_by, fingerprint)
    }

    pub(super) fn reserve(
        &self,
        record: HostTaskRecord,
        fingerprint: &[u8],
        identity: Option<DirectoryIdentity>,
    ) -> Result<Reservation> {
        let mut connection = mutex_lock(&self.connection);
        let transaction = read_write(&mut connection)?;
        if let Some(existing) =
            existing(&transaction, &record.id, &record.submitted_by, fingerprint)?
        {
            return Ok(existing);
        }
        insert(&transaction, &record, fingerprint, identity)?;
        transaction.commit()?;
        Ok(Reservation::Inserted(Box::new(record)))
    }

    pub(super) fn directory_identity(&self, id: &str) -> Result<Option<DirectoryIdentity>> {
        mutex_lock(&self.connection)
            .query_row(
                "SELECT identity FROM host_task_directory_identities WHERE task_id=?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|identity| Ok(serde_json::from_str(&identity)?))
            .transpose()
    }

    pub(super) fn get(&self, id: &str) -> Result<Option<HostTaskRecord>> {
        read(&mutex_lock(&self.connection), id)
    }

    pub(super) fn update(
        &self,
        id: &str,
        update: impl FnOnce(&mut HostTaskRecord) -> bool,
    ) -> Result<(HostTaskRecord, bool)> {
        update_record(&mutex_lock(&self.connection), id, update)
    }

    pub(super) fn update_prepared(
        &self,
        id: &str,
        temporary_identity: Option<DirectoryIdentity>,
        update: impl FnOnce(&mut HostTaskRecord) -> bool,
    ) -> Result<(HostTaskRecord, bool)> {
        let Some(identity) = temporary_identity else {
            return self.update(id, update);
        };
        // Publish a newly allocated directory and the session link only with its identity.
        let mut connection = mutex_lock(&self.connection);
        let transaction = read_write(&mut connection)?;
        let result = update_record(&transaction, id, update)?;
        if result.1 {
            save_directory_identity(&transaction, id, identity)?;
        }
        transaction.commit()?;
        Ok(result)
    }

    pub(super) fn for_session(&self, session_id: &str) -> Result<SessionLink> {
        let link = mutex_lock(&self.connection)
            .query_row(
                "SELECT supported, record FROM task_records WHERE session_id=?1",
                [session_id],
                |row| Ok((row.get::<_, bool>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        Ok(match link {
            None => SessionLink::Ordinary,
            Some((true, record)) => SessionLink::Task(serde_json::from_str(&record)?),
            Some((false, _)) => SessionLink::Unavailable,
        })
    }

    pub(super) fn hidden_session_ids(
        &self,
        owner: bool,
        submitted_by: Option<&str>,
    ) -> Result<HashSet<String>> {
        let connection = mutex_lock(&self.connection);
        let mut statement = connection.prepare(
            "SELECT session_id FROM task_records
             WHERE session_id IS NOT NULL AND (NOT supported OR (NOT ?1 AND submitted_by IS NOT ?2))",
        )?;
        let rows = statement.query_map(params![owner, submitted_by], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(super) fn list(
        &self,
        submitted_by: Option<&str>,
        source_session_id: Option<&str>,
    ) -> Result<Vec<HostTaskRecord>> {
        list(
            &mutex_lock(&self.connection),
            submitted_by,
            source_session_id,
        )
    }

    pub(super) fn load(&self) -> Result<HostTaskLoad> {
        let connection = mutex_lock(&self.connection);
        let count = |filter| {
            connection.query_row(
                &format!(
                    "SELECT COUNT(*) FROM task_records WHERE supported AND status IN ({filter})"
                ),
                [],
                |row| row.get(0),
            )
        };
        Ok(HostTaskLoad {
            running: count("'preparing','running','cancelling'")?,
            queued: count("'queued'")?,
        })
    }

    pub(super) fn recent_timings(
        &self,
        workspace: &str,
        submitted_by: Option<&str>,
    ) -> Result<Vec<HostTaskTiming>> {
        let connection = mutex_lock(&self.connection);
        let mut statement = connection.prepare(
            "SELECT record FROM task_records
             WHERE supported AND workspace=?1 AND status='completed' AND (?2 IS NULL OR submitted_by=?2)
             ORDER BY updated_at_ms DESC LIMIT 10",
        )?;
        let records = decode_records(
            statement.query_map(params![workspace, submitted_by], |row| row.get(0))?,
        )?;
        Ok(records
            .into_iter()
            .filter_map(|record| {
                let started = record.started_at_ms?;
                let finished = record.finished_at_ms?;
                Some(HostTaskTiming {
                    task: record
                        .request
                        .task
                        .lines()
                        .next()?
                        .chars()
                        .take(160)
                        .collect(),
                    execution_ms: finished.saturating_sub(started),
                    preparation_ms: started.saturating_sub(record.preparing_at_ms?),
                    workspace_bytes: record.observed_version.map_or(0, |version| version.bytes),
                })
            })
            .collect())
    }
}

fn existing(
    connection: &Connection,
    id: &str,
    owner: &str,
    fingerprint: &[u8],
) -> Result<Option<Reservation>> {
    let row = connection
        .query_row(
            "SELECT record, fingerprint, submitted_by FROM host_tasks WHERE id=?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    row.map(|(record, previous, submitted_by)| {
        if previous == fingerprint && submitted_by == owner {
            Ok(Reservation::Existing(serde_json::from_str(&record)?))
        } else {
            Ok(Reservation::Conflict)
        }
    })
    .transpose()
}

fn save_directory_identity(
    connection: &Connection,
    id: &str,
    identity: DirectoryIdentity,
) -> Result<()> {
    connection.execute(
        "INSERT INTO host_task_directory_identities (task_id, identity) VALUES (?1, ?2)",
        params![id, serde_json::to_string(&identity)?],
    )?;
    Ok(())
}

/// Begin a transaction that reads before it writes.
///
/// It takes the write lock now, waiting for it if need be. A deferred
/// transaction would take it at the first write, and SQLite fails that at once
/// when another store has committed to the shared database since the read.
fn read_write(connection: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
    connection.transaction_with_behavior(TransactionBehavior::Immediate)
}

fn insert(
    connection: &Connection,
    record: &HostTaskRecord,
    fingerprint: &[u8],
    identity: Option<DirectoryIdentity>,
) -> Result<()> {
    connection.execute(
        "INSERT INTO host_tasks
            (id, fingerprint, submitted_by, status, workspace, updated_at_ms, record)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            record.id,
            fingerprint,
            record.submitted_by,
            record.status.as_str(),
            record.workspace,
            record.updated_at_ms,
            serde_json::to_string(&record)?
        ],
    )?;
    if let Some(identity) = identity {
        save_directory_identity(connection, &record.id, identity)?;
    }
    Ok(())
}

fn update_record(
    connection: &Connection,
    id: &str,
    update: impl FnOnce(&mut HostTaskRecord) -> bool,
) -> Result<(HostTaskRecord, bool)> {
    let mut record = read(connection, id)?.context("Host task disappeared")?;
    let changed = update(&mut record);
    if changed {
        record.updated_at_ms = now_ms();
        if record.status.is_terminal() {
            record.finished_at_ms = Some(record.updated_at_ms);
        }
        save(connection, &record)?;
    }
    Ok((record, changed))
}

fn save(connection: &Connection, record: &HostTaskRecord) -> Result<()> {
    connection.execute(
        "UPDATE host_tasks SET status=?2, session_id=?3, updated_at_ms=?4, record=?5 WHERE id=?1",
        params![
            record.id,
            record.status.as_str(),
            record.session_id,
            record.updated_at_ms,
            serde_json::to_string(record)?
        ],
    )?;
    Ok(())
}

fn read(connection: &Connection, id: &str) -> Result<Option<HostTaskRecord>> {
    connection
        .query_row(
            "SELECT record FROM task_records WHERE supported AND id=?1",
            [id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|json| Ok(serde_json::from_str(&json)?))
        .transpose()
}

fn list(
    connection: &Connection,
    submitted_by: Option<&str>,
    source_session_id: Option<&str>,
) -> Result<Vec<HostTaskRecord>> {
    let mut statement = connection.prepare(
        "SELECT record FROM task_records
         WHERE supported AND (?1 IS NULL OR submitted_by=?1)
           AND (?2 IS NULL OR json_extract(record, '$.request.sourceSessionId')=?2)
         ORDER BY updated_at_ms DESC, id DESC LIMIT 200",
    )?;
    let rows = statement.query_map(params![submitted_by, source_session_id], |row| row.get(0))?;
    decode_records(rows)
}

fn decode_records(
    rows: impl Iterator<Item = rusqlite::Result<String>>,
) -> Result<Vec<HostTaskRecord>> {
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}

pub(super) fn read_local(path: &Path, id: Option<&str>) -> Result<Vec<HostTaskRecord>> {
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.execute_batch(TASK_RECORDS)?;
    match id {
        Some(id) => Ok(read(&connection, id)?.into_iter().collect()),
        None => list(&connection, None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_submitters_cannot_be_recovered_or_reopened_as_ordinary_sessions() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = state::path(directory.path());
        {
            let connection = state::open(&path)?;
            for status in ["running", "queued", "completed"] {
                connection.execute(
                    "INSERT INTO host_tasks
                     (id, fingerprint, submitted_by, status, workspace, session_id, updated_at_ms, record)
                     VALUES (?1, X'00', 'retired:member', ?1, 'project', ?1, 1, '{}')",
                    [status],
                )?;
            }
        }

        assert!(read_local(&path, None)?.is_empty());
        assert!(read_local(&path, Some("completed"))?.is_empty());
        let store = Store::open(CoreDatabase::acquire(&path)?)?;
        let load = store.load()?;
        assert_eq!((load.running, load.queued), (0, 0));
        assert!(store.recent_timings("project", None)?.is_empty());
        assert!(store.list(None, None)?.is_empty());
        assert!(store.get("running")?.is_none());
        assert!(matches!(store.for_session("other")?, SessionLink::Ordinary));
        assert!(matches!(
            store.for_session("completed")?,
            SessionLink::Unavailable
        ));
        assert_eq!(store.hidden_session_ids(true, None)?.len(), 3);
        assert_eq!(store.hidden_session_ids(false, Some("device:a"))?.len(), 3);
        Ok(())
    }

    /// Grants, pairing and session requests write to the same database on
    /// connections of their own. Admitting a task looks for an earlier one and
    /// then records it, and must not fail because one of them wrote between.
    #[test]
    fn a_task_is_admitted_while_other_stores_write() -> Result<()> {
        const ROUNDS: usize = 50;

        let directory = tempfile::tempdir()?;
        let path = state::path(directory.path());
        let store = Store::open(CoreDatabase::acquire(&path)?)?;
        let other = state::open(&path)?;
        other.execute_batch("CREATE TABLE other_store (value INTEGER)")?;
        // Both write once per round. A store that writes without a pause would
        // starve the other one, which no store does.
        let round = &std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let writes = scope.spawn(move || {
                (0..ROUNDS)
                    .map(|_| {
                        round.wait();
                        other.execute("INSERT INTO other_store VALUES (1)", [])
                    })
                    .collect::<Vec<_>>()
            });
            let admitted = (0..ROUNDS)
                .map(|index| {
                    let record = serde_json::from_value(serde_json::json!({
                        "id": format!("task-{index}"), "submittedBy": "owner",
                        "request": {"sourceSessionId": "", "sourceHost": "", "task": "Review"},
                        "workspace": "project", "checkout": "project", "status": "queued",
                        "createdAtMs": 1, "updatedAtMs": 1, "changesAvailable": false,
                    }));
                    round.wait();
                    store.reserve(record?, &[0], None)
                })
                .collect::<Vec<_>>();
            for write in writes.join().expect("the other store's thread") {
                write?;
            }
            for reservation in admitted {
                assert!(matches!(reservation?, Reservation::Inserted(_)));
            }
            Ok(())
        })
    }
}
