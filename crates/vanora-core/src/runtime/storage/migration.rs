//! One-time migration from split Vanora state files to the current storage layout.

use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    slice,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use super::{
    cache,
    lock::DatabaseLock,
    state,
    transcript::{SessionError, SessionWriter},
};
use crate::runtime::{SessionId, SessionStore, daemon, settings, team, workflow};

const LEGACY_DATABASES: &[&str] = &["grants.sqlite", "host-tasks.sqlite", "rpc-requests.sqlite"];
const LEGACY_PAIRING_TABLES: &[&str] = &[
    "relay_account_circle_ids",
    "relay_approval_circles",
    "relay_circle_state",
    "relay_device_circles",
    "remote_device_approvals",
    "remote_device_scopes",
    "revoked_remote_device_keys",
];
const LEGACY_JSON: &[&str] = &[
    "workspace-trust.json",
    "paired-hosts.json",
    "grants.relay-identity.json",
    "remote.json",
    "models-store.json",
    "vanora-catalog-cache.json",
    "terminal-colors.json",
    "daemon.json.relay-active.json",
    "daemon.json.relay-identity.json",
    "daemon.json.remote-host-config.json",
    "daemon.json.lan-discovery.json",
    "daemon.json.lan-interfaces.json",
];

#[derive(Debug, Default)]
pub struct Report {
    pub retired_files: usize,
}

pub fn migrate_if_needed(directory: &Path) -> Result<()> {
    if LEGACY_DATABASES
        .iter()
        .chain(LEGACY_JSON)
        .any(|name| directory.join(name).exists())
        || has_workflows(&directory.join("sessions"))?
        || has_legacy_teams(directory)?
    {
        migrate(directory, None)
            .with_context(|| format!("migrate Vanora storage at {}", directory.display()))?;
    }
    Ok(())
}

