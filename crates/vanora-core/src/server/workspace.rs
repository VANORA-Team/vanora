//! Host-authorized directory selection and workspace session routes.

use std::{collections::BTreeMap, fs, path::Path};

use crate::protocol::{
    PROTOCOL_VERSION,
    workspace::{
        HostTaskDirectoryPage, HostWorkspace, HostWorkspaceDirectory, WorkspacePathRequest,
        WorkspaceTrustStatus, WorkspaceTrustUpdate,
    },
};
use crate::runtime::{
    SessionError, SessionId,
    workspace_trust::{WorkspaceTrust, WorkspaceTrustStore, resolve_workspace},
};
use axum::{
    Json,
    extract::{Path as RoutePath, Query, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::server::{
    ServerState, SessionAccessError,
    access::{authenticate_host, authorize_host_session},
    http::{authorized_task_session, created_session_response, parse_session_id},
};

const MAX_DIRECTORY_ENTRIES: usize = 500;

#[derive(Deserialize)]
pub(crate) struct BrowseQuery {
    path: Option<String>,
}

pub(crate) async fn browse(
    State(state): State<ServerState>,
    Query(query): Query<BrowseQuery>,
    headers: HeaderMap,
) -> Result<Json<HostWorkspace>, StatusCode> {
    authorize_host_session(&headers, &state)?;
    let path = query
        .path
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| state.sessions.default_workspace().to_path_buf());
    let store = state.sessions.workspace_trust_store();
    blocking(move || read_directory(&store, &path))
        .await
        .map(Json)
}

#[derive(Deserialize)]
pub(crate) struct TaskDirectoryQuery {
    path: String,
    after: Option<String>,
}

pub(crate) async fn browse_task_directory(
    State(state): State<ServerState>,
    Query(query): Query<TaskDirectoryQuery>,
    headers: HeaderMap,
) -> Result<Json<HostTaskDirectoryPage>, StatusCode> {
    authorize_host_session(&headers, &state)?;
    if query
        .after
        .as_ref()
        .is_some_and(|cursor| cursor.len() > 4096)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let store = state.sessions.workspace_trust_store();
    blocking(move || read_directory_page(&store, Path::new(&query.path), query.after.as_deref()))
        .await
        .map(Json)
}

pub(crate) async fn create(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<WorkspacePathRequest>,
) -> Result<Json<HostWorkspace>, StatusCode> {
    authorize_host_session(&headers, &state)?;
    let store = state.sessions.workspace_trust_store();
    blocking(move || {
        let path = Path::new(&request.path);
        check_absolute_path(path)?;
        fs::create_dir_all(path).map_err(path_io_error)?;
        read_directory(&store, path)
    })
    .await
    .map(Json)
}

pub(crate) async fn trust_status(
    State(state): State<ServerState>,
    Query(query): Query<WorkspacePathRequest>,
    headers: HeaderMap,
) -> Result<Json<WorkspaceTrustStatus>, StatusCode> {
    authorize_host_session(&headers, &state)?;
    let store = state.sessions.workspace_trust_store();
    blocking(move || read_trust(&store, Path::new(&query.path)).and_then(trust_response))
        .await
        .map(Json)
}

pub(crate) async fn set_trust(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(update): Json<WorkspaceTrustUpdate>,
) -> Result<Json<WorkspaceTrustStatus>, StatusCode> {
    authorize_host_session(&headers, &state)?;
    let path = Path::new(&update.path);
    check_absolute_path(path)?;
    state
        .sessions
        .set_workspace_trust(path, update.trusted)
        .await
        .map_err(internal_error)?
        .map(trust_response)
        .transpose()?
        .map(Json)
        .ok_or(StatusCode::CONFLICT)
}

pub(crate) async fn session_workspace(
    State(state): State<ServerState>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
) -> Result<Json<WorkspaceTrustStatus>, StatusCode> {
    let principal = authenticate_host(&headers, &state)?;
    let id = parse_session_id(&id)?;
    if let Some(task) = authorized_task_session(&state, &principal, id).await?
        && let Some(path) = task.working_directory
    {
        return Ok(Json(WorkspaceTrustStatus {
            path,
            trusted: Some(task.request.trust_workspace),
        }));
    }
    let sessions = state.sessions;
    let grants = state.grants;
    blocking(move || {
        let workspace = sessions
            .host_session_workspace(id, &grants)
            .map_err(|error| {
                if matches!(
                    error.downcast_ref::<SessionError>(),
                    Some(SessionError::SessionNotFound(_))
                ) {
                    StatusCode::NOT_FOUND
                } else if matches!(
                    error.downcast_ref::<SessionAccessError>(),
                    Some(SessionAccessError::Archived(_))
                ) {
                    StatusCode::CONFLICT
                } else {
                    internal_error(error)
                }
            })?;
        read_trust(&sessions.workspace_trust_store(), &workspace).and_then(trust_response)
    })
    .await
    .map(Json)
}

pub(crate) async fn list_sessions(
    State(state): State<ServerState>,
    Query(query): Query<WorkspacePathRequest>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let principal = authenticate_host(&headers, &state)?;
    let list_revision = state.sessions.store.list_revision().to_string();
    let mut summaries = blocking(move || {
        let path = canonical_directory(Path::new(&query.path))?;
        state
            .sessions
            .workspace_session_summaries(&path, &state.grants)
            .map_err(internal_error)
    })
    .await?;
    state
        .host_tasks
        .filter_session_list(&principal, &mut summaries)
        .await?;
    let ids = summaries
        .iter()
        .map(|item| &item.session_id)
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessions": ids,
        "sessionSummaries": summaries,
        "listRevision": list_revision,
    })))
}

