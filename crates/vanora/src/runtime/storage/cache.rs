//! A shared store for data that can be fetched or measured again.

use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS model_catalogs (
    provider TEXT NOT NULL,
    credential_scope TEXT NOT NULL,
    payload TEXT NOT NULL,
    recency INTEGER NOT NULL,
    PRIMARY KEY (provider, credential_scope)
);
CREATE TABLE IF NOT EXISTS terminal_palette (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    payload TEXT NOT NULL
);
";

pub(crate) fn path(data_directory: &Path) -> PathBuf {
    data_directory.join("cache").join("cache.sqlite")
}

pub(crate) fn open(path: &Path) -> Result<Connection> {
    let connection = super::state::open_private(path)?;
    connection.execute_batch(SCHEMA)?;
    Ok(connection)
}

pub(crate) fn open_existing(path: &Path) -> Result<Option<Connection>> {
    if path.try_exists()? {
        return open(path).map(Some);
    }
    Ok(None)
}

pub(crate) fn catalog(path: &Path, provider: &str) -> Result<Option<Value>> {
    let Some(connection) = open_existing(path)? else {
        return Ok(None);
    };
    let payload: Option<String> = connection
        .query_row(
            "SELECT payload FROM model_catalogs WHERE provider = ?1 AND credential_scope = ''",
            [provider],
            |row| row.get(0),
        )
        .optional()?;
    Ok(payload
        .map(|payload| serde_json::from_str(&payload))
        .transpose()?)
}

pub(crate) fn put_catalog(
    connection: &Connection,
    provider: &str,
    scope: &str,
    payload: &impl serde::Serialize,
) -> Result<()> {
    connection.execute(
        "INSERT INTO model_catalogs (provider, credential_scope, payload, recency)
         SELECT ?1, ?2, ?3, COALESCE(MAX(recency), 0) + 1 FROM model_catalogs WHERE provider = ?1
         ON CONFLICT (provider, credential_scope) DO UPDATE
         SET payload = excluded.payload, recency = excluded.recency",
        params![provider, scope, serde_json::to_string(payload)?],
    )?;
    Ok(())
}

pub(crate) fn put_scoped_catalog(
    connection: &mut Connection,
    provider: &str,
    scope: &str,
    payload: &impl serde::Serialize,
    limit: usize,
) -> Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    put_catalog(&transaction, provider, scope, payload)?;
    transaction.execute(
        "DELETE FROM model_catalogs WHERE provider = ?1 AND credential_scope IN (
           SELECT credential_scope FROM model_catalogs WHERE provider = ?1
           ORDER BY recency DESC LIMIT -1 OFFSET ?2
         )",
        params![provider, limit],
    )?;
    transaction.commit()?;
    Ok(())
}