fn has_legacy_teams(directory: &Path) -> Result<bool> {
    for root in team_roots(directory)? {
        if root.join("tasks.json").try_exists()?
            || entries(&root.join("sessions"))?
                .iter()
                .any(|path| is_json(path))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn migrate_session_store_if_needed(store: &SessionStore) -> Result<()> {
    remove_undo_snapshots(store.sessions_dir());
    if !has_workflows(store.sessions_dir())? {
        return Ok(());
    }
    let _storage = lock(&state::lock_path(&store.workflow_database()))?;
    let ids = [store.list_session_ids()?];
    let _writers = lock_sessions(slice::from_ref(store), &ids)?;
    let mut retiring = Vec::new();
    import_workflow_history(store, &mut retiring)?;
    clear_unused_session_locks(store, &ids[0])?;
    for path in &retiring {
        remove_file(path)?;
    }
    remove_empty_workflow_directories(store)?;
    Ok(())
}

/// Removes the worktree snapshots that session undo kept.
///
/// Builds with `/undo` kept a Git object store per worktree under
/// `<sessions>/.undo`, up to 2 GiB each. Nothing reads them since undo was
/// removed. A store that cannot be removed now, such as one with a file
/// another program holds open, stays until a later process tries again; it
/// never keeps the sessions from opening, and each process tries once.
fn remove_undo_snapshots(sessions: &Path) {
    static ATTEMPTED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    let undo = sessions.join(".undo");
    if !undo.is_dir() {
        return;
    }
    {
        let mut attempted = ATTEMPTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if attempted.contains(&undo) {
            return;
        }
        attempted.push(undo.clone());
    }
    if let Err(error) = fs::remove_dir_all(&undo) {
        eprintln!(
            "vanora: warning: could not remove the old undo snapshots in {}: {error}",
            undo.display()
        );
    }
}

fn has_workflows(sessions: &Path) -> Result<bool> {
    for directory in entries(&sessions.join(".workflows"))? {
        if directory.is_dir() && entries(&directory)?.iter().any(|path| is_json(path)) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_json(path: &Path) -> bool {
    path.is_file() && path.extension().is_some_and(|ext| ext == "json")
}

pub fn migrate(directory: &Path, sessions_dir: Option<&Path>) -> Result<Report> {
    if !directory.try_exists()? && sessions_dir.is_none() {
        return Ok(Report::default());
    }
    fs::create_dir_all(directory)?;
    // Gate Core recovery while the legacy databases and transcripts are being read.
    let _core = lock(&state::lock_path(&state::path(directory)))?;
    let _daemon = lock_if_present(&directory.join("daemon.json.lock"))?;
    let current_daemon = daemon::default_daemon_path(directory);
    for path in [directory.join("daemon.json"), current_daemon] {
        if let Some(endpoint) = daemon::read_daemon_endpoint(&path)? {
            ensure!(
                !daemon::endpoint_owner_is_live(&endpoint),
                "stop the Vanora daemon before migration"
            );
        }
    }
    let _legacy_locks = LEGACY_DATABASES
        .iter()
        .map(|name| lock_if_present(&directory.join(format!("{name}.lock"))))
        .collect::<Result<Vec<_>>>()?;
    let _profile_locks = [
        "paired-hosts.lock",
        "workspace-trust.lock",
        "daemon.json.remote-host-config.json.lock",
    ]
    .iter()
    .map(|name| lock_if_present(&directory.join(name)))
    .collect::<Result<Vec<_>>>()?;

    let store = SessionStore::from_data_dir(directory);
    let mut stores = vec![store];
    if let Some(directory) = sessions_dir {
        let resolved = dunce::canonicalize(directory)?;
        if dunce::canonicalize(stores[0].sessions_dir()).as_ref().ok() != Some(&resolved) {
            stores.push(SessionStore::from_sessions_dir(resolved));
        }
    }
    let _custom_store = stores
        .get(1)
        .map(|store| lock(&state::lock_path(&store.workflow_database())))
        .transpose()?;
    let sessions = stores
        .iter()
        .map(SessionStore::list_session_ids)
        .collect::<Result<Vec<_>, _>>()?;
    let _writers = lock_sessions(&stores, &sessions)?;

    let mut retiring = Vec::new();
    import_state(directory, &mut retiring)?;
    for store in &stores {
        import_workflow_history(store, &mut retiring)?;
    }
    import_cache(directory, &mut retiring)?;
    import_remote_settings(directory, &mut retiring)?;
    import_identity_files(directory, &mut retiring)?;
    let mut report = Report::default();
    for (store, ids) in stores.iter().zip(&sessions) {
        clear_unused_session_locks(store, ids)?;
    }
    for path in &retiring {
        report.retired_files += usize::from(remove_file(path)?);
    }
    remove_empty_legacy_directories(directory, &stores)?;
    Ok(report)
}

fn lock(path: &Path) -> Result<DatabaseLock> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    DatabaseLock::try_acquire(file)
        .with_context(|| format!("close the Vanora process holding {}", path.display()))
}

fn lock_if_present(path: &Path) -> Result<Option<DatabaseLock>> {
    path.try_exists()?.then(|| lock(path)).transpose()
}

/// Locks that keep every other process from writing a session.
struct SessionLocks {
    _writers: Vec<SessionWriter>,
    #[cfg(unix)]
    _limit: Option<OpenFileLimit>,
}

/// Lock all `sessions` at once, each in the store at the same position. Every lock keeps a file
/// open, and there can be more sessions than files that a process may open by default.
fn lock_sessions(stores: &[SessionStore], sessions: &[Vec<SessionId>]) -> Result<SessionLocks> {
    let count: usize = sessions.iter().map(Vec::len).sum();
    #[cfg(unix)]
    let limit = OpenFileLimit::raise(count);
    let mut writers = Vec::with_capacity(count);
    for (store, ids) in stores.iter().zip(sessions) {
        for id in ids {
            writers.push(store.try_session_writer(*id).map_err(|error| {
                let advice = match &error {
                    SessionError::WriterBusy(_) => format!(
                        "close the Vanora sessions in {}",
                        store.sessions_dir().display()
                    ),
                    #[cfg(unix)]
                    SessionError::Io { source, .. }
                        if source.raw_os_error() == Some(libc::EMFILE) =>
                    {
                        let needed = count + 256;
                        format!(
                            "the migration locks all {count} saved sessions, which takes more \
                             open files than this process may have; allow at least {needed}, for \
                             example with `ulimit -n {needed}`, and start Vanora again"
                        )
                    }
                    _ => "lock the saved sessions".to_owned(),
                };
                anyhow::Error::new(error).context(advice)
            })?);
        }
    }
    Ok(SessionLocks {
        _writers: writers,
        #[cfg(unix)]
        _limit: limit,
    })
}

/// The limits on open files before they were raised. Dropping this puts them back, so that
/// programs started later do not inherit an unusual one.
#[cfg(unix)]
struct OpenFileLimit(rustix::process::Rlimit);

#[cfg(unix)]
impl OpenFileLimit {
    /// Let this process open `additional` more files, as far as the system allows it.
    fn raise(additional: usize) -> Option<Self> {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

        let before = getrlimit(Resource::Nofile);
        let soft = before.current?;
        let wanted = soft
            .saturating_add(additional as u64)
            .min(before.maximum.unwrap_or(u64::MAX));
        // macOS refuses more than the kernel gives any process, which the hard limit does not
        // show. That is 10,240 or more.
        [wanted, wanted.min(10_240)]
            .into_iter()
            .filter(|limit| *limit > soft)
            .any(|limit| {
                let raised = Rlimit {
                    current: Some(limit),
                    ..before
                };
                setrlimit(Resource::Nofile, raised).is_ok()
            })
            .then(|| Self(before))
    }
}

#[cfg(unix)]
impl Drop for OpenFileLimit {
    fn drop(&mut self) {
        let _ = rustix::process::setrlimit(rustix::process::Resource::Nofile, self.0);
    }
}

fn remove_file(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("retire {}", path.display())),
    }
}

fn contents<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("read legacy JSON {}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn entries(directory: &Path) -> Result<Vec<PathBuf>> {
    match fs::read_dir(directory) {
        Ok(entries) => Ok(entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<_>>()?),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("read {}", directory.display())),
    }
}

