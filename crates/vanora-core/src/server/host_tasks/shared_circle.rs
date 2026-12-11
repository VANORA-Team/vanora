//! Owner-authorized publication and account-scoped access to shared workspaces.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::{get, post, put},
};
use uuid::Uuid;

use crate::protocol::shared_circle::{SharedCircleCredentialRequest, SharedCirclePublication};
use crate::server::access::{authorize, bearer};

use super::{ServerState, TaskError};

pub(super) fn routes(router: Router<ServerState>) -> Router<ServerState> {
    router
        .route("/v2/shared-circles/{circle}/publication", put(publish))
        .route("/v2/shared-circles/{circle}/credentials", post(credential))
        .route("/v2/shared-circles/{circle}/workspaces", get(workspaces))
}

async fn publish(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(circle): Path<Uuid>,
    Json(request): Json<SharedCirclePublication>,
) -> Result<StatusCode, TaskError> {
    authorize(&headers, &state.owner_token)?;
    if request.revision == 0
        || request.member_account_ids.len() > 256
        || request.workspaces.len() > 64
    {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let control_dir = state.host_tasks.control_dir.clone();
    let updated = state
        .host_tasks
        .db(move |store| store.publish_circle(circle, request, &control_dir))
        .await??;
    if updated {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::CONFLICT.into())
    }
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
