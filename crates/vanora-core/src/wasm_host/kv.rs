//! Quota-bounded SQLite KV store for Wasm plugins.
//!
//! Scopes map to isolated per-plugin SQLite databases:
//! - `"global"` -> `<user_config_dir>/plugin-data/<sanitized_plugin_id>.sqlite`
//! - `"workspace"` -> `<workspace>/.vanora/plugin-data/<sanitized_plugin_id>.sqlite`

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use sha2::{Digest as _, Sha256};

use crate::runtime::storage::state::enable_wal;
use crate::wasm_host::callbacks::{WasmError, WasmResult};

/// Default per-plugin byte quota (`16 MiB`).
pub const DEFAULT_KV_QUOTA_BYTES: usize = 16 * 1024 * 1024;

/// Default maximum UTF-8 byte length of a single KV key (`1024` bytes).
pub const DEFAULT_MAX_KEY_BYTES: usize = 1024;

/// KV persistence scope requested by a plugin.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum KvScope {
    Global,
    Workspace,
}

impl KvScope {
    pub fn parse(raw: &str) -> WasmResult<Self> {
        match raw {
            "global" => Ok(Self::Global),
            "workspace" => Ok(Self::Workspace),
            other => Err(WasmError::invalid_params(format!(
                "invalid kv scope '{other}': expected 'global' or 'workspace'"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Workspace => "workspace",
        }
    }
}

/// Sanitizes a plugin identifier for safe use as `<sanitized_plugin_id>.sqlite`.
///
/// Simple ASCII identifiers (`[A-Za-z0-9_-]`, not starting with `.`) are preserved
/// verbatim; any identifier containing other characters receives a deterministic
/// short SHA-256 suffix so distinct plugin IDs cannot collide or traverse paths.
pub fn sanitize_plugin_id(plugin_id: &str) -> WasmResult<String> {
    if plugin_id.is_empty() {
        return Err(WasmError::invalid_params("plugin id must not be empty"));
    }

    let is_clean = !plugin_id.starts_with('.')
        && plugin_id.len() <= 128
        && plugin_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        && !plugin_id.contains("..");

    if is_clean {
        return Ok(plugin_id.to_owned());
    }

    let mut sanitized = String::with_capacity(plugin_id.len().min(64) + 10);
    for ch in plugin_id.chars().take(64) {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    if sanitized.is_empty() || sanitized.starts_with('.') {
        sanitized.insert(0, 'p');
    }

    let digest = Sha256::digest(plugin_id.as_bytes());
    sanitized.push('-');
    for byte in &digest[..4] {
        use std::fmt::Write as _;
        let _ = write!(&mut sanitized, "{byte:02x}");
    }
    Ok(sanitized)
}

/// Configuration for [`PluginKvStore`].
#[derive(Clone, Debug)]
pub struct PluginKvConfig {
    pub plugin_id: String,
    pub user_config_dir: PathBuf,
    pub workspace_dir: Option<PathBuf>,
    pub quota_bytes: usize,
    pub max_key_bytes: usize,
}

impl PluginKvConfig {
    pub fn new(
        plugin_id: impl Into<String>,
        user_config_dir: impl Into<PathBuf>,
        workspace_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            user_config_dir: user_config_dir.into(),
            workspace_dir,
            quota_bytes: DEFAULT_KV_QUOTA_BYTES,
            max_key_bytes: DEFAULT_MAX_KEY_BYTES,
        }
    }

    pub fn with_quota_bytes(mut self, quota_bytes: usize) -> Self {
        self.quota_bytes = quota_bytes;
        self
    }

    pub fn with_max_key_bytes(mut self, max_key_bytes: usize) -> Self {
        self.max_key_bytes = max_key_bytes;
        self
    }
}

#[derive(Default)]
struct ScopedConnections {
    global: Option<Connection>,
    workspace: Option<Connection>,
}

/// Thread-safe, quota-enforced SQLite KV store for a single plugin.
pub struct PluginKvStore {
    global_db_path: PathBuf,
    workspace_db_path: Option<PathBuf>,
    quota_bytes: usize,
    max_key_bytes: usize,
    connections: Mutex<ScopedConnections>,
}

impl PluginKvStore {
    /// Creates a KV store handle for `config`. Database files are opened lazily on first access.
    pub fn new(config: PluginKvConfig) -> WasmResult<Self> {
        let sanitized = sanitize_plugin_id(&config.plugin_id)?;
        let file_name = format!("{sanitized}.sqlite");
        let global_db_path = config.user_config_dir.join("plugin-data").join(&file_name);
        let workspace_db_path = config
            .workspace_dir
            .map(|ws| ws.join(".vanora").join("plugin-data").join(&file_name));

        Ok(Self {
            global_db_path,
            workspace_db_path,
            quota_bytes: config.quota_bytes,
            max_key_bytes: config.max_key_bytes,
            connections: Mutex::new(ScopedConnections::default()),
        })
    }

    /// Returns the resolved SQLite file path for `scope`, if configured.
    pub fn db_path(&self, scope: KvScope) -> Option<&Path> {
        match scope {
            KvScope::Global => Some(&self.global_db_path),
            KvScope::Workspace => self.workspace_db_path.as_deref(),
        }
    }

    /// Returns the configured maximum byte quota.
    pub const fn quota_bytes(&self) -> usize {
        self.quota_bytes
    }

    /// Reads the value stored at `(scope, key)`, returning `Ok(None)` if absent.
    pub fn get(&self, scope: &str, key: &str) -> WasmResult<Option<Vec<u8>>> {
        let scope = KvScope::parse(scope)?;
        self.validate_key(key)?;
        let db_path = self.require_scope_path(scope)?;

        let mut guard = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if self.slot(&guard, scope).is_none() && !db_path.exists() {
            return Ok(None);
        }

        let conn = self.ensure_open(&mut guard, scope, db_path)?;
        conn.query_row(
            "SELECT value FROM plugin_kv WHERE key = ?1",
            params![key],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()
        .map_err(|err| WasmError::io_error(format!("sqlite kv get failed: {err}")))
    }

    /// Atomically inserts or updates `(scope, key)` while enforcing the per-plugin byte quota.
    pub fn set(&self, scope: &str, key: &str, value: &[u8]) -> WasmResult<()> {
        let scope = KvScope::parse(scope)?;
        self.validate_key(key)?;
        let entry_bytes = key.len().saturating_add(value.len());
        if entry_bytes > self.quota_bytes {
            return Err(WasmError::resource_limit(format!(
                "kv entry ({entry_bytes} bytes) exceeds plugin quota ({} bytes)",
                self.quota_bytes
            )));
        }

        let db_path = self.require_scope_path(scope)?;
        let mut guard = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let conn = self.ensure_open(&mut guard, scope, db_path)?;

        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| WasmError::io_error(format!("sqlite kv transaction failed: {err}")))?;

        let other_bytes_i64: i64 = tx
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(CAST(key AS BLOB)) + LENGTH(value)), 0) \
                 FROM plugin_kv WHERE key != ?1",
                params![key],
                |row| row.get(0),
            )
            .map_err(|err| WasmError::io_error(format!("sqlite kv quota query failed: {err}")))?;

        let other_bytes = usize::try_from(other_bytes_i64.max(0)).unwrap_or(usize::MAX);
        let new_total = other_bytes.saturating_add(entry_bytes);
        if new_total > self.quota_bytes {
            return Err(WasmError::resource_limit(format!(
                "kv quota exceeded in '{}' scope: {new_total} bytes exceeds {} byte limit",
                scope.as_str(),
                self.quota_bytes
            )));
        }

        tx.execute(
            "INSERT INTO plugin_kv (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .map_err(|err| WasmError::io_error(format!("sqlite kv set failed: {err}")))?;

        tx.commit()
            .map_err(|err| WasmError::io_error(format!("sqlite kv commit failed: {err}")))
    }

    /// Atomically removes `(scope, key)` if present.
    pub fn delete(&self, scope: &str, key: &str) -> WasmResult<()> {
        let scope = KvScope::parse(scope)?;
        self.validate_key(key)?;
        let db_path = self.require_scope_path(scope)?;

        let mut guard = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if self.slot(&guard, scope).is_none() && !db_path.exists() {
            return Ok(());
        }

        let conn = self.ensure_open(&mut guard, scope, db_path)?;
        conn.execute("DELETE FROM plugin_kv WHERE key = ?1", params![key])
            .map_err(|err| WasmError::io_error(format!("sqlite kv delete failed: {err}")))?;
        Ok(())
    }

    /// Returns current `SUM(LENGTH(key) + LENGTH(value))` byte usage for `scope`.
    pub fn usage_bytes(&self, scope: &str) -> WasmResult<usize> {
        let scope = KvScope::parse(scope)?;
        let db_path = self.require_scope_path(scope)?;

        let mut guard = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if self.slot(&guard, scope).is_none() && !db_path.exists() {
            return Ok(0);
        }

        let conn = self.ensure_open(&mut guard, scope, db_path)?;
        let total_i64: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(CAST(key AS BLOB)) + LENGTH(value)), 0) FROM plugin_kv",
                [],
                |row| row.get(0),
            )
            .map_err(|err| WasmError::io_error(format!("sqlite kv usage query failed: {err}")))?;
        Ok(usize::try_from(total_i64.max(0)).unwrap_or(usize::MAX))
    }

    fn validate_key(&self, key: &str) -> WasmResult<()> {
        if key.is_empty() {
            return Err(WasmError::invalid_params("kv key must not be empty"));
        }
        if key.len() > self.max_key_bytes {
            return Err(WasmError::invalid_params(format!(
                "kv key length ({} bytes) exceeds {} byte limit",
                key.len(),
                self.max_key_bytes
            )));
        }
        Ok(())
    }

    fn require_scope_path(&self, scope: KvScope) -> WasmResult<&Path> {
        self.db_path(scope).ok_or_else(|| {
            WasmError::unsupported("workspace kv scope is unavailable without an active workspace")
        })
    }

    fn slot<'a>(&self, guard: &'a ScopedConnections, scope: KvScope) -> &'a Option<Connection> {
        match scope {
            KvScope::Global => &guard.global,
            KvScope::Workspace => &guard.workspace,
        }
    }

    fn ensure_open<'a>(
        &self,
        guard: &'a mut ScopedConnections,
        scope: KvScope,
        db_path: &Path,
    ) -> WasmResult<&'a mut Connection> {
        let slot = match scope {
            KvScope::Global => &mut guard.global,
            KvScope::Workspace => &mut guard.workspace,
        };
        if slot.is_none() {
            if let Some(parent) = db_path.parent() {
                fs::create_dir_all(parent).map_err(|err| {
                    WasmError::io_error(format!(
                        "cannot create plugin kv directory {}: {err}",
                        parent.display()
                    ))
                })?;
            }
            let conn = Connection::open(db_path).map_err(|err| {
                WasmError::io_error(format!(
                    "cannot open plugin kv database {}: {err}",
                    db_path.display()
                ))
            })?;
            conn.busy_timeout(Duration::from_secs(5))
                .map_err(|err| WasmError::io_error(format!("sqlite busy_timeout failed: {err}")))?;
            enable_wal(&conn)
                .map_err(|err| WasmError::io_error(format!("sqlite WAL mode failed: {err}")))?;
            conn.execute_batch(
                "PRAGMA synchronous = NORMAL;\
                 CREATE TABLE IF NOT EXISTS plugin_kv (\
                     key TEXT PRIMARY KEY NOT NULL,\
                     value BLOB NOT NULL\
                 ) STRICT;",
            )
            .map_err(|err| WasmError::io_error(format!("sqlite schema init failed: {err}")))?;
            *slot = Some(conn);
        }
        Ok(slot.as_mut().expect("connection initialized above"))
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::wasm_host::callbacks::WasmErrorCode;

    #[test]
    fn sanitize_plugin_id_prevents_traversal_and_collisions() {
        let temp = TempDir::new().unwrap();
        let store = PluginKvStore::new(PluginKvConfig::new(
            "../../etc/passwd",
            temp.path().join("cfg"),
            None,
        ))
        .unwrap();
        let db_path = store.db_path(KvScope::Global).unwrap();
        assert!(db_path.starts_with(temp.path().join("cfg").join("plugin-data")));
        assert!(
            !db_path
                .components()
                .any(|component| component == std::path::Component::ParentDir)
        );

        let a = sanitize_plugin_id("@org/plugin").unwrap();
        let b = sanitize_plugin_id("_org_plugin").unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn counts_multibyte_utf8_key_bytes_accurately_and_validates_scopes() {
        let temp = TempDir::new().unwrap();
        let store = PluginKvStore::new(
            PluginKvConfig::new("utf8-kv", temp.path().join("cfg"), None).with_quota_bytes(16),
        )
        .unwrap();

        // '🦀' is 4 UTF-8 bytes; 3 crabs = 12 bytes + 4-byte value = exact 16 bytes.
        let key = "🦀🦀🦀";
        store.set("global", key, b"1234").unwrap();
        assert_eq!(store.usage_bytes("global").unwrap(), 16);

        // Workspace scope without a configured workspace returns Unsupported.
        let ws_err = store.get("workspace", "k").unwrap_err();
        assert_eq!(ws_err.code, WasmErrorCode::Unsupported);

        // Unknown scope returns InvalidParams.
        let bad_scope = store.get("session", "k").unwrap_err();
        assert_eq!(bad_scope.code, WasmErrorCode::InvalidParams);
    }
}