fn import_state(directory: &Path, retiring: &mut Vec<PathBuf>) -> Result<()> {
    let mut connection = state::open(&state::path(directory))?;
    for name in LEGACY_DATABASES {
        let source = directory.join(name);
        if source.try_exists()? {
            import_sqlite(&mut connection, &source, name)
                .with_context(|| format!("import {}", source.display()))?;
            retiring.push(source);
        }
        for suffix in ["-wal", "-shm", ".lock"] {
            retiring.push(directory.join(format!("{name}{suffix}")));
        }
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let trust = directory.join("workspace-trust.json");
    if let Some(decisions) = contents::<BTreeMap<String, bool>>(&trust)? {
        for (workspace, trusted) in decisions {
            transaction.execute(
                "INSERT INTO workspace_trust VALUES (?1, ?2) ON CONFLICT(workspace) DO NOTHING",
                params![workspace, trusted],
            )?;
            let saved: bool = transaction.query_row(
                "SELECT trusted FROM workspace_trust WHERE workspace = ?1",
                [&workspace],
                |row| row.get(0),
            )?;
            ensure!(
                saved == trusted,
                "conflicting trust decision for {workspace}"
            );
        }
        retiring.extend([trust, directory.join("workspace-trust.lock")]);
    }
    let hosts = directory.join("paired-hosts.json");
    if let Some(profiles) = contents::<BTreeMap<String, Value>>(&hosts)? {
        for (name, profile) in profiles {
            let payload = serde_json::to_string(&profile)?;
            transaction.execute(
                "INSERT INTO paired_hosts VALUES (?1, ?2) ON CONFLICT(name) DO NOTHING",
                params![name, payload],
            )?;
            let saved: String = transaction.query_row(
                "SELECT credentials FROM paired_hosts WHERE name = ?1",
                [&name],
                |row| row.get(0),
            )?;
            ensure!(
                serde_json::from_str::<Value>(&saved)? == profile,
                "conflicting paired host {name}"
            );
        }
        retiring.extend([hosts, directory.join("paired-hosts.lock")]);
    }
    let relay = directory.join("grants.relay-identity.json");
    // Earlier builds stored more than the device seed here. Keep the whole
    // document, but tell two identities apart only by the seed, which is all
    // that identifies this computer.
    if let Some(document) = contents::<Value>(&relay)? {
        let identity = state::StoredRelayIdentity::deserialize(&document)
            .with_context(|| format!("read legacy JSON {}", relay.display()))?;
        transaction.execute(
            "INSERT INTO relay_identity VALUES (1, ?1) ON CONFLICT(id) DO NOTHING",
            [serde_json::to_string(&document)?],
        )?;
        let saved: String = transaction.query_row(
            "SELECT identity FROM relay_identity WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        let saved: state::StoredRelayIdentity = serde_json::from_str(&saved)?;
        ensure!(
            saved.device_seed == identity.device_seed,
            "conflicting Relay host identity"
        );
        retiring.push(relay);
    }
    import_teams(&transaction, directory, retiring)?;
    transaction.commit()?;
    Ok(())
}

fn import_sqlite(connection: &mut Connection, path: &Path, name: &str) -> Result<()> {
    let absolute = dunce::canonicalize(path)?;
    let mut source =
        url::Url::from_file_path(absolute).map_err(|_| anyhow::anyhow!("invalid database path"))?;
    source.set_query(Some("mode=ro"));
    connection.execute("ATTACH DATABASE ?1 AS legacy", [source.as_str()])?;
    let result = (|| -> Result<()> {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let tables: &[&str] = match name {
            "grants.sqlite" => &[
                "session_grants",
                "lan_invitation",
                "lan_devices",
                "desktop_shared_sessions",
            ],
            "host-tasks.sqlite" => &["host_tasks", "host_task_directory_identities"],
            "rpc-requests.sqlite" => &[
                "rpc_requests",
                "session_runs",
                "session_archives",
                "session_requests",
                "session_request_tombstones",
            ],
            _ => unreachable!("unknown legacy database"),
        };
        let retired = if name == "grants.sqlite" {
            LEGACY_PAIRING_TABLES
        } else {
            &[]
        };
        let present = validate_tables(&transaction, tables, retired)?;
        match name {
            "grants.sqlite" => {
                let mut query = transaction
                    .prepare("SELECT name FROM pragma_table_info('session_grants', 'legacy')")?;
                let columns = query
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<HashSet<_>>>()?;
                drop(query);
                ensure!(!columns.is_empty(), "missing session grants table");
                let destinations = "grant_id, session_id, permission, token_hash, created_at_ms, revoked_at_ms, expires_at_ms, participant_name";
                let expiry = if columns.contains("expires_at_ms") {
                    "expires_at_ms"
                } else {
                    "NULL"
                };
                let participant = if columns.contains("participant_name") {
                    "participant_name"
                } else {
                    "NULL"
                };
                let source = format!(
                    "grant_id, session_id, permission, token_hash, created_at_ms, revoked_at_ms, {expiry}, {participant}"
                );
                import_table(&transaction, "session_grants", destinations, &source)?;
                import_table(&transaction, "desktop_shared_sessions", "*", "*")?;
                for &table in retired {
                    if present.contains(table) {
                        archive_pairing_rows(
                            &transaction,
                            table,
                            &format!("SELECT * FROM legacy.{table}"),
                        )?;
                    }
                }
                for table in ["lan_invitation", "lan_devices"] {
                    import_pairing_records(&transaction, &present, table)?;
                }
            }
            "host-tasks.sqlite" => {
                import_table(&transaction, "host_tasks", "*", "*")?;
                import_table(&transaction, "host_task_directory_identities", "*", "*")?;
            }
            "rpc-requests.sqlite" => {
                for table in [
                    "rpc_requests",
                    "session_runs",
                    "session_archives",
                    "session_requests",
                    "session_request_tombstones",
                ] {
                    import_table(&transaction, table, "*", "*")?;
                }
            }
            _ => unreachable!("unknown legacy database"),
        }
        transaction.commit()?;
        Ok(())
    })();
    let detach = connection.execute("DETACH DATABASE legacy", []);
    result?;
    detach?;
    Ok(())
}

fn validate_tables(
    connection: &Connection,
    expected: &[&str],
    retired: &[&str],
) -> Result<HashSet<String>> {
    let mut statement = connection.prepare(
        "SELECT name FROM legacy.sqlite_schema WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
    )?;
    let tables = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    ensure!(
        tables.contains(expected[0]),
        "missing legacy table {}",
        expected[0]
    );
    for table in &tables {
        ensure!(
            expected.contains(&table.as_str()) || retired.contains(&table.as_str()),
            "unrecognized legacy table {table}"
        );
    }
    Ok(tables)
}

fn import_pairing_records(
    connection: &Connection,
    present: &HashSet<String>,
    table: &str,
) -> Result<()> {
    if !present.contains(table) {
        return Ok(());
    }
    let (key, reference, scope_tables) = match table {
        "lan_invitation" => (
            "code_hash",
            "code_hash",
            ["relay_approval_circles", "remote_device_approvals"],
        ),
        "lan_devices" => (
            "id",
            "device_id",
            ["relay_device_circles", "remote_device_scopes"],
        ),
        _ => unreachable!("unknown legacy pairing table"),
    };
    let scopes: Vec<_> = scope_tables
        .into_iter()
        .filter(|scope| present.contains(*scope))
        .map(|scope| format!("SELECT {reference} FROM legacy.{scope}"))
        .collect();
    if scopes.is_empty() {
        return import_table(connection, table, "*", "*");
    }
    let scopes = scopes.join(" UNION ALL ");
    // Scoped credentials must be paired again under the current authorization
    // model. Preserve the original credential records with their restrictions.
    archive_pairing_rows(
        connection,
        table,
        &format!("SELECT * FROM legacy.{table} WHERE {key} IN ({scopes})"),
    )?;
    import_rows(
        connection,
        table,
        "*",
        &format!("SELECT * FROM legacy.{table} WHERE {key} NOT IN ({scopes})"),
    )
}

fn archive_pairing_rows(connection: &Connection, table: &str, query: &str) -> Result<()> {
    let archive = format!("main.migrated_{table}");
    connection.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {archive} AS SELECT * FROM ({query}) LIMIT 0;
         INSERT INTO {archive} {query} EXCEPT SELECT * FROM {archive};"
    ))?;
    Ok(())
}

