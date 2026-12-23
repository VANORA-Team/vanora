//! Host-authorized directory selection and workspace session routes.

use std::{collections::BTreeMap, fs, path::Path};

use crate::protocol::{
    MAX_RPC_REQUEST_ID_BYTES, PROTOCOL_VERSION,
    workspace::{
        HostTaskDirectoryPage, HostWorkspace, HostWorkspaceDirectory, WorkspacePathRequest,
        WorkspaceSessionCreateRequest, WorkspaceSessionRequest, WorkspaceTrustStatus,
        WorkspaceTrustUpdate,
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
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::server::{
    ServerState, SessionAccessError, SessionHttpError,
    access::{AuthenticatedPrincipal, authenticate_host, authorize_host_session},
    http::{authorized_task_session, created_session_response, parse_session_id},
    rpc_request_store::SessionRequestReservation,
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

#[allow(dead_code)]
pub(crate) async fn create_session(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<WorkspaceSessionRequest>,
) -> Result<Json<Value>, StatusCode> {
    let principal = authenticate_host(&headers, &state)?;
    let session_id = open_workspace_session(&state, principal, request.into())
        .await
        .map_err(session_http_status)?;
    Ok(created_session_response(session_id))
}

pub(crate) async fn create_session_request(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<WorkspaceSessionCreateRequest>,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate_host(&headers, &state)?;
    let session_id = open_workspace_session(&state, principal, request).await?;
    Ok(created_session_response(session_id).into_response())
}

async fn open_workspace_session(
    state: &ServerState,
    principal: AuthenticatedPrincipal,
    request: WorkspaceSessionCreateRequest,
) -> Result<SessionId, SessionHttpError> {
    // Launch options can load plugins and credentials into this Core, and a
    // resumed conversation can move to another folder, so both come only from
    // the owner's own terminals.
    if (!request.launch.is_empty() || request.resume.is_some())
        && !matches!(principal, AuthenticatedPrincipal::Owner)
    {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let request_id = request.request_id.clone();
    if let Some(request_id) = request_id.as_deref()
        && (request_id.trim().is_empty() || request_id.len() > MAX_RPC_REQUEST_ID_BYTES)
    {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let requested = request.path;
    let launch = request.launch;
    let resume_raw = request.resume;
    let path = blocking(move || canonical_directory(Path::new(&requested))).await?;
    let resume_id = resume_raw
        .as_deref()
        .map(str::parse::<SessionId>)
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if let Some(session_id) = resume_id {
        let session = if launch.is_empty() {
            state.sessions.reopen_session_in(session_id, &path).await
        } else {
            state
                .sessions
                .reopen_session_in_with_launch(session_id, &path, launch.clone())
                .await
        }
        .map_err(|error| match error {
            SessionAccessError::NotFound(_) => {
                SessionHttpError::Access(SessionAccessError::NotFound(session_id))
            }
            SessionAccessError::Archived(_) => {
                SessionHttpError::Access(SessionAccessError::Archived(session_id))
            }
            SessionAccessError::InUse(_) => {
                SessionHttpError::Access(SessionAccessError::InUse(session_id))
            }
            SessionAccessError::Failed(error) => open_failed(&principal, &error),
        })?;
        let resumed_id = session.session_id();
        if let Some(request_id) = request_id {
            let fingerprint = workspace_session_fingerprint(&path, &launch, resume_raw.as_deref())?;
            let database = state
                .sessions
                .runtime_store()
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let reservation = tokio::task::spawn_blocking(move || {
                database.reserve_existing_session_request(&request_id, fingerprint, resumed_id)
            })
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            if matches!(reservation, SessionRequestReservation::Conflict) {
                return Err(SessionHttpError::RequestIdConflict);
            }
        }
        return Ok(resumed_id);
    }
    let reserved = if let Some(request_id) = request_id {
        let fingerprint = workspace_session_fingerprint(&path, &launch, None)?;
        let database = state
            .sessions
            .runtime_store()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let reservation = tokio::task::spawn_blocking(move || {
            database.reserve_session_request(&request_id, fingerprint)
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        match reservation {
            SessionRequestReservation::Reserved(id) => Some(id),
            SessionRequestReservation::Conflict => {
                return Err(SessionHttpError::RequestIdConflict);
            }
        }
    } else {
        None
    };
    let session_id = reserved.unwrap_or_else(SessionId::new);
    if reserved.is_some() {
        if saved_session_exists(&state.sessions, session_id)? {
            return Ok(session_id);
        }
        if state
            .sessions
            .runtime_store()
            .and_then(|store| store.session_retired(session_id))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            return Err(SessionHttpError::Access(SessionAccessError::NotFound(
                session_id,
            )));
        }
    }
    let result = if launch.is_empty() {
        state
            .sessions
            .create_workspace_session(session_id, &path)
            .await
    } else {
        state
            .sessions
            .create_launched_session(session_id, &path, launch)
            .await
    };
    match result {
        Ok(session) => Ok(session.session_id()),
        Err(error) => {
            // A concurrent retry with the same requestId may have created the
            // reserved ID before this attempt registered its worker.
            if reserved.is_some()
                && saved_session_exists(&state.sessions, session_id).unwrap_or(false)
            {
                return Ok(session_id);
            }
            Err(open_failed(&principal, &error))
        }
    }
}

/// The reason can name files of this computer, so only its owner sees it.
fn open_failed(principal: &AuthenticatedPrincipal, error: &anyhow::Error) -> SessionHttpError {
    eprintln!("vanora: remote workspace operation: {error:#}");
    SessionHttpError::OpenFailed(
        matches!(principal, AuthenticatedPrincipal::Owner).then(|| format!("{error:#}")),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceSessionFingerprint<'a> {
    path: String,
    launch: &'a [String],
    resume: Option<&'a str>,
}

fn workspace_session_fingerprint(
    path: &Path,
    launch: &[String],
    resume: Option<&str>,
) -> Result<[u8; 32], StatusCode> {
    let value = WorkspaceSessionFingerprint {
        path: path_string(path)?,
        launch,
        resume,
    };
    let encoded = serde_json::to_vec(&value).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Sha256::digest(encoded).into())
}

fn saved_session_exists(
    sessions: &crate::server::SessionManager,
    session_id: SessionId,
) -> Result<bool, StatusCode> {
    if sessions.supervisor.get(session_id).is_some() {
        return Ok(true);
    }
    match sessions.store.session_path(session_id).try_exists() {
        Ok(false) => Ok(false),
        Ok(true) => match sessions.store.session_summary(session_id) {
            Ok(_) => Ok(true),
            Err(SessionError::SessionNotFound(_)) => Ok(false),
            Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
        },
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

#[allow(dead_code)]
fn session_http_status(error: SessionHttpError) -> StatusCode {
    match error {
        SessionHttpError::Status(status) => status,
        SessionHttpError::Access(SessionAccessError::NotFound(_)) => StatusCode::NOT_FOUND,
        SessionHttpError::Access(
            SessionAccessError::Archived(_) | SessionAccessError::InUse(_),
        ) => StatusCode::CONFLICT,
        SessionHttpError::Access(SessionAccessError::Failed(error)) => internal_error(error),
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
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

#[cfg(test)]
mod session_request_tests {
    use super::*;
    use crate::runtime::{SessionStore, ThinkingSelection};
    use axum::body::to_bytes;
    use axum::http::header;

    fn owner_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    #[tokio::test]
    async fn workspace_session_request_id_is_idempotent_and_rejects_changed_parameters() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let sessions = crate::server::SessionManager::new(
            SessionStore::project(directory.path()),
            crate::server::sessions::test_config::test_config(
                directory.path(),
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
        );
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &directory.path().join("grants.sqlite"),
        )
        .unwrap();
        let headers = owner_headers(&state.owner_token);
        let request = |path: &std::path::Path| WorkspaceSessionCreateRequest {
            path: path.to_string_lossy().into_owned(),
            launch: Vec::new(),
            resume: None,
            request_id: Some("workspace-request-1".to_owned()),
        };

        let first_response =
            create_session_request(State(state.clone()), headers.clone(), Json(request(&first)))
                .await
                .unwrap();
        assert_eq!(first_response.status(), StatusCode::OK);
        let body = to_bytes(first_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let created: Value = serde_json::from_slice(&body).unwrap();
        let session_id = created["sessionId"].as_str().unwrap().to_owned();

        let retry =
            create_session_request(State(state.clone()), headers.clone(), Json(request(&first)))
                .await
                .unwrap();
        assert_eq!(retry.status(), StatusCode::OK);
        let body = to_bytes(retry.into_body(), usize::MAX).await.unwrap();
        let retried: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(retried["sessionId"], session_id);

        let conflict = create_session_request(State(state), headers, Json(request(&second)))
            .await
            .unwrap_err()
            .into_response();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        let body = to_bytes(conflict.into_body(), usize::MAX).await.unwrap();
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "request_id_conflict");
        sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn resumed_session_request_id_retries_without_creating_an_empty_session() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let canonical = workspace.canonicalize().unwrap();
        let sessions = crate::server::SessionManager::new(
            SessionStore::project(directory.path()),
            crate::server::sessions::test_config::test_config(
                directory.path(),
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
        );
        let original = sessions
            .create_workspace_session(SessionId::new(), &canonical)
            .await
            .unwrap();
        let original_id = original.session_id().to_string();
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &directory.path().join("grants.sqlite"),
        )
        .unwrap();
        let headers = owner_headers(&state.owner_token);
        let request = WorkspaceSessionCreateRequest {
            path: workspace.to_string_lossy().into_owned(),
            launch: Vec::new(),
            resume: Some(original_id.clone()),
            request_id: Some("resume-request-1".to_owned()),
        };

        for _ in 0..2 {
            let response = create_session_request(
                State(state.clone()),
                headers.clone(),
                Json(request.clone()),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let created: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(created["sessionId"], original_id);
        }
        let saved = sessions
            .runtime_store()
            .unwrap()
            .session_retired(original_id.parse().unwrap())
            .unwrap();
        assert!(
            !saved,
            "resuming must not retire or replace the original session"
        );
        sessions.shutdown_workers().await.unwrap();
    }
}

#[cfg(test)]
mod workspace_trust_tests {
    use super::*;
    use crate::protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord};
    use crate::runtime::{SessionStore, ThinkingSelection};
    use axum::body::to_bytes;
    use axum::http::header;

    const MODEL: &str = "gpt-4o-mini";

    fn owner_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    fn test_manager(root: &Path, startup: &Path) -> crate::server::SessionManager {
        let mut config = crate::server::sessions::test_config::test_config(
            startup,
            MODEL,
            ThinkingSelection::Unspecified,
        );
        config.agent_user_dir = root.join("user/config/agents");
        config.workspace_trusted = false;
        crate::server::SessionManager::new(SessionStore::project(startup), config)
    }

    fn project_workspace(root: &Path) -> std::path::PathBuf {
        let workspace = root.join("workspace");
        let prompts = workspace.join(".vanora/prompts");
        fs::create_dir_all(&prompts).unwrap();
        fs::write(prompts.join("project-only.md"), "A project-local prompt.").unwrap();
        resolve_workspace(&workspace).unwrap()
    }

    /// Windows lets every user create a junction, but not a symbolic link.
    fn link_directory(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let created = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .args([link, target])
                .output()
                .unwrap();
            assert!(created.status.success(), "{created:?}");
        }
    }

    async fn created_session_id(response: Response) -> SessionId {
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let created: Value = serde_json::from_slice(&body).unwrap();
        created["sessionId"].as_str().unwrap().parse().unwrap()
    }

    async fn command_names(
        sessions: &crate::server::SessionManager,
        session_id: SessionId,
    ) -> Vec<String> {
        let handle = sessions.supervisor.get(session_id).expect("session worker");
        let response = handle
            .request(RpcInputRecord::Command(RpcCommand::GetCommands {
                id: Some("commands".to_owned()),
            }))
            .await
            .unwrap()
            .expect("get_commands response");
        let RpcOutputRecord::Response(response) = response else {
            panic!("expected get_commands response");
        };
        assert!(
            response.success,
            "get_commands failed: {:?}",
            response.error
        );
        response.data.unwrap()["commands"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|command| command["name"].as_str().map(str::to_owned))
            .collect()
    }

    /// The desktop keeps the folder of a project in lower case with `/`, and a
    /// session records its own with the `\\?\` prefix. Trusting either must
    /// not fail as if the reviewed folder had been replaced.
    #[cfg(windows)]
    #[rstest::rstest]
    #[case::desktop_project(|path: &str| path.replace('\\', "/").to_lowercase())]
    #[case::session_folder(|path: &str| format!(r"\\?\{path}"))]
    #[tokio::test]
    async fn another_spelling_of_the_workspace_sets_its_trust(#[case] spell: fn(&str) -> String) {
        let directory = tempfile::tempdir().unwrap();
        let startup = directory.path().join("startup");
        let workspace = directory.path().join("Workspace");
        fs::create_dir(&startup).unwrap();
        fs::create_dir(&workspace).unwrap();
        let workspace_path = path_string(&resolve_workspace(&workspace).unwrap()).unwrap();
        let sessions = test_manager(directory.path(), &startup);
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &directory.path().join("grants.sqlite"),
        )
        .unwrap();

        let Json(updated) = set_trust(
            State(state.clone()),
            owner_headers(&state.owner_token),
            Json(WorkspaceTrustUpdate {
                path: spell(&workspace_path),
                trusted: true,
            }),
        )
        .await
        .unwrap();
        assert_eq!(updated.path, workspace_path);
        assert_eq!(updated.trusted, Some(true));
        sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn changed_workspace_path_conflicts_when_setting_trust() {
        let directory = tempfile::tempdir().unwrap();
        let startup = directory.path().join("startup");
        let workspace = directory.path().join("workspace");
        let elsewhere = directory.path().join("elsewhere");
        fs::create_dir(&startup).unwrap();
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&elsewhere).unwrap();
        let reviewed = resolve_workspace(&workspace).unwrap();
        let reviewed_path = path_string(&reviewed).unwrap();
        let elsewhere = resolve_workspace(&elsewhere).unwrap();
        let sessions = test_manager(directory.path(), &startup);
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &directory.path().join("grants.sqlite"),
        )
        .unwrap();
        let headers = owner_headers(&state.owner_token);

        let Json(initial) = trust_status(
            State(state.clone()),
            Query(WorkspacePathRequest {
                path: reviewed_path.clone(),
            }),
            headers.clone(),
        )
        .await
        .unwrap();
        assert_eq!(initial.path, reviewed_path);
        assert_eq!(initial.trusted, None);

        fs::remove_dir(&reviewed).unwrap();
        link_directory(&elsewhere, &reviewed);

        let error = set_trust(
            State(state.clone()),
            headers.clone(),
            Json(WorkspaceTrustUpdate {
                path: reviewed_path.clone(),
                trusted: true,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error, StatusCode::CONFLICT);

        let Json(status) = trust_status(
            State(state),
            Query(WorkspacePathRequest {
                path: reviewed_path,
            }),
            headers,
        )
        .await
        .unwrap();
        assert_eq!(status.path, path_string(&elsewhere).unwrap());
        assert_eq!(status.trusted, None);
        sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn revoking_workspace_trust_requires_trust_again_when_reopening_a_session() {
        let directory = tempfile::tempdir().unwrap();
        let startup = directory.path().join("startup");
        fs::create_dir(&startup).unwrap();
        let workspace = project_workspace(directory.path());
        let workspace_path = path_string(&workspace).unwrap();
        let sessions = test_manager(directory.path(), &startup);
        let saved =
            crate::server::sessions::test_config::saved_session(&sessions.store, &workspace, MODEL);
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &directory.path().join("grants.sqlite"),
        )
        .unwrap();
        let headers = owner_headers(&state.owner_token);

        let Json(trusted) = set_trust(
            State(state.clone()),
            headers.clone(),
            Json(WorkspaceTrustUpdate {
                path: workspace_path.clone(),
                trusted: true,
            }),
        )
        .await
        .unwrap();
        assert_eq!(trusted.trusted, Some(true));

        let request = || WorkspaceSessionCreateRequest {
            path: workspace_path.clone(),
            launch: Vec::new(),
            resume: Some(saved.to_string()),
            request_id: None,
        };
        let response =
            create_session_request(State(state.clone()), headers.clone(), Json(request()))
                .await
                .unwrap();
        assert_eq!(created_session_id(response).await, saved);
        assert!(
            command_names(&sessions, saved)
                .await
                .iter()
                .any(|name| name == "project-only")
        );

        let Json(revoked) = set_trust(
            State(state.clone()),
            headers.clone(),
            Json(WorkspaceTrustUpdate {
                path: workspace_path.clone(),
                trusted: false,
            }),
        )
        .await
        .unwrap();
        assert_eq!(revoked.trusted, Some(false));
        assert!(
            sessions.supervisor.get(saved).is_none(),
            "revoking workspace trust must stop its open sessions"
        );

        let response =
            create_session_request(State(state.clone()), headers.clone(), Json(request()))
                .await
                .unwrap();
        assert_eq!(created_session_id(response).await, saved);
        let names = command_names(&sessions, saved).await;
        assert!(
            !names.iter().any(|name| name == "project-only"),
            "reopening after revocation must not load project prompts: {names:?}"
        );
        let Json(status) = session_workspace(State(state), RoutePath(saved.to_string()), headers)
            .await
            .unwrap();
        assert_eq!(status.path, workspace_path);
        assert_eq!(status.trusted, Some(false));
        sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn workspace_trust_persists_across_reopen_and_reapplies_to_the_session() {
        let directory = tempfile::tempdir().unwrap();
        let startup = directory.path().join("startup");
        fs::create_dir(&startup).unwrap();
        let workspace = project_workspace(directory.path());
        let workspace_path = path_string(&workspace).unwrap();
        let grants = directory.path().join("grants.sqlite");

        let saved = {
            let sessions = test_manager(directory.path(), &startup);
            let saved = crate::server::sessions::test_config::saved_session(
                &sessions.store,
                &workspace,
                MODEL,
            );
            let state = crate::server::http::lan_state_for_test(sessions.clone(), &grants).unwrap();
            let headers = owner_headers(&state.owner_token);
            let Json(updated) = set_trust(
                State(state.clone()),
                headers,
                Json(WorkspaceTrustUpdate {
                    path: workspace_path.clone(),
                    trusted: true,
                }),
            )
            .await
            .unwrap();
            assert_eq!(updated.trusted, Some(true));
            sessions.shutdown_workers().await.unwrap();
            saved
        };

        let sessions = test_manager(directory.path(), &startup);
        let state = crate::server::http::lan_state_for_test(sessions.clone(), &grants).unwrap();
        let headers = owner_headers(&state.owner_token);
        let Json(status) = trust_status(
            State(state.clone()),
            Query(WorkspacePathRequest {
                path: workspace_path.clone(),
            }),
            headers.clone(),
        )
        .await
        .unwrap();
        assert_eq!(status.path, workspace_path);
        assert_eq!(status.trusted, Some(true));

        let response = create_session_request(
            State(state),
            headers,
            Json(WorkspaceSessionCreateRequest {
                path: workspace_path,
                launch: Vec::new(),
                resume: Some(saved.to_string()),
                request_id: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(created_session_id(response).await, saved);
        let names = command_names(&sessions, saved).await;
        assert!(
            names.iter().any(|name| name == "project-only"),
            "persisted trust must apply when the saved session reopens: {names:?}"
        );
        sessions.shutdown_workers().await.unwrap();
    }
}
