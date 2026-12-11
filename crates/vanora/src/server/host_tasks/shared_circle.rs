//! Owner-authorized publication and account-scoped access to shared workspaces.

pub(super) mod relay;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::{get, post, put},
};
use uuid::Uuid;

use crate::protocol::shared_circle::{
    SharedCircleCredentialRequest, SharedCirclePublication, SharedCircleTaskRequest,
};
use crate::server::access::{authorize, bearer};

use super::store::shared_circle::PublicationChange;
use super::{ServerState, TaskError};

pub(super) fn routes(router: Router<ServerState>) -> Router<ServerState> {
    scoped_routes(relay::owner_routes(router))
        .route("/v2/shared-circles/{circle}/publication", put(publish))
        .route("/v2/shared-circles/{circle}/credentials", post(credential))
}

fn scoped_routes(router: Router<ServerState>) -> Router<ServerState> {
    router
        .route("/v2/shared-circles/{circle}/workspaces", get(workspaces))
        .route("/v2/shared-circles/{circle}/tasks", get(tasks))
        .route(
            "/v2/shared-circles/{circle}/tasks/{task}",
            get(show).delete(cancel),
        )
        .route(
            "/v2/shared-circles/{circle}/workspaces/{workspace}/tasks/{task}",
            put(submit),
        )
}

async fn publish(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(circle): Path<Uuid>,
    Json(request): Json<SharedCirclePublication>,
) -> Result<StatusCode, TaskError> {
    authorize(&headers, &state.owner_token)?;
    apply_publication(state, circle, request, false).await
}

async fn apply_publication(
    state: ServerState,
    circle: Uuid,
    request: SharedCirclePublication,
    follow_relay_workspaces: bool,
) -> Result<StatusCode, TaskError> {
    if request.revision == 0
        || request.member_account_ids.len() > 256
        || request.workspaces.len() > 64
    {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    // Signal affected workers even if the connection closes while the database
    // commits the revocation.
    tokio::spawn(async move {
        let control_dir = state.host_tasks.control_dir.clone();
        let updated = state
            .host_tasks
            .db(move |store| {
                store.publish_circle(circle, request, follow_relay_workspaces, &control_dir)
            })
            .await??;
        match updated {
            PublicationChange::Applied(revoked) => {
                for record in revoked {
                    state.host_tasks.stop_circle_task(&state.sessions, &record);
                }
                Ok(StatusCode::NO_CONTENT)
            }
            PublicationChange::Conflict => Err(StatusCode::CONFLICT.into()),
        }
    })
    .await
    .map_err(anyhow::Error::from)?
}

async fn credential(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(circle): Path<Uuid>,
    Json(request): Json<SharedCircleCredentialRequest>,
) -> Result<impl IntoResponse, TaskError> {
    authorize(&headers, &state.owner_token)?;
    let credential = state
        .host_tasks
        .db(move |store| store.circle_credential(circle, request.account_id))
        .await?
        .ok_or(StatusCode::FORBIDDEN)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(credential)))
}

async fn workspaces(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(circle): Path<Uuid>,
) -> Result<impl IntoResponse, TaskError> {
    let token = bearer(&headers)?.to_owned();
    let workspaces = state
        .host_tasks
        .db(move |store| store.circle_workspaces(circle, &token))
        .await?
        .ok_or(StatusCode::UNAUTHORIZED)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(workspaces)))
}

async fn tasks(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(circle): Path<Uuid>,
) -> Result<impl IntoResponse, TaskError> {
    let token = bearer(&headers)?.to_owned();
    let tasks = state
        .host_tasks
        .db(move |store| store.circle_tasks(circle, &token))
        .await?
        .ok_or(StatusCode::UNAUTHORIZED)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(tasks)))
}

async fn show(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path((circle, task)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse, TaskError> {
    let token = bearer(&headers)?.to_owned();
    let observation = state
        .host_tasks
        .db(move |store| store.circle_task(circle, &token, task, false))
        .await??;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(observation.task),
    ))
}

async fn cancel(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path((circle, task)): Path<(Uuid, Uuid)>,
) -> Result<impl IntoResponse, TaskError> {
    let token = bearer(&headers)?.to_owned();
    tokio::spawn(async move {
        let observation = state
            .host_tasks
            .db(move |store| store.circle_task(circle, &token, task, true))
            .await??;
        if let Some(record) = observation.stopping {
            state.host_tasks.stop_circle_task(&state.sessions, &record);
        }
        Ok((
            [(header::CACHE_CONTROL, "no-store")],
            Json(observation.task),
        ))
    })
    .await
    .map_err(anyhow::Error::from)?
}

async fn submit(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path((circle, workspace, task)): Path<(Uuid, Uuid, Uuid)>,
    Json(request): Json<SharedCircleTaskRequest>,
) -> Result<impl IntoResponse, TaskError> {
    let token = bearer(&headers)?.to_owned();
    if request.prompt.trim().is_empty() || request.prompt.len() > 65_536 {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    tokio::spawn(async move {
        let admission = state
            .host_tasks
            .db(move |store| {
                store.reserve_circle_task(circle, workspace, &token, task, request.prompt)
            })
            .await??;
        if admission.inserted {
            tokio::spawn(async move {
                state.host_tasks.run(state.sessions, task.to_string()).await;
            });
        }
        Ok(([(header::CACHE_CONTROL, "no-store")], Json(admission.task)))
    })
    .await
    .map_err(anyhow::Error::from)?
}