fn import_table(connection: &Connection, table: &str, columns: &str, source: &str) -> Result<()> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM legacy.sqlite_schema WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(());
    }
    import_rows(
        connection,
        table,
        columns,
        &format!("SELECT {source} FROM legacy.{table} WHERE 1"),
    )
}

fn import_rows(connection: &Connection, table: &str, columns: &str, query: &str) -> Result<()> {
    let target = if columns == "*" {
        format!("main.{table}")
    } else {
        format!("main.{table} ({columns})")
    };
    connection.execute(
        &format!("INSERT INTO {target} {query} ON CONFLICT DO NOTHING"),
        [],
    )?;
    let missing: bool = connection.query_row(
        &format!("SELECT EXISTS({query} EXCEPT SELECT {columns} FROM main.{table})"),
        [],
        |row| row.get(0),
    )?;
    ensure!(!missing, "conflicting rows in {table}");
    Ok(())
}

fn import_workflow_history(store: &SessionStore, retiring: &mut Vec<PathBuf>) -> Result<()> {
    if !has_workflows(store.sessions_dir())? {
        return Ok(());
    }
    let mut connection = state::open(&store.workflow_database())?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut directories = entries(&store.sessions_dir().join(".workflows"))?;
    directories.sort();
    for directory in directories
        .into_iter()
        .filter(|directory| directory.is_dir())
    {
        let id: SessionId = directory
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid workflow session directory")?
            .parse()?;
        for path in entries(&directory)?
            .into_iter()
            .filter(|path| is_json(path))
        {
            workflow::import_record(&transaction, id, &fs::read(&path)?)
                .with_context(|| format!("import {}", path.display()))?;
            retiring.push(path);
        }
    }
    transaction.commit()?;
    Ok(())
}

