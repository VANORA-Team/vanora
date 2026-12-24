//! Tables shared by the session service and local state stores.

pub(super) const GRANTS: &str = r#"
CREATE TABLE IF NOT EXISTS session_grants (
    grant_id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL,
    permission TEXT NOT NULL CHECK (permission IN ('view', 'message', 'full')),
    token_hash BLOB NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    revoked_at_ms INTEGER CHECK (revoked_at_ms IS NULL OR revoked_at_ms >= 0),
    expires_at_ms INTEGER CHECK (expires_at_ms IS NULL OR expires_at_ms >= 0),
    participant_name TEXT
);
CREATE INDEX IF NOT EXISTS session_grants_by_active_session
    ON session_grants(session_id, created_at_ms, grant_id)
    WHERE revoked_at_ms IS NULL;
CREATE TABLE IF NOT EXISTS desktop_shared_sessions (session_id TEXT PRIMARY KEY NOT NULL);
CREATE INDEX IF NOT EXISTS session_grants_by_full_session
    ON session_grants(session_id) WHERE permission = 'full';
CREATE INDEX IF NOT EXISTS session_grants_by_collaborator_session
    ON session_grants(session_id) WHERE permission IN ('message', 'full');
"#;

pub(super) const PAIRING: &str = "
CREATE TABLE IF NOT EXISTS lan_invitation (
    slot INTEGER PRIMARY KEY CHECK (slot = 1),
    code_hash BLOB NOT NULL,
    expires_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS lan_devices (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    token_hash BLOB NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS relay_paired_devices (
    device_id TEXT PRIMARY KEY NOT NULL,
    fingerprint TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS relay_paired_devices_by_fingerprint ON relay_paired_devices(fingerprint);
CREATE TRIGGER IF NOT EXISTS relay_paired_devices_on_revoke AFTER DELETE ON lan_devices
BEGIN
    DELETE FROM relay_paired_devices WHERE device_id=OLD.id;
END;";

pub(super) const TEAM_MEMBERSHIPS: &str = "
CREATE TABLE IF NOT EXISTS team_memberships (
    id TEXT PRIMARY KEY NOT NULL,
    team TEXT NOT NULL,
    name TEXT NOT NULL,
    record TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS team_memberships_by_team ON team_memberships(team);
";

/// Give the team members that are online at the upgrade their lasting place, so closing their
/// sessions does not take them off their teams. The team directory name stands in for its name
/// until the member's next registration writes the real one; the window is the lifetime of a
/// registration without a refresh.
pub(super) const TEAM_MEMBERSHIP_BACKFILL: &str = "
INSERT OR IGNORE INTO team_memberships (id, team, name, record)
SELECT id, team,
       CASE WHEN team GLOB '*-[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]'
            THEN substr(team, 1, length(team) - 9) ELSE team END,
       registration
FROM team_members
WHERE updated_at >= CAST(strftime('%s','now') AS INTEGER) - 120;
";

pub(super) const HOST_TASKS: &str = "
CREATE TABLE IF NOT EXISTS host_tasks (
    id TEXT PRIMARY KEY,
    fingerprint BLOB NOT NULL,
    submitted_by TEXT NOT NULL,
    status TEXT NOT NULL,
    workspace TEXT NOT NULL,
    session_id TEXT UNIQUE,
    updated_at_ms INTEGER NOT NULL,
    record TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS host_tasks_by_workspace ON host_tasks(workspace, updated_at_ms DESC);
CREATE TABLE IF NOT EXISTS host_task_directory_identities (
    task_id TEXT PRIMARY KEY REFERENCES host_tasks(id),
    identity TEXT NOT NULL
);
";

pub(crate) const RPC_REQUESTS: &str = r#"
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

pub(crate) const SESSION_RUNS: &str = r#"
CREATE TABLE IF NOT EXISTS session_runs (
    session_id TEXT NOT NULL PRIMARY KEY,
    active_run_id TEXT,
    last_run_id TEXT,
    last_outcome TEXT CHECK (last_outcome IN ('completed', 'aborted', 'failed', 'interrupted')),
    CHECK ((last_run_id IS NULL) = (last_outcome IS NULL))
);
"#;

pub(crate) const SESSION_ARCHIVES: &str = r#"
CREATE TABLE IF NOT EXISTS session_archives (
    session_id TEXT NOT NULL PRIMARY KEY,
    archived_at_ms INTEGER NOT NULL CHECK (archived_at_ms >= 0)
);
"#;

pub(crate) const SESSION_REQUESTS: &str = r#"
CREATE TABLE IF NOT EXISTS session_requests (
    request_key BLOB NOT NULL PRIMARY KEY CHECK (length(request_key) = 32),
    fingerprint BLOB NOT NULL CHECK (length(fingerprint) = 32),
    session_id TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS session_request_tombstones (
    session_id TEXT NOT NULL PRIMARY KEY
);
"#;

pub(super) fn initialize(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    for table in [
        GRANTS,
        PAIRING,
        TEAM_MEMBERSHIPS,
        HOST_TASKS,
        RPC_REQUESTS,
        SESSION_RUNS,
        SESSION_ARCHIVES,
        SESSION_REQUESTS,
    ] {
        connection.execute_batch(table)?;
    }
    Ok(())
}
