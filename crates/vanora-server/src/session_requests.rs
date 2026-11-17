//! Retryable owner requests to create or fork a session.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use vanora_core::{AgentSession, EntryId, SessionError, SessionForkPosition, SessionId};
use vanora_protocol::MAX_RPC_REQUEST_ID_BYTES;

use crate::{
    ServerState, SessionHttpError, authorize, created_session_response, fork_session_http_error,
    forked_session_response, rpc_request_store::SessionRequestReservation, select_fork_target,
    session_http_error_response,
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
    authorize(&headers, &state.owner_token)?;
    if request.request_id.trim().is_empty() || request.request_id.len() > MAX_RPC_REQUEST_ID_BYTES {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let operation = request.operation.with_fork_default();
    let fingerprint = Sha256::digest(
        serde_json::to_vec(&operation).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    )
    .into();
    let sessions = &state.sessions;
    let database = sessions
        .runtime_store()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let id = match database
        .reserve_session_request(&request.request_id, fingerprint)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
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

    // A destination is assigned before creating its session file. Retries
    // share its attachment gate and use the persisted file if it already exists.
    let gate = sessions.supervisor.attach_gate(id);
    let _guard = gate.lock().await;
    let already_created = match sessions.store.load(id) {
        Ok(_) => true,
        Err(SessionError::SessionNotFound(_)) => false,
        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR.into()),
    };

    let response = match operation {
        SessionOperation::Create => {
            if !already_created {
                let agent = AgentSession::create_with_id(
                    sessions.config.as_ref().clone(),
                    sessions.store.clone(),
                    id,
                )
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                sessions
                    .supervisor
                    .register(agent)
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
                        .load(source_session_id)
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