fn team_roots(directory: &Path) -> Result<Vec<PathBuf>> {
    let legacy = directory.join("team");
    let mut roots = entries(&legacy.join("teams"))?
        .into_iter()
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    if legacy.try_exists()? {
        roots.push(legacy);
    }
    Ok(roots)
}

fn import_teams(
    connection: &Connection,
    directory: &Path,
    retiring: &mut Vec<PathBuf>,
) -> Result<()> {
    for root in team_roots(directory)? {
        let members = root.join("sessions");
        let board = root.join("tasks.json");
        if board.try_exists()? {
            // The old flat board predates team scopes. Give it a named team.
            let name = if root == directory.join("team") {
                "legacy"
            } else {
                root.file_name()
                    .and_then(|name| name.to_str())
                    .context("invalid team name")?
            };
            team::import_board(connection, name, &fs::read(&board)?, members.is_dir())?;
            retiring.extend([board, root.join("tasks.lock")]);
        }
        for registration in entries(&members)?.into_iter().filter(|path| is_json(path)) {
            if let Some(record) = contents::<Value>(&registration)? {
                if let Some(pid) = record
                    .get("pid")
                    .and_then(Value::as_u64)
                    .and_then(|pid| u32::try_from(pid).ok())
                {
                    let updated_at = record
                        .get("updated_at")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    ensure!(
                        !daemon::endpoint_is_live(pid)
                            || updated_at.saturating_add(team::SESSION_TTL_SECS) < now_secs(),
                        "close the live Team session registered in {}",
                        registration.display()
                    );
                }
                retiring.push(registration);
            }
        }
    }
    Ok(())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Deserialize)]
