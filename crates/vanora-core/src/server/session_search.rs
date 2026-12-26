//! Host-authorized search and preview of saved session history.

use std::path::PathBuf;

use crate::protocol::{
    PROTOCOL_VERSION,
    session_search::{
        SessionSearchReadResponse, SessionSearchRequest, SessionSearchResponse,
        SessionSearchResponseHit,
    },
};
use crate::runtime::{
    DEFAULT_SESSION_SEARCH_LIMIT, EntryId, SessionId, list_session_history_filtered,
    read_history_search_snapshot, search_session_history_filtered, validate_session_search_limit,
    validate_session_search_query,
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use crate::server::access::{AuthenticatedPrincipal, authenticate_host};
use crate::server::{
    ServerState, SessionAccessError, SessionHttpError, authenticate, authorize_http_session_id,
    http::{
        authorized_task_session, ensure_active_saved_session, ensure_session_exists,
        recheck_session_grant,
    },
    read_saved_http_session, saved_session_access_error,
};

struct SearchScope {
    principal: AuthenticatedPrincipal,
    session_id: SessionId,
    workspace: PathBuf,
}

pub(crate) async fn search(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<SessionSearchRequest>,
) -> Result<Response, SessionHttpError> {
    let scope = search_scope(&state, &headers, &raw_session_id).await?;
    let limit = request.limit.unwrap_or(DEFAULT_SESSION_SEARCH_LIMIT);
    let listing = request.query.trim().is_empty();
    if listing {
        validate_session_search_limit(limit).map_err(|_| StatusCode::BAD_REQUEST)?;
    } else {
        validate_session_search_query(&request.query, limit)
            .map_err(|_| StatusCode::BAD_REQUEST)?;
    }
    let sessions = state.sessions.clone();
    let workspace = scope.workspace.clone();
    let hidden = state
        .host_tasks
        .hidden_session_ids(&scope.principal)
        .await?;
    let mut hits = tokio::task::spawn_blocking(move || {
        let store = sessions.session_archives()?;
        let archived = store.archived_sessions()?;
        let include =
            |id: SessionId| !archived.contains_key(&id) && !hidden.contains(&id.to_string());
        let mut hits = if listing {
            list_session_history_filtered(&sessions.store, &workspace, limit, include)?
        } else {
            search_session_history_filtered(
                &sessions.store,
                &workspace,
                &request.query,
                limit,
                include,
            )?
        };
        // A match can be archived or deleted while an earlier session is being scanned.
        let archived = store.archived_sessions()?;
        hits.retain(|hit| {
            !archived.contains_key(&hit.session_id)
                && sessions.store.session_summary(hit.session_id).is_ok()
        });
        Ok::<_, anyhow::Error>(hits)
    })
    .await
    .map_err(|error| saved_session_access_error(SessionAccessError::Failed(error.into())))?
    .map_err(|error| saved_session_access_error(SessionAccessError::Failed(error)))?;
    recheck_search_scope(&state, &scope)?;
    let hidden = state
        .host_tasks
        .hidden_session_ids(&scope.principal)
        .await?;
    hits.retain(|hit| !hidden.contains(&hit.session_id.to_string()));
    let hits = hits
        .into_iter()
        .map(|mut hit| SessionSearchResponseHit {
            session_preview: hit.session_preview.take(),
            hit,
        })
        .collect();
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(SessionSearchResponse {
            protocol_version: PROTOCOL_VERSION,
            hits,
        }),
    )
        .into_response())
}

pub(crate) async fn read(
    State(state): State<ServerState>,
    Path((raw_session_id, match_session_id, anchor)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    let scope = search_scope(&state, &headers, &raw_session_id).await?;
    let match_session_id = authorize_http_session_id(&scope.principal, &match_session_id)?;
    let anchor = anchor
        .parse::<EntryId>()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let workspace = scope.workspace.clone();
    let context = read_saved_http_session(
        &state,
        &scope.principal,
        match_session_id,
        move |snapshot| {
            read_history_search_snapshot(&snapshot, &workspace, anchor)
                .map_err(|_| SessionHttpError::EntryNotFound)
        },
    )
    .await?;
    ensure_session_exists(&state.sessions, match_session_id)?;
    recheck_search_scope(&state, &scope)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(SessionSearchReadResponse {
            protocol_version: PROTOCOL_VERSION,
            context,
        }),
    )
        .into_response())
}

