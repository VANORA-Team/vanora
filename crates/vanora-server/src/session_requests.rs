//! Retryable owner requests to create or fork a session.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use vanora_core::{EntryId, SessionError, SessionForkPosition, SessionId};
use vanora_protocol::MAX_RPC_REQUEST_ID_BYTES;

use crate::{
    ServerState, SessionHttpError, created_session_response, fork_session_http_error,
    forked_session_response, http::authorized_task_session,
    rpc_request_store::SessionRequestReservation, select_fork_target, session_http_error_response,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionRequest {
    request_id: String,
    #[serde(flatten)]
    operation: SessionOperation,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum SessionOperation {
    Create,
    Fork {
        source_session_id: SessionId,
        entry_id: Option<EntryId>,
        position: Option<SessionForkPosition>,
    },
}

impl SessionOperation {
    fn with_fork_default(self) -> Self {
        match self {
            Self::Fork {
                source_session_id,
                entry_id,
                position: None,
            } => Self::Fork {
                source_session_id,
                entry_id,
                position: Some(if entry_id.is_some() {
                    SessionForkPosition::Before
                } else {
                    SessionForkPosition::At
                }),
            },
            operation => operation,
        }
    }
}

pub(super) async fn request_session(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<SessionRequest>,
) -> Result<Response, SessionHttpError> {
    let principal = crate::access::authenticate_host(&headers, &state)?;
    if request.request_id.trim().is_empty() || request.request_id.len() > MAX_RPC_REQUEST_ID_BYTES {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let operation = request.operation.with_fork_default();
    if let SessionOperation::Fork {
        source_session_id, ..
    } = operation
        && authorized_task_session(&state, &principal, source_session_id)
            .await?
            .is_some()
    {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let fingerprint: [u8; 32] = Sha256::digest(
        serde_json::to_vec(&operation).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    )
    .into();
    let sessions = &state.sessions;
    let database = sessions
        .runtime_store()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    // The reservation is committed with a full fsync, so it is written on a
    // blocking thread instead of an async worker.
    let request_id = request.request_id.clone();
    let reservation = tokio::task::spawn_blocking(move || {
        database.reserve_session_request(&request_id, fingerprint)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let id = match reservation {
        SessionRequestReservation::Reserved(id) => id,
        SessionRequestReservation::Conflict => {
            return Ok(session_http_error_response(
                StatusCode::CONFLICT,
                "request_id_conflict",
                "requestId was already used for a different session operation",
                false,
            ));
        }
    };

    // A destination is assigned before opening the session. Retries share its
    // attachment gate and reuse either the live draft or its saved history.
    let gate = sessions.supervisor.attach_gate(id);
    let _guard = gate.lock().await;
    let already_created = if sessions.supervisor.get(id).is_some() {
        true
    } else if sessions
        .store
        .session_path(id)
        .try_exists()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        match sessions.store.session_summary(id) {
            Ok(_) => true,
            Err(SessionError::SessionNotFound(_)) => false,
            Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR.into()),
        }
    } else {
        false
    };

    if !already_created
        && sessions
            .runtime_store()
            .and_then(|store| store.session_retired(id))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        return Err(SessionHttpError::Access(
            crate::SessionAccessError::NotFound(id),
        ));
    }

    let response = match operation {
        SessionOperation::Create => {
            if !already_created {
                sessions
                    .create_session_at(id, None)
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            }
            created_session_response(id)
        }
        SessionOperation::Fork {
            source_session_id,
            entry_id,
            position,
        } => {
            if source_session_id == id {
                return Err(StatusCode::CONFLICT.into());
            }
            let (text, images) = if already_created {
                // A selected prompt is an immutable source entry. Replay the
                // prefill even if the source later advances or is archived.
                if position == Some(SessionForkPosition::Before) {
                    let source = sessions
                        .store
                        .load_shared(source_session_id)
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    let selection = select_fork_target(&source, entry_id, position)
                        .map_err(|error| fork_session_http_error(source_session_id, error))?;
                    (selection.selected_text, selection.selected_images)
                } else {
                    (None, Vec::new())
                }
            } else {
                let (_, text, images) = sessions
                    .fork_session_with_target(source_session_id, entry_id, position, Some(id))
                    .await
                    .map_err(|error| fork_session_http_error(source_session_id, error))?;
                (text, images)
            };
            forked_session_response(source_session_id, id, text, images)
        }
    };
    Ok(response.into_response())
}
