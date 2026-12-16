use std::num::NonZeroUsize;

use crate::protocol::{
    DEFAULT_SESSION_HISTORY_PAGE_ENTRIES, MAX_SESSION_HISTORY_PAGE_ENTRIES, PROTOCOL_VERSION,
    SessionHistoryPageResponse,
};
use crate::runtime::{EntryId, SessionError, session_history_page};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use super::{
    ServerState, SessionAccessError, SessionHttpError, authenticate, authorize_http_session_id,
    read_http_session_snapshot, read_saved_http_session, saved_session_access_error,
};

pub(super) use crate::protocol::TARGET_SESSION_HISTORY_PAGE_BYTES as TARGET_PAGE_BYTES;

/// Keep the authorized recent branch visible without starting a worker or
/// sending inactive branches to the client. The leaf guards the subsequent PUT.
pub(super) async fn model_recovery(
    state: &ServerState,
    principal: &super::access::AuthenticatedPrincipal,
    id: crate::runtime::SessionId,
    limit: NonZeroUsize,
    model: &crate::runtime::UnavailableModel,
) -> Result<Response, SessionHttpError> {
    let recovery = read_saved_http_session(state, principal, id, move |snapshot| {
        let branch = snapshot
            .active_branch()
            .map_err(|error| saved_session_access_error(error.into()))?;
        let page = crate::runtime::project_history_page(&branch, limit, TARGET_PAGE_BYTES)
            .map_err(|error| saved_session_access_error(SessionAccessError::Failed(error)))?;
        Ok((snapshot.active_leaf, page))
    })
    .await?;
    let code = "session_model_unavailable";
    Ok((
        StatusCode::CONFLICT,
        [(header::CACHE_CONTROL, "no-store"), (axum::http::HeaderName::from_static(super::http::SESSION_ERROR_CODE_HEADER), code)],
        Json(serde_json::json!({
            "protocolVersion": PROTOCOL_VERSION,
            "error": {"code": code, "message": "Choose another model to resume this session", "retryable": false},
            "recovery": {
                "sessionId": id, "leaf": recovery.0, "entries": recovery.1.entries,
                "model": {"provider": model.provider, "id": model.model_id},
            }
        })),
    ).into_response())
}

#[derive(Deserialize)]
pub(super) struct RecentHistoryQuery {
    limit: Option<usize>,
}

#[derive(Deserialize)]
pub(super) struct OlderHistoryQuery {
    before: String,
    limit: Option<usize>,
}

pub(super) async fn get_recent_snapshot(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    Query(query): Query<RecentHistoryQuery>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    read_http_session_snapshot(
        state,
        raw_session_id,
        headers,
        Some(page_limit(query.limit)?),
    )
    .await
}

pub(super) async fn get_older_page(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    Query(query): Query<OlderHistoryQuery>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate(&headers, &state)?;
    let session_id = authorize_http_session_id(&principal, &raw_session_id)?;
    let before = query
        .before
        .parse::<EntryId>()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let limit = page_limit(query.limit)?;
    let page = read_saved_http_session(&state, &principal, session_id, move |snapshot| {
        session_history_page(&snapshot, before, limit, TARGET_PAGE_BYTES).map_err(|error| {
            if matches!(
                error.downcast_ref::<SessionError>(),
                Some(SessionError::EntryNotFound(_))
            ) {
                SessionHttpError::EntryNotFound
            } else {
                saved_session_access_error(SessionAccessError::Failed(error))
            }
        })
    })
    .await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(SessionHistoryPageResponse {
            protocol_version: PROTOCOL_VERSION,
            session_id: session_id.to_string(),
            before: before.to_string(),
            entries: page.entries,
            older_before: page.older_before.map(|id| id.to_string()),
        }),
    )
        .into_response())
}

fn page_limit(limit: Option<usize>) -> Result<NonZeroUsize, StatusCode> {
    NonZeroUsize::new(limit.unwrap_or(DEFAULT_SESSION_HISTORY_PAGE_ENTRIES))
        .filter(|limit| limit.get() <= MAX_SESSION_HISTORY_PAGE_ENTRIES)
        .ok_or(StatusCode::BAD_REQUEST)
}
