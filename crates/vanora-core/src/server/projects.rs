//! Projects HTTP routes: manage named groups of working directories and
//! open conversations bound to one.
//!
//! Every route requires a Host principal (owner or paired device). Editing
//! requires the owner: a Project decides what shell commands run and which
//! environment they carry, so a paired device reads Projects but cannot
//! change them.

use std::path::Path;

use crate::protocol::PROTOCOL_VERSION;
use crate::protocol::projects::{
    MASKED_VALUE, Project as ProjectDto, ProjectDirectoryStatus, ProjectEdit,
    ProjectSessionRequest, ProjectVariable,
};
use crate::runtime::SessionId;
use crate::runtime::projects::{Project, ProjectStore, ProjectVariable as ProjectVariableModel};
use crate::runtime::workspace_trust::WorkspaceTrustStore;
use crate::server::access::{AuthenticatedPrincipal, authenticate_host};
use crate::server::http::created_session_response;
use crate::server::{ServerState, SessionHttpError};
use axum::{
    Json,
    extract::{Path as RoutePath, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;

fn store(state: &ServerState) -> ProjectStore {
    ProjectStore::new(state.sessions.user_config_dir().to_path_buf())
}

fn trust_store(state: &ServerState) -> WorkspaceTrustStore {
    state.sessions.workspace_trust_store()
}
/// The API shape of one Project. `mask_secrets` hides vault values, which a
/// principal that cannot edit the Project has no use for.
fn project_dto(project: &Project, mask_secrets: bool) -> Result<ProjectDto, StatusCode> {
    Ok(ProjectDto {
        id: project.id.clone(),
        name: project.name.clone(),
        directories: project
            .directories
            .iter()
            .map(|directory| directory.to_string_lossy().into_owned())
            .collect(),
        variables: project
            .variables
            .iter()
            .map(|variable| ProjectVariable {
                name: variable.name.clone(),
                value: if mask_secrets && variable.vault {
                    MASKED_VALUE.to_owned()
                } else {
                    variable.value.clone()
                },
                vault: variable.vault,
            })
            .collect(),
    })
}

fn projects_response(projects: &[ProjectDto]) -> Response {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "projects": projects,
        })),
    )
        .into_response()
}

