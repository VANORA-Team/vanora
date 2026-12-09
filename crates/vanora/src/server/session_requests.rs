//! Retryable owner requests to create or fork a session.

use crate::protocol::MAX_RPC_REQUEST_ID_BYTES;
use crate::runtime::{EntryId, SessionError, SessionForkPosition, SessionId};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::server::{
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
    let principal = crate::server::access::authenticate_host(&headers, &state)?;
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

    if let SessionOperation::Fork {
        source_session_id, ..
    } = operation
        && source_session_id == id
    {
        return Err(StatusCode::CONFLICT.into());
    }

    // A destination is assigned before opening the session. Acquire
    // workspace_gate before attach_gate(id) to match attach_session and
    // set_workspace_trust and avoid AB-BA deadlocks across concurrent retries.
    let workspace_guard = sessions.lock_workspace_gate().await;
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
            crate::server::SessionAccessError::NotFound(id),
        ));
    }

    let response = match operation {
        SessionOperation::Create => {
            if !already_created {
                sessions
                    .create_session_at_locked(&workspace_guard, id, None)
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
                    .fork_session_with_target_locked(
                        &workspace_guard,
                        source_session_id,
                        entry_id,
                        position,
                        Some(id),
                        Some(&state.grants),
                        matches!(
                            principal,
                            crate::server::access::AuthenticatedPrincipal::Paired(_)
                        ),
                    )
                    .await
                    .map_err(|error| fork_session_http_error(source_session_id, error))?;
                (text, images)
            };
            forked_session_response(source_session_id, id, text, images)
        }
    };
    Ok(response.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{SessionMetadata, SessionStore, ThinkingSelection};
    use axum::http::header;
    use std::time::Duration;
    use tokio::time::timeout;

    fn owner_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    #[tokio::test]
    async fn request_session_enforces_workspace_gate_before_attach_gate_order() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let store = SessionStore::project(workspace);
        let sessions = crate::server::SessionManager::new(
            store,
            crate::server::sessions::test_config::test_config(
                workspace,
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
        );
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &workspace.join("grants.sqlite"),
        )
        .unwrap();

        // Pre-reserve the session ID for this request_id so we know which
        // attach_gate request_session will target.
        let operation = SessionOperation::Create;
        let fingerprint: [u8; 32] = Sha256::digest(serde_json::to_vec(&operation).unwrap()).into();
        let SessionRequestReservation::Reserved(reserved_id) = sessions
            .runtime_store()
            .unwrap()
            .reserve_session_request("lock-order-create", fingerprint)
            .unwrap()
        else {
            panic!("expected reservation");
        };

        // Hold workspace_gate first (just as attach_session and
        // set_workspace_trust do), then start request_session concurrently.
        let workspace_guard = sessions.lock_workspace_gate().await;
        let request_state = state.clone();
        let headers = owner_headers(&state.owner_token);
        let request_task = tokio::spawn(async move {
            request_session(
                State(request_state),
                headers,
                Json(SessionRequest {
                    request_id: "lock-order-create".to_owned(),
                    operation: SessionOperation::Create,
                }),
            )
            .await
        });

        // Give request_session time to pass reservation and reach its first gate.
        // Under the buggy attach_gate -> workspace_gate order, request_task
        // would already hold attach_gate(reserved_id) and block on workspace_gate,
        // causing the lock below to AB-BA deadlock.
        tokio::time::sleep(Duration::from_millis(25)).await;
        let attach_gate = sessions.supervisor.attach_gate(reserved_id);
        let attach_guard = timeout(Duration::from_secs(2), attach_gate.lock())
            .await
            .expect("attach_gate must not be held ahead of workspace_gate");
        drop(attach_guard);
        drop(workspace_guard);

        let response = timeout(Duration::from_secs(5), request_task)
            .await
            .expect("request_session did not deadlock")
            .expect("join request_session")
            .unwrap_or_else(|error| {
                panic!(
                    "request_session failed with status {}",
                    error.into_response().status()
                )
            });
        assert_eq!(response.status(), StatusCode::OK);
        assert!(sessions.supervisor.get(reserved_id).is_some());
        sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_attach_and_session_request_retries_do_not_deadlock() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let store = SessionStore::project(workspace);
        let source_id = store
            .create(SessionMetadata::new(serde_json::json!({
                "provider": "openai",
                "model": "gpt-4o-mini",
            })))
            .unwrap()
            .id;
        store
            .append(
                source_id,
                "message",
                serde_json::json!({"type": "user", "payload": "seed message"}),
            )
            .unwrap();
        let sessions = crate::server::SessionManager::new(
            store,
            crate::server::sessions::test_config::test_config(
                workspace,
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
        );
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &workspace.join("grants.sqlite"),
        )
        .unwrap();
        let headers = owner_headers(&state.owner_token);

        timeout(Duration::from_secs(10), async {
            let mut handles = Vec::new();
            for round in 0..8 {
                let create_id = format!("concurrent-create-{round}");
                let fork_id = format!("concurrent-fork-{round}");
                for _ in 0..3 {
                    let s = state.clone();
                    let h = headers.clone();
                    let req = create_id.clone();
                    handles.push(tokio::spawn(async move {
                        let resp = request_session(
                            State(s),
                            h,
                            Json(SessionRequest {
                                request_id: req,
                                operation: SessionOperation::Create,
                            }),
                        )
                        .await
                        .unwrap_or_else(|error| {
                            panic!(
                                "create request failed with status {}",
                                error.into_response().status()
                            )
                        });
                        assert_eq!(resp.status(), StatusCode::OK);
                    }));
                }
                for _ in 0..2 {
                    let s = state.clone();
                    let h = headers.clone();
                    let req = fork_id.clone();
                    handles.push(tokio::spawn(async move {
                        let resp = request_session(
                            State(s),
                            h,
                            Json(SessionRequest {
                                request_id: req,
                                operation: SessionOperation::Fork {
                                    source_session_id: source_id,
                                    entry_id: None,
                                    position: None,
                                },
                            }),
                        )
                        .await
                        .unwrap_or_else(|error| {
                            panic!(
                                "fork request failed with status {}",
                                error.into_response().status()
                            )
                        });
                        assert_eq!(resp.status(), StatusCode::OK);
                    }));
                }
                let mgr = sessions.clone();
                handles.push(tokio::spawn(async move {
                    mgr.attach_session(source_id)
                        .await
                        .expect("concurrent attach succeeds");
                }));
            }
            for handle in handles {
                handle.await.expect("task joined without panic");
            }
        })
        .await
        .expect("concurrent attach + session_request retries completed without deadlock");
        sessions.shutdown_workers().await.unwrap();
    }
}