pub(crate) async fn create_session(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<crate::protocol::workspace::WorkspaceSessionRequest>,
) -> Result<Json<Value>, StatusCode> {
    let principal = authenticate_host(&headers, &state)?;
    // Launch options can load plugins and credentials into this Core, and a
    // resumed conversation can move to another folder, so both come only from
    // the owner's own terminals.
    if (!request.launch.is_empty() || request.resume.is_some())
        && !matches!(
            principal,
            crate::server::access::AuthenticatedPrincipal::Owner
        )
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let requested = request.path;
    let path = blocking(move || canonical_directory(Path::new(&requested))).await?;
    if let Some(resume) = request.resume {
        let session_id = resume.parse().map_err(|_| StatusCode::BAD_REQUEST)?;
        let session = state
            .sessions
            .reopen_session_in(session_id, &path)
            .await
            .map_err(|error| match error {
                crate::server::SessionAccessError::NotFound(_) => StatusCode::NOT_FOUND,
                crate::server::SessionAccessError::Archived(_)
                | crate::server::SessionAccessError::InUse(_) => StatusCode::CONFLICT,
                crate::server::SessionAccessError::Failed(error) => internal_error(error),
            })?;
        return Ok(created_session_response(session.session_id()));
    }
    let session = if request.launch.is_empty() {
        state
            .sessions
            .create_workspace_session(SessionId::new(), &path)
            .await
    } else {
        state
            .sessions
            .create_launched_session(SessionId::new(), &path, request.launch)
            .await
    }
    .map_err(internal_error)?;
    Ok(created_session_response(session.session_id()))
}

fn check_absolute_path(path: &Path) -> Result<(), StatusCode> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err(StatusCode::BAD_REQUEST)
    }
}

fn canonical_directory(path: &Path) -> Result<std::path::PathBuf, StatusCode> {
    check_absolute_path(path)?;
    resolve_workspace(path).map_err(|error| {
        error
            .downcast::<std::io::Error>()
            .map_or(StatusCode::BAD_REQUEST, path_io_error)
    })
}