struct LegacyVanoraCatalog {
    version: u32,
    entries: Vec<LegacyCatalogEntry>,
}

#[derive(Deserialize)]
struct LegacyCatalogEntry {
    credential: String,
    models: Vec<crate::runtime::ModelRecord>,
}

fn import_cache(directory: &Path, retiring: &mut Vec<PathBuf>) -> Result<()> {
    let provider_path = directory.join("models-store.json");
    let vanora_path = directory.join("vanora-catalog-cache.json");
    let palette_path = directory.join("terminal-colors.json");
    let providers = contents::<BTreeMap<String, Value>>(&provider_path)?;
    let vanora = contents::<LegacyVanoraCatalog>(&vanora_path)?;
    let palette = contents::<Value>(&palette_path)?;
    let radius = super::super::provider::legacy_radius_catalog_at(directory)?;
    if providers.is_none() && vanora.is_none() && palette.is_none() && radius.is_none() {
        return Ok(());
    }
    let mut connection = cache::open(&cache::path(directory))?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(providers) = providers {
        for (provider, payload) in providers {
            let legacy_radius = provider == "radius"
                && ["etag", "lastModified"]
                    .iter()
                    .any(|key| payload.get(key).is_some_and(|value| !value.is_null()));
            if provider != "vanora" && !legacy_radius {
                cache::put_catalog(&transaction, &provider, "", &payload)?;
            }
        }
        retiring.push(provider_path);
    }
    if let Some(radius) = radius {
        let has_catalog: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM model_catalogs WHERE provider = 'radius' AND credential_scope = '')",
            [], |row| row.get(0),
        )?;
        if !has_catalog {
            cache::put_catalog(&transaction, "radius", "", &radius)?;
        }
    }
    if let Some(vanora) = vanora {
        ensure!(
            vanora.version == 1,
            "unsupported Vanora catalog version {}",
            vanora.version
        );
        for entry in vanora.entries.into_iter().take(8).rev() {
            ensure!(
                entry.credential.len() == 64
                    && entry
                        .credential
                        .bytes()
                        .all(|digit| digit.is_ascii_hexdigit()),
                "invalid credential fingerprint in legacy model cache"
            );
            cache::put_catalog(
                &transaction,
                "vanora",
                &entry.credential.to_ascii_lowercase(),
                &entry.models,
            )?;
        }
        retiring.push(vanora_path);
    }
    if let Some(palette) = palette {
        transaction.execute(
            "INSERT INTO terminal_palette VALUES (1, ?1) ON CONFLICT(id) DO NOTHING",
            [serde_json::to_string(&palette)?],
        )?;
        retiring.push(palette_path);
    }
    transaction.commit()?;
    Ok(())
}

