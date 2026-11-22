//! Durable bridge state: chat bindings, event deduplication, and the outbox.

use std::{
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

/// How long an inbound event ID is remembered for redelivery suppression.
pub const SEEN_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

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
CREATE TABLE IF NOT EXISTS outbox (
    action_id TEXT PRIMARY KEY,
    instance TEXT NOT NULL,
    payload TEXT NOT NULL,
    created_ms INTEGER NOT NULL
);
";

/// One outbound action that was persisted before it reached an adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxEntry {
    pub action_id: String,
    pub payload: String,
    pub created_ms: i64,
}

/// SQLite state shared by every binding actor.
pub struct State {
    connection: Mutex<Connection>,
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
        connection
            .busy_timeout(Duration::from_secs(5))
            .context("configure IM state busy timeout")?;
        // Every outbound action writes the outbox twice. Write-ahead logging
        // with normal sync avoids an fsync per write on the async workers.
        let _mode: String = connection
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .context("enable IM state write-ahead logging")?;
        connection
            .pragma_update(None, "synchronous", "NORMAL")
            .context("configure IM state sync mode")?;
        connection
            .execute_batch(SCHEMA)
            .context("create IM state schema")?;
        connection
            .execute(
                "DELETE FROM seen WHERE at_ms < ?1",
                params![now_ms() - SEEN_RETENTION_MS],
            )
            .context("prune IM seen events")?;
        Ok(Self {
            connection: Mutex::new(connection),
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
    pub fn bind(
        &self,
        instance: &str,
        chat_id: &str,
        thread_id: &str,
        session_id: &str,
    ) -> Result<()> {
        let connection = self.connection();
        connection
            .execute(
                "INSERT INTO bindings (instance, chat_id, thread_id, session_id, updated_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT (instance, chat_id, thread_id) \
                 DO UPDATE SET session_id = excluded.session_id, updated_ms = excluded.updated_ms",
                params![instance, chat_id, thread_id, session_id, now_ms()],
            )
            .context("write IM chat binding")?;
        Ok(())
    }

    /// Record an inbound event ID. Returns `false` when it was already seen.
    pub fn mark_seen(&self, instance: &str, event_id: &str) -> Result<bool> {
        let connection = self.connection();
        let inserted = connection
            .execute(
                "INSERT OR IGNORE INTO seen (instance, event_id, at_ms) VALUES (?1, ?2, ?3)",
                params![instance, event_id, now_ms()],
            )
            .context("record IM seen event")?;
        Ok(inserted == 1)
    }

    /// Persist one outbound action before the adapter sees it.
    pub fn record_outbox(&self, action_id: &str, instance: &str, payload: &str) -> Result<()> {
        let connection = self.connection();
        connection
            .execute(
                "INSERT OR REPLACE INTO outbox (action_id, instance, payload, created_ms) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![action_id, instance, payload, now_ms()],
            )
            .context("record IM outbound action")?;
        Ok(())
    }

    /// Drop an outbound action that the adapter acknowledged or that cannot be delivered.
    pub fn complete_outbox(&self, action_id: &str) -> Result<()> {
        let connection = self.connection();
        connection
            .execute(
                "DELETE FROM outbox WHERE action_id = ?1",
                params![action_id],
            )
            .context("complete IM outbound action")?;
        Ok(())
    }

    /// Outbound actions that were persisted but never acknowledged, oldest first.
    pub fn pending_outbox(&self, instance: &str) -> Result<Vec<OutboxEntry>> {
        let connection = self.connection();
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

    #[test]
    fn outbox_entries_are_persisted_and_removed() {
        let (_directory, state) = state();
        state
            .record_outbox("a1", "echo", "{\"a\":1}")
            .expect("record");
        state
            .record_outbox("a2", "echo", "{\"a\":2}")
            .expect("record");
        let pending = state.pending_outbox("echo").expect("pending");
        assert_eq!(pending.len(), 2);
        state.complete_outbox("a1").expect("complete");
        let pending = state.pending_outbox("echo").expect("pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].action_id, "a2");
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
}