async fn search_scope(
    state: &ServerState,
    headers: &HeaderMap,
    raw_session_id: &str,
) -> Result<SearchScope, SessionHttpError> {
    let principal = authenticate(headers, state)?;
    if matches!(principal, AuthenticatedPrincipal::Grant { .. }) {
        return Err(StatusCode::UNAUTHORIZED.into());
    }
    let session_id = authorize_http_session_id(&principal, raw_session_id)?;
    authorized_task_session(state, &principal, session_id).await?;
    ensure_active_saved_session(&state.sessions, session_id)?;
    let workspace = if let Some(session) = state.sessions.supervisor.get(session_id) {
        session.session_reader.working_directory().to_path_buf()
    } else {
        read_saved_http_session(state, &principal, session_id, |snapshot| {
            snapshot
                .cwd()
                .map(std::path::Path::to_path_buf)
                .ok_or_else(|| StatusCode::NOT_FOUND.into())
        })
        .await?
    };
    Ok(SearchScope {
        principal,
        session_id,
        workspace,
    })
}

fn recheck_search_scope(state: &ServerState, scope: &SearchScope) -> Result<(), SessionHttpError> {
    recheck_session_grant(&scope.principal, scope.session_id, &state.grants)?;
    ensure_active_saved_session(&state.sessions, scope.session_id)?;
    ensure_session_exists(&state.sessions, scope.session_id)?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostSearchQuery {
    q: String,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

/// Host-authorized cross-session search within one workspace.
pub(crate) async fn search_host(
    State(state): State<ServerState>,
    Query(query): Query<HostSearchQuery>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate_host(&headers, &state)?;
    let limit = query.limit.unwrap_or(DEFAULT_SESSION_SEARCH_LIMIT);
    let listing = query.q.trim().is_empty();
    if listing {
        validate_session_search_limit(limit).map_err(|_| StatusCode::BAD_REQUEST)?;
    } else {
        validate_session_search_query(&query.q, limit).map_err(|_| StatusCode::BAD_REQUEST)?;
    }
    let workspace = if let Some(raw) = query.workspace.as_deref() {
        crate::runtime::workspace_trust::resolve_workspace(std::path::Path::new(raw))
            .map_err(|_| StatusCode::BAD_REQUEST)?
    } else {
        state.sessions.default_workspace().to_path_buf()
    };
    let hidden = state.host_tasks.hidden_session_ids(&principal).await?;
    let sessions = state.sessions.clone();
    let search_query = query.q;
    let hits = tokio::task::spawn_blocking(move || {
        let archived = sessions
            .session_archives()
            .map(|store| store.archived_sessions())
            .and_then(|result| result)
            .unwrap_or_default();
        let include =
            |id: SessionId| !archived.contains_key(&id) && !hidden.contains(&id.to_string());
        let mut hits = if listing {
            list_session_history_filtered(&sessions.store, &workspace, limit, include)?
        } else {
            search_session_history_filtered(
                &sessions.store,
                &workspace,
                &search_query,
                limit,
                include,
            )?
        };
        let archived = sessions
            .session_archives()
            .map(|store| store.archived_sessions())
            .and_then(|result| result)
            .unwrap_or_default();
        hits.retain(|hit| {
            !archived.contains_key(&hit.session_id)
                && sessions.store.session_summary(hit.session_id).is_ok()
        });
        Ok::<_, anyhow::Error>(hits)
    })
    .await
    .map_err(|error| saved_session_access_error(SessionAccessError::Failed(error.into())))?
    .map_err(|error| saved_session_access_error(SessionAccessError::Failed(error)))?;
    let hits = hits
        .into_iter()
        .map(|mut hit| SessionSearchResponseHit {
            session_preview: hit.session_preview.take(),
            hit,
        })
        .collect();
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(SessionSearchResponse {
            protocol_version: PROTOCOL_VERSION,
            hits,
        }),
    )
        .into_response())
}
