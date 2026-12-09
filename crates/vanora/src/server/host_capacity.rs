//! Host-authorized capacity sampling.

use std::path::PathBuf;

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use vanora_protocol::host_capacity::HostCapacity;

use crate::server::{ServerState, access::authenticate_host};

#[derive(Deserialize)]
pub(crate) struct CapacityQuery {
    workspace: Option<PathBuf>,
}

pub(crate) async fn capacity(
    State(state): State<ServerState>,
    Query(query): Query<CapacityQuery>,
    headers: HeaderMap,
) -> Result<Json<HostCapacity>, StatusCode> {
    let principal = authenticate_host(&headers, &state)?;
    let workspace = query
        .workspace
        .unwrap_or_else(|| state.sessions.default_workspace().to_path_buf());
    if !workspace.is_absolute() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut capacity = crate::runtime::host_capacity::sample(&workspace).await;
    let (tasks, recent) = state
        .host_tasks
        .capacity(
            workspace.to_string_lossy().into_owned(),
            crate::server::host_tasks::submitter(&principal),
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    capacity.tasks = Some(tasks);
    capacity.recent_tasks = recent;
    Ok(Json(capacity))
}