pub(crate) async fn list_projects(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let principal = authenticate_host(&headers, &state)?;
    let can_edit = matches!(principal, AuthenticatedPrincipal::Owner);
    let store = store(&state);
    let projects = tokio::task::spawn_blocking(move || -> Result<Vec<ProjectDto>, StatusCode> {
        let projects = store.list().map_err(internal_error)?;
        projects
            .iter()
            .map(|project| project_dto(project, !can_edit))
            .collect()
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Ok(projects_response(&projects))
}

pub(crate) async fn create_project(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(edit): Json<ProjectEdit>,
) -> Result<Response, StatusCode> {
    authorize_owner(&state, &headers)?;
    if edit.name.is_none() || edit.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let store = store(&state);
    let created = tokio::task::spawn_blocking(move || -> Result<Project, StatusCode> {
        let lock = store.lock().map_err(internal_error)?;
        let mut projects = lock.list().map_err(internal_error)?;
        let project = apply_edit(None, &edit, &mut projects)?;
        lock.replace(projects).map_err(internal_error)?;
        Ok(project)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Ok(projects_response(&[project_dto(&created, false)?]))
}

pub(crate) async fn update_project(
    State(state): State<ServerState>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
    Json(edit): Json<ProjectEdit>,
) -> Result<Response, StatusCode> {
    authorize_owner(&state, &headers)?;
    if edit.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let store = store(&state);
    let updated = tokio::task::spawn_blocking(move || -> Result<Project, StatusCode> {
        let lock = store.lock().map_err(internal_error)?;
        let mut projects = lock.list().map_err(internal_error)?;
        let existing = projects
            .iter()
            .find(|project| project.id == id)
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)?;
        let updated = apply_edit(Some(&existing), &edit, &mut projects)?;
        lock.replace(projects).map_err(internal_error)?;
        Ok(updated)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Ok(projects_response(&[project_dto(&updated, false)?]))
}

pub(crate) async fn delete_project(
    State(state): State<ServerState>,
    RoutePath(deleted): RoutePath<String>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let id = deleted.clone();
    authorize_owner(&state, &headers)?;
    let store = store(&state);
    tokio::task::spawn_blocking(move || -> Result<bool, StatusCode> {
        let lock = store.lock().map_err(internal_error)?;
        let mut projects = lock.list().map_err(internal_error)?;
        let before = projects.len();
        projects.retain(|project| project.id != id);
        let removed = projects.len() != before;
        if removed {
            lock.replace(projects).map_err(internal_error)?;
        }
        Ok(removed)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??
    .then_some(())
    .ok_or(StatusCode::NOT_FOUND)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"protocolVersion": PROTOCOL_VERSION, "deleted": deleted})),
    )
        .into_response())
}

/// Read one Project by ID.
pub(crate) async fn get_project(
    State(state): State<ServerState>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let principal = authenticate_host(&headers, &state)?;
    let can_edit = matches!(principal, AuthenticatedPrincipal::Owner);
    let store = store(&state);
    let project = tokio::task::spawn_blocking(move || -> Result<Project, StatusCode> {
        store
            .list()
            .map_err(internal_error)?
            .into_iter()
            .find(|project| project.id == id)
            .ok_or(StatusCode::NOT_FOUND)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Ok(projects_response(&[project_dto(&project, !can_edit)?]))
}

/// Trust statuses of every directory, so a client can show what opening the
/// Project would load.
pub(crate) async fn project_trust(
    State(state): State<ServerState>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
) -> Result<Json<Vec<ProjectDirectoryStatus>>, StatusCode> {
    authenticate_host(&headers, &state)?;
    let store = store(&state);
    let trust = trust_store(&state);
    let statuses =
        tokio::task::spawn_blocking(move || -> Result<Vec<ProjectDirectoryStatus>, StatusCode> {
            let project = store
                .list()
                .map_err(internal_error)?
                .into_iter()
                .find(|project| project.id == id)
                .ok_or(StatusCode::NOT_FOUND)?;
            project
                .directories
                .iter()
                .map(|directory| {
                    let trusted = trust.status(directory).map_err(internal_error)?.trusted;
                    Ok(ProjectDirectoryStatus {
                        path: directory.to_string_lossy().into_owned(),
                        trusted,
                    })
                })
                .collect()
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Ok(Json(statuses))
}

/// Open a conversation in one directory of the Project. The session binds the
/// Project: its file tools and shell reach every directory, and its shell
/// commands start with the Project's environment.
pub(crate) async fn create_project_session(
    State(state): State<ServerState>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
    Json(request): Json<ProjectSessionRequest>,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate_host(&headers, &state)?;
    if !request.launch.is_empty() && !matches!(principal, AuthenticatedPrincipal::Owner) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let store = store(&state);
    let directory = request.directory.clone();
    let project = tokio::task::spawn_blocking(move || -> Result<Project, StatusCode> {
        let project = store
            .list()
            .map_err(internal_error)?
            .into_iter()
            .find(|project| project.id == id)
            .ok_or(StatusCode::NOT_FOUND)?;
        project
            .directories
            .iter()
            .find(|member| **member == Path::new(&directory))
            .ok_or(StatusCode::BAD_REQUEST)?;
        Ok(project)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    let session_id = open_project_session(&state, &project, &request).await?;
    Ok(created_session_response(session_id).into_response())
}

async fn open_project_session(
    state: &ServerState,
    project: &Project,
    request: &ProjectSessionRequest,
) -> Result<SessionId, SessionHttpError> {
    use crate::server::rpc_request_store::SessionRequestReservation;
    let request_id = request.request_id.as_deref();
    if let Some(request_id) = request_id
        && (request_id.trim().is_empty()
            || request_id.len() > crate::protocol::MAX_RPC_REQUEST_ID_BYTES)
    {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let directory = tokio::task::spawn_blocking({
        let directory = request.directory.clone();
        move || {
            crate::runtime::projects::canonical_project_directory(&directory)
                .map_err(|_| StatusCode::BAD_REQUEST)
        }
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    // The named directory must be one the Project still lists: a Project
    // edited between the read and here opens with the newer set, and the
    // requested directory may have left it.
    if !project.directories.contains(&directory) {
        return Err(StatusCode::CONFLICT.into());
    }
    let reserved = if let Some(request_id) = request_id {
        let fingerprint = project_session_fingerprint(project, &directory)?;
        let database = state
            .sessions
            .runtime_store()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let request_id = request_id.to_owned();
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
    let result = state
        .sessions
        .create_project_session(session_id, project, &directory)
        .await;
    match result {
        Ok(session) => Ok(session.session_id()),
        Err(error) => {
            // A concurrent retry with the same requestId may have created the
            // reserved ID before this attempt registered its worker.
            if reserved.is_some() {
                return Ok(session_id);
            }
            eprintln!("vanora: remote project operation: {error:#}");
            Err(SessionHttpError::OpenFailed(Some(format!("{error:#}"))))
        }
    }
}

fn project_session_fingerprint(
    project: &Project,
    directory: &Path,
) -> Result<[u8; 32], StatusCode> {
    use sha2::{Digest, Sha256};
    let value = serde_json::json!({
        "projectId": project.id,
        "directory": directory.to_string_lossy(),
    });
    let encoded = serde_json::to_vec(&value).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Sha256::digest(encoded).into())
}

fn apply_edit(
    existing: Option<&Project>,
    edit: &ProjectEdit,
    projects: &mut Vec<Project>,
) -> Result<Project, StatusCode> {
    if let Some(existing) = existing {
        // Reuse the stored values so a directory rename does not need to
        // resend secret values a masked read could not return.
        let mut project = existing.clone();
        if let Some(name) = &edit.name {
            project.name = name.trim().to_owned();
        }
        if let Some(directories) = &edit.directories {
            project.directories = directories
                .iter()
                .map(|raw| {
                    crate::runtime::projects::canonical_project_directory(raw)
                        .map_err(|_| StatusCode::BAD_REQUEST)
                })
                .collect::<Result<Vec<_>, _>>()?;
            project.directories.sort();
            project.directories.dedup();
        }
        if let Some(variables) = &edit.variables {
            project.variables = variables
                .iter()
                .map(|variable| {
                    let value = if variable.value == MASKED_VALUE {
                        // A masked round-trip keeps the stored value.
                        existing
                            .variables
                            .iter()
                            .find(|stored| stored.name == variable.name)
                            .map(|stored| stored.value.clone())
                            .ok_or::<StatusCode>(StatusCode::UNPROCESSABLE_ENTITY)?
                    } else {
                        variable.value.clone()
                    };
                    Ok::<_, StatusCode>(ProjectVariableModel {
                        name: variable.name.clone(),
                        value,
                        vault: variable.vault,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
        }
        project
            .validate()
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        let slot = projects
            .iter_mut()
            .find(|project| project.id == existing.id)
            .ok_or(StatusCode::NOT_FOUND)?;
        *slot = project.clone();
        return Ok(project);
    }
    let name = edit
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or(StatusCode::BAD_REQUEST)?;
    let directories = edit
        .directories
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|raw| {
            crate::runtime::projects::canonical_project_directory(raw)
                .map_err(|_| StatusCode::BAD_REQUEST)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut variables = Vec::new();
    for variable in edit.variables.iter().flatten() {
        variables.push(ProjectVariableModel {
            name: variable.name.clone(),
            value: variable.value.clone(),
            vault: variable.vault,
        });
    }
    let mut project = Project {
        id: crate::runtime::new_project_id(),
        name: name.to_owned(),
        directories,
        variables,
    };
    project
        .validate()
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    project.directories.sort();
    project.directories.dedup();
    projects.push(project.clone());
    Ok(project)
}

fn authorize_owner(state: &ServerState, headers: &HeaderMap) -> Result<(), StatusCode> {
    let principal = authenticate_host(headers, state)?;
    if !matches!(principal, AuthenticatedPrincipal::Owner) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

fn internal_error(error: anyhow::Error) -> StatusCode {
    eprintln!("vanora: projects: {error:#}");
    StatusCode::INTERNAL_SERVER_ERROR
}