fn import_remote_settings(directory: &Path, retiring: &mut Vec<PathBuf>) -> Result<()> {
    let remote_path = directory.join("remote.json");
    let old_host = directory.join("daemon.json.remote-host-config.json");
    let interfaces = directory.join("daemon.json.lan-interfaces.json");
    let discovery = directory.join("daemon.json.lan-discovery.json");
    let old_identity = directory.join("daemon.json.relay-identity.json");

    let mut remote = contents::<Map<String, Value>>(&remote_path)?.unwrap_or_default();
    let host = contents::<Map<String, Value>>(&old_host)?;
    let interfaces_value = contents::<Vec<String>>(&interfaces)?;
    if let Some(host) = &host {
        for (old, new) in [
            ("host_name", "hostname"),
            (
                "auto_approve_same_account",
                "relay_auto_approve_same_account",
            ),
        ] {
            if let Some(value) = host.get(old) {
                remote.entry(new).or_insert_with(|| value.clone());
            }
        }
        if let Some(url) = host.get("relay").and_then(|relay| relay.get("url")) {
            remote.entry("relay_url").or_insert_with(|| url.clone());
        }
    }
    if let Some([interface]) = interfaces_value.as_deref() {
        remote
            .entry("listen")
            .or_insert_with(|| serde_json::json!({"interface": interface, "port": 7717}));
    }
    if !remote.is_empty() {
        settings::edit_settings_value_at(&directory.join("settings.json"), "remote", |current| {
            let mut merged = current
                .as_ref()
                .map(|value| {
                    value
                        .as_object()
                        .cloned()
                        .context("saved remote settings must be an object")
                })
                .transpose()?
                .unwrap_or_default();
            for (key, value) in remote {
                ensure!(
                    merged.get(&key).is_none_or(|saved| saved == &value),
                    "conflicting remote setting {key}"
                );
                merged.insert(key, value);
            }
            let merged = Value::Object(merged);
            serde_json::from_value::<crate::protocol::remote::RemoteOptions>(merged.clone())?;
            *current = Some(merged);
            Ok(())
        })?;
    }
    // Earlier builds used a different Relay identity and allowed multiple selectable
    // interfaces. Preserve these inputs for inspection in the private state database.
    let archive = serde_json::json!({
        "host": host,
        "interfaces": interfaces_value,
        "discovery": contents::<bool>(&discovery)?,
        "relay_identity": contents::<Value>(&old_identity)?,
    });
    if archive
        .as_object()
        .is_some_and(|fields| fields.values().any(|value| !value.is_null()))
    {
        state::open(&state::path(directory))?.execute(
            "INSERT INTO migrated_remote VALUES (1, ?1) ON CONFLICT(id) DO NOTHING",
            [serde_json::to_string(&archive)?],
        )?;
    }
    // The newer remote file takes precedence. Retire its older sources first so
    // a retry after interrupted cleanup will not import the superseded values.
    for path in [old_host, interfaces, discovery, old_identity, remote_path] {
        if path.try_exists()? {
            retiring.push(path);
        }
    }
    for file in ["daemon.json", "daemon.json.relay-active.json"] {
        let path = directory.join(file);
        if path.try_exists()? {
            if let Some(pid) = contents::<Value>(&path)?
                .and_then(|value| value.get("pid")?.as_u64())
                .and_then(|pid| u32::try_from(pid).ok())
            {
                ensure!(
                    !daemon::endpoint_is_live(pid),
                    "stop the Vanora process registered in {}",
                    path.display()
                );
            }
            retiring.push(path);
        }
    }
    retiring.extend([
        directory.join("daemon.json.lock"),
        directory.join("daemon.json.remote-host-config.json.lock"),
    ]);
    Ok(())
}

fn import_identity_files(directory: &Path, retiring: &mut Vec<PathBuf>) -> Result<()> {
    for source in entries(directory)? {
        if let Some(ip) = source
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("daemon.json.lan-"))
            .and_then(|name| name.strip_suffix(".pem"))
        {
            let ip: IpAddr = ip
                .replace('_', ":")
                .parse()
                .context("invalid legacy LAN certificate address")?;
            let identity = fs::read(&source)?;
            copy_private(&daemon::lan_identity_path(directory, ip), &identity)?;
            retiring.push(source);
        }
    }
    let generic = directory.join("daemon.json.lan.pem");
    if generic.try_exists()? {
        let identity = fs::read(&generic)?;
        let already_migrated = entries(&directory.join("identity"))?.iter().any(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("lan-") && name.ends_with(".pem"))
                && fs::read(path).is_ok_and(|bytes| bytes == identity)
        });
        if !already_migrated {
            copy_private(&directory.join("identity/legacy-lan.pem"), &identity)?;
        }
        retiring.push(generic);
    }
    let log = directory.join("daemon.log");
    if log.try_exists()? {
        copy_private(&directory.join("logs/daemon.log"), &fs::read(&log)?)?;
        retiring.push(log);
    }
    Ok(())
}

