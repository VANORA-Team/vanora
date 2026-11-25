//! Host-authorized capacity sampling.

use std::path::PathBuf;

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use vanora_protocol::host_capacity::HostCapacity;

use crate::{ServerState, access::authenticate_host};

#[derive(Deserialize)]
pub(crate) struct CapacityQuery {
    workspace: Option<PathBuf>,
}

pub(crate) async fn capacity(
    State(state): State<ServerState>,
    Query(query): Query<CapacityQuery>,
    headers: HeaderMap,
) -> Result<Json<HostCapacity>, StatusCode> {
    authenticate_host(&headers, &state)?;
    let workspace = query
        .workspace
        .unwrap_or_else(|| state.sessions.default_workspace().to_path_buf());
    if !workspace.is_absolute() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let capacity = vanora_core::host_capacity::sample(&workspace).await;
    Ok(Json(capacity))
}
