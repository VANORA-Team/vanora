//! Inbound events persisted by an adapter until the bridge settles delivery.

use std::{
    fs,
    path::Path,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde::{Serialize, de::DeserializeOwned};

/// Capability marking adapters whose accepted events are written to the journal.
pub const DURABLE_INBOUND: &str = "durable_inbound";

/// Reserved spool subdirectory, excluded from attachment retention.
pub const INBOUND_JOURNAL_DIRECTORY: &str = ".vanora-inbound";

/// Both sides open this journal under the bridge-provided channel spool directory.
/// The adapter stores its normalized event and attachment download descriptors.
/// The bridge clears that event after delivery or a deliberate decision to ignore it.
#[derive(Debug)]
pub struct InboundJournal {
    connection: Mutex<Connection>,
    instance: String,
}

impl InboundJournal {
    pub fn open(spool: &Path, instance: &str) -> Result<Self> {
        let directory = spool.join(INBOUND_JOURNAL_DIRECTORY);
        fs::create_dir_all(&directory)
            .with_context(|| format!("create inbound journal directory {}", directory.display()))?;
        let path = directory.join("events.sqlite");
        let connection = Connection::open(&path)
            .with_context(|| format!("open inbound journal {}", path.display()))?;
        connection.busy_timeout(Duration::from_millis(500))?;
        connection.execute_batch(
            "PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS inbound (
               sequence INTEGER PRIMARY KEY,
               instance TEXT NOT NULL,
               event_id TEXT NOT NULL,
               payload BLOB NOT NULL,
               UNIQUE (instance, event_id)
             );",
        )?;
        Ok(Self {
            connection: Mutex::new(connection),
            instance: instance.to_owned(),
        })
    }

    /// Commit a new event before acknowledging it to the platform. A redelivery
    /// of an event still in this journal leaves the original and its place intact.
    pub fn stage<T: Serialize>(&self, event_id: &str, event: &T) -> Result<bool> {
        let payload = serde_json::to_vec(event).context("encode inbound event")?;
        let inserted = self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .execute(
                "INSERT OR IGNORE INTO inbound (instance, event_id, payload) VALUES (?1, ?2, ?3)",
                params![self.instance, event_id, payload],
            )
            .context("persist inbound event before acknowledgement")?;
        Ok(inserted == 1)
    }

    /// Read the accepted but unsettled events in their original admission order.
    pub fn pending<T: DeserializeOwned>(&self) -> Result<Vec<T>> {
        let connection = self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut statement = connection
            .prepare("SELECT payload FROM inbound WHERE instance = ?1 ORDER BY sequence")?;
        statement
            .query_map([&self.instance], |row| row.get::<_, Vec<u8>>(0))?
            .map(|row| {
                let payload = row?;
                serde_json::from_slice(&payload).context("decode journaled inbound event")
            })
            .collect()
    }

    /// Release a record for which the bridge no longer needs a replay.
    pub fn complete(&self, event_id: &str) -> Result<()> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .execute(
                "DELETE FROM inbound WHERE instance = ?1 AND event_id = ?2",
                params![self.instance, event_id],
            )
            .context("complete journaled inbound event")?;
        Ok(())
    }
}