fn copy_private(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("missing migration destination directory")?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(data)?;
    temporary.as_file().sync_all()?;
    match crate::file_replace::persist_new(temporary, path) {
        Ok(_) => sync_directory(parent),
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
            ensure!(
                fs::read(path)? == data,
                "conflicting migration destination {}",
                path.display()
            );
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn remove_empty_legacy_directories(directory: &Path, stores: &[SessionStore]) -> Result<()> {
    for store in stores {
        remove_empty_workflow_directories(store)?;
    }
    for path in team_roots(directory)? {
        remove_empty_directory(&path.join("sessions"))?;
    }
    Ok(())
}

fn remove_empty_workflow_directories(store: &SessionStore) -> Result<()> {
    let workflows = store.sessions_dir().join(".workflows");
    for path in entries(&workflows)? {
        remove_empty_directory(&path)?;
    }
    remove_empty_directory(&workflows)
}

fn remove_empty_directory(path: &Path) -> Result<()> {
    if path.is_dir() && entries(path)?.is_empty() {
        fs::remove_dir(path)?;
    }
    Ok(())
}

fn clear_unused_session_locks(store: &SessionStore, sessions: &[SessionId]) -> Result<()> {
    let sessions = sessions.iter().copied().collect::<HashSet<_>>();
    for path in entries(store.sessions_dir())? {
        let Some(id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| {
                name.strip_suffix(".writer.lock")
                    .or_else(|| name.strip_suffix(".lock"))
            })
            .and_then(|id| id.parse::<SessionId>().ok())
        else {
            continue;
        };
        if !sessions.contains(&id) && !store.session_path(id).try_exists()? {
            let _file = lock(&path)?;
            remove_file(&path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::workspace_trust::WorkspaceTrustStore;
    use serde_json::json;

    #[test]
    fn storage_migration_retains_legacy_files_until_conflicts_are_resolved() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let workspace = dunce::canonicalize(root)?;
        let legacy_trust = root.join("workspace-trust.json");
        fs::write(
            &legacy_trust,
            serde_json::to_vec(&BTreeMap::from([(workspace, true)]))?,
        )?;
        let remote = root.join("remote.json");
        fs::write(&remote, br#"{"hostname":"example"}"#)?;
        let model_store = root.join("models-store.json");
        let catalog = json!({"models": []});
        fs::write(
            &model_store,
            serde_json::to_vec(&json!({"openai": catalog}))?,
        )?;
        let trust = WorkspaceTrustStore::new(root);
        trust.set(root, false)?;

        assert!(
            format!("{:#}", migrate_if_needed(root).unwrap_err()).contains("conflicting trust")
        );
        assert!(legacy_trust.is_file() && remote.is_file() && model_store.is_file());
        assert_eq!(trust.status(root)?.trusted, Some(false));

        trust.set(root, true)?;
        migrate_if_needed(root)?;
        assert!(!legacy_trust.exists() && !remote.exists() && !model_store.exists());
        assert_eq!(trust.status(root)?.trusted, Some(true));
        assert_eq!(
            settings::read_user_settings_value(&root.join("settings.json"), "remote")?,
            Some(json!({"hostname": "example"}))
        );
        assert_eq!(cache::catalog(&cache::path(root), "openai")?, Some(catalog));
        Ok(())
    }

    #[test]
    fn a_relay_identity_keeps_the_fields_of_earlier_builds() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let legacy = root.join("grants.relay-identity.json");
        let identity = json!({"device_seed": vec![7; 32], "circle_seed": vec![9; 32]});
        let saved = || -> Result<Value> {
            let connection = state::open(&state::path(root))?;
            let saved: String =
                connection
                    .query_row("SELECT identity FROM relay_identity", [], |row| row.get(0))?;
            Ok(serde_json::from_str(&saved)?)
        };
        fs::write(&legacy, serde_json::to_vec(&identity)?)?;
        migrate_if_needed(root)?;
        assert!(!legacy.exists());
        assert_eq!(saved()?, identity);

        // The same computer's identity, written again by a later build that
        // knew only the seed, is not another identity.
        fs::write(
            &legacy,
            serde_json::to_vec(&json!({"device_seed": vec![7; 32]}))?,
        )?;
        migrate_if_needed(root)?;
        assert!(!legacy.exists());
        assert_eq!(saved()?, identity);

        fs::write(
            &legacy,
            serde_json::to_vec(&json!({"device_seed": vec![8; 32]}))?,
        )?;
        assert!(
            format!("{:#}", migrate_if_needed(root).unwrap_err()).contains("conflicting Relay")
        );
        assert!(legacy.exists());
        Ok(())
    }

    #[test]
    fn opening_a_session_store_removes_the_old_undo_snapshots() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let sessions = directory.path().join("sessions");
        let objects = sessions.join(".undo/worktrees/0a1b/objects.git/objects/ab");
        fs::create_dir_all(&objects)?;
        // Git writes its objects read-only.
        let object = objects.join("cdef");
        fs::write(&object, b"blob")?;
        let mut permissions = fs::metadata(&object)?.permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&object, permissions)?;
        let transcript = sessions.join("kept.jsonl");
        fs::write(&transcript, b"{}\n")?;

        migrate_session_store_if_needed(&SessionStore::from_sessions_dir(sessions.clone()))?;

        assert!(!sessions.join(".undo").exists());
        assert!(transcript.is_file());
        Ok(())
    }
}