fn path_string(path: &Path) -> Result<String, StatusCode> {
    path.to_str()
        .map(str::to_owned)
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)
}

fn read_trust(store: &WorkspaceTrustStore, path: &Path) -> Result<WorkspaceTrust, StatusCode> {
    let path = canonical_directory(path)?;
    store.status(&path).map_err(internal_error)
}

fn trust_response(trust: WorkspaceTrust) -> Result<WorkspaceTrustStatus, StatusCode> {
    Ok(WorkspaceTrustStatus {
        path: path_string(&trust.workspace)?,
        trusted: trust.trusted,
    })
}

fn read_directory(store: &WorkspaceTrustStore, path: &Path) -> Result<HostWorkspace, StatusCode> {
    Ok(read_directory_page(store, path, None)?.workspace)
}

fn read_directory_page(
    store: &WorkspaceTrustStore,
    path: &Path,
    after: Option<&str>,
) -> Result<HostTaskDirectoryPage, StatusCode> {
    let trust = read_trust(store, path)?;
    let path = trust.workspace;
    let mut directories = BTreeMap::new();
    for entry in fs::read_dir(&path)
        .map_err(path_io_error)?
        .filter_map(Result::ok)
    {
        let child = entry.path();
        if child.is_dir()
            && let (Some(name), Ok(path)) =
                (entry.file_name().into_string().ok(), path_string(&child))
        {
            if after.is_some_and(|cursor| name.as_str() <= cursor) {
                continue;
            }
            directories.insert(name.clone(), HostWorkspaceDirectory { name, path });
            // Keep one extra entry so the next cursor is accurate.
            if directories.len() > MAX_DIRECTORY_ENTRIES + 1 {
                directories.pop_last();
            }
        }
    }
    let next = if directories.len() > MAX_DIRECTORY_ENTRIES {
        directories.pop_last();
        directories.last_key_value().map(|(name, _)| name.clone())
    } else {
        None
    };
    Ok(HostTaskDirectoryPage {
        next,
        workspace: HostWorkspace {
            path: path_string(&path)?,
            parent: path.parent().map(path_string).transpose()?,
            directories: directories.into_values().collect(),
            trusted: trust.trusted,
        },
    })
}

fn internal_error(error: anyhow::Error) -> StatusCode {
    eprintln!("vanora: remote workspace operation: {error:#}");
    StatusCode::INTERNAL_SERVER_ERROR
}

fn path_io_error(error: std::io::Error) -> StatusCode {
    match error.kind() {
        std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
        std::io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
        std::io::ErrorKind::AlreadyExists
        | std::io::ErrorKind::InvalidInput
        | std::io::ErrorKind::NotADirectory => StatusCode::BAD_REQUEST,
        _ => internal_error(error.into()),
    }
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, StatusCode> + Send + 'static,
) -> Result<T, StatusCode> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| internal_error(error.into()))?
}

#[cfg(test)]
mod task_directory_tests {
    use super::*;

    #[test]
    fn host_task_directory_pages_do_not_hide_later_entries() {
        let directory = tempfile::tempdir().unwrap();
        let store = WorkspaceTrustStore::new(directory.path().join("config"));
        for index in (0..=MAX_DIRECTORY_ENTRIES).rev() {
            fs::create_dir(directory.path().join(format!("folder-{index:04}"))).unwrap();
        }
        let first = read_directory_page(&store, directory.path(), None).unwrap();
        assert_eq!(first.workspace.directories.len(), MAX_DIRECTORY_ENTRIES);
        let next = first.next.as_deref().unwrap();
        assert_eq!(first.workspace.directories.last().unwrap().name, next);
        let second = read_directory_page(&store, directory.path(), Some(next)).unwrap();
        assert_eq!(second.workspace.directories.len(), 1);
        assert_eq!(
            second.workspace.directories[0].name,
            format!("folder-{MAX_DIRECTORY_ENTRIES:04}")
        );
        assert!(second.next.is_none());
    }
}
