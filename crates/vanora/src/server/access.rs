//! Bearer-token principals, grant checks, and grant HTTP routes.

use crate::runtime::{SessionError, SessionId};
use anyhow::Result;
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use vanora_protocol::{PROTOCOL_VERSION, RpcCommand, RpcInputRecord};

use crate::server::ServerState;
use crate::server::grants::{
    CreatedSessionGrant, InvalidGrantExpiry, InvalidParticipantName, SessionGrant, SessionGrantId,
    SessionGrantPermission, SessionGrantStore,
};
use crate::server::http::{ensure_session_exists, parse_session_id, session_http_error_response};

use std::str::FromStr;
use std::sync::Arc;

pub(crate) enum AuthenticatedPrincipal {
    Owner,
    Paired(String),
    Grant {
        grant: SessionGrant,
        bearer_token: String,
    },
}

pub(crate) async fn access_info(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let principal = match authenticate(&headers, &state)? {
        AuthenticatedPrincipal::Owner => json!({ "kind": "owner" }),
        AuthenticatedPrincipal::Paired(device_id) => {
            json!({ "kind": "paired", "deviceId": device_id })
        }
        AuthenticatedPrincipal::Grant { grant, .. } => {
            let mut value = json!({
                "kind": "grant",
                "grantId": grant.id.to_string(),
                "sessionId": grant.session_id.to_string(),
                "permission": grant.permission,
                "expiresAtMs": grant.expires_at_ms,
            });
            if let Some(name) = &grant.participant_name {
                value["participantName"] = json!(name);
            }
            value
        }
    };
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "principal": principal,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateSessionGrantRequest {
    permission: SessionGrantPermission,
    #[serde(default)]
    expires_in_ms: Option<u64>,
    #[serde(default)]
    confirm_personal_desktop_history: bool,
    #[serde(default)]
    participant_name: Option<String>,
}

pub(crate) async fn list_session_grants(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let session_id = parse_session_id(&raw_session_id)?;
    ensure_session_exists(&state.sessions, session_id)?;
    let grants = state
        .grants
        .list_active_grants_for_session(session_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessionId": session_id.to_string(),
        "grants": grants.iter().map(grant_metadata).collect::<Vec<_>>(),
    })))
}

pub(crate) async fn create_session_grant(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<CreateSessionGrantRequest>,
) -> Result<Response, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let session_id = parse_session_id(&raw_session_id)?;
    ensure_session_exists(&state.sessions, session_id)?;
    // Saved history and the grant's durable write both use blocking I/O.
    let grants = Arc::clone(&state.grants);
    let sessions = state.sessions.clone();
    let created = tokio::task::spawn_blocking(move || -> Result<_, StatusCode> {
        if !request.confirm_personal_desktop_history
            && has_personal_desktop_history(&sessions, session_id)?
        {
            return Ok(None);
        }
        grants
            .create_with_participant(
                session_id,
                request.permission,
                request.expires_in_ms,
                request.participant_name.as_deref(),
            )
            .map(Some)
            .map_err(|error| {
                if error.downcast_ref::<InvalidGrantExpiry>().is_some()
                    || error.downcast_ref::<InvalidParticipantName>().is_some()
                {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            })
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    let Some(CreatedSessionGrant {
        grant,
        bearer_token,
    }) = created
    else {
        return Ok(session_http_error_response(
            StatusCode::CONFLICT,
            "personal_desktop_history_confirmation_required",
            "Confirm sharing this session's personal desktop history before creating a grant",
            false,
        ));
    };
    if let Some(session) = state.sessions.supervisor.get(session_id) {
        session.redactor.register_secret(&bearer_token);
        if grant.permission.disables_personal_desktop() {
            session.computer_use.disable_for_shared_session();
        }
        if grant.permission.is_collaborator() {
            session.multi_user.set_has_collaborator_grants(true);
            session.participants.refresh();
        }
    }
    let mut response = grant_metadata(&grant);
    response["protocolVersion"] = json!(PROTOCOL_VERSION);
    response["bearerToken"] = json!(bearer_token);
    Ok(Json(response).into_response())
}

fn has_personal_desktop_history(
    sessions: &crate::server::SessionManager,
    session_id: SessionId,
) -> Result<bool, StatusCode> {
    let snapshot = match sessions.store.load_shared(session_id) {
        Ok(snapshot) => snapshot,
        // A newly opened worker can exist before any conversation is saved.
        Err(SessionError::SessionNotFound(_))
            if sessions
                .supervisor
                .get(session_id)
                .is_some_and(|session| session.session_reader.session_file().is_none()) =>
        {
            return Ok(false);
        }
        Err(SessionError::SessionNotFound(_)) => return Err(StatusCode::NOT_FOUND),
        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    };
    // A share grant can read saved history across branches.
    Ok(snapshot.entries.iter().any(|entry| {
        entry.kind == "message"
            && entry.data["type"] == "tool_result"
            && entry.data["payload"]["replay"]["toolName"] == "computer_use"
            && matches!(
                entry
                    .data
                    .pointer("/payload/replay/details/session/scope/kind")
                    .and_then(serde_json::Value::as_str),
                Some("target" | "display")
            )
    }))
}

pub(crate) async fn revoke_session_grant(
    State(state): State<ServerState>,
    Path(raw_grant_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let grant_id = SessionGrantId::from_str(&raw_grant_id).map_err(|_| StatusCode::NOT_FOUND)?;
    let grants = Arc::clone(&state.grants);
    let revoked_session = tokio::task::spawn_blocking(move || -> Result<_> {
        let Some(session_id) = grants.revoke_returning_session(grant_id)? else {
            return Ok(None);
        };
        let remaining = grants.has_active_collaborator_grants(session_id)?;
        Ok(Some((session_id, remaining)))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let Some((session_id, remaining_collaborators)) = revoked_session else {
        return Err(StatusCode::NOT_FOUND);
    };
    if let Some(session) = state.sessions.supervisor.get(session_id) {
        session
            .multi_user
            .set_has_collaborator_grants(remaining_collaborators);
        session.participants.refresh();
    }
    let _ = state.grant_revocations.send(grant_id);
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "grantId": grant_id.to_string(),
        "revoked": true,
    })))
}

fn grant_metadata(grant: &SessionGrant) -> serde_json::Value {
    let mut value = json!({
        "grantId": grant.id.to_string(),
        "sessionId": grant.session_id.to_string(),
        "permission": grant.permission,
        "createdAtMs": grant.created_at_ms,
        "revokedAtMs": grant.revoked_at_ms,
        "expiresAtMs": grant.expires_at_ms,
    });
    if let Some(name) = &grant.participant_name {
        value["participantName"] = json!(name);
    }
    value
}

pub(crate) fn bearer(headers: &HeaderMap) -> Result<&str, StatusCode> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)
}

pub(crate) fn authorize(headers: &HeaderMap, owner_token: &str) -> Result<(), StatusCode> {
    let provided = bearer(headers)?;
    if constant_time_equal(provided.as_bytes(), owner_token.as_bytes()) {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

pub(crate) fn authenticate(
    headers: &HeaderMap,
    state: &ServerState,
) -> Result<AuthenticatedPrincipal, StatusCode> {
    let provided = bearer(headers)?;
    if constant_time_equal(provided.as_bytes(), state.owner_token.as_bytes()) {
        return Ok(AuthenticatedPrincipal::Owner);
    }
    if state.lan_pairing.is_some()
        && provided.starts_with(crate::server::pairing::DEVICE_TOKEN_PREFIX)
    {
        return state
            .grants
            .lookup_lan_device(provided)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .map(AuthenticatedPrincipal::Paired)
            .ok_or(StatusCode::UNAUTHORIZED);
    }

    let grant = state
        .grants
        .lookup_token(provided)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::UNAUTHORIZED)?;
    Ok(AuthenticatedPrincipal::Grant {
        grant,
        bearer_token: provided.to_owned(),
    })
}

pub(crate) fn authorize_host_session(
    headers: &HeaderMap,
    state: &ServerState,
) -> Result<(), StatusCode> {
    authenticate_host(headers, state).map(|_| ())
}

pub(crate) fn authenticate_host(
    headers: &HeaderMap,
    state: &ServerState,
) -> Result<AuthenticatedPrincipal, StatusCode> {
    match authenticate(headers, state)? {
        principal @ (AuthenticatedPrincipal::Owner | AuthenticatedPrincipal::Paired(_)) => {
            Ok(principal)
        }
        AuthenticatedPrincipal::Grant { .. } => Err(StatusCode::UNAUTHORIZED),
    }
}

pub(crate) fn authorize_rpc_input(
    principal: &AuthenticatedPrincipal,
    record: &RpcInputRecord,
    attached_session: SessionId,
    grants: &SessionGrantStore,
) -> Result<RpcAccess> {
    if matches!(principal, AuthenticatedPrincipal::Owner) {
        return Ok(RpcAccess::Allowed);
    }
    if matches!(
        record,
        RpcInputRecord::Command(RpcCommand::ExportHtml { .. })
    ) {
        // ExportHtml writes directly to the Core host filesystem and is
        // strictly Owner-only. Still detect revoked credentials so the socket
        // is terminated cleanly when a paired device or grant was revoked.
        return match principal {
            AuthenticatedPrincipal::Owner => unreachable!(),
            AuthenticatedPrincipal::Paired(device_id) => {
                Ok(if grants.lan_device_active(device_id)? {
                    RpcAccess::Forbidden
                } else {
                    RpcAccess::Revoked
                })
            }
            AuthenticatedPrincipal::Grant { .. } => {
                if active_grant_for_connection(principal, attached_session, grants)?.is_some() {
                    Ok(RpcAccess::Forbidden)
                } else {
                    Ok(RpcAccess::Revoked)
                }
            }
        };
    }
    if let AuthenticatedPrincipal::Paired(device_id) = principal {
        return Ok(if grants.lan_device_active(device_id)? {
            RpcAccess::Allowed
        } else {
            RpcAccess::Revoked
        });
    }

    // Re-read the grant at every inbound RPC boundary. Work already accepted
    // by the session queue may finish, but a revocation prevents the next RPC.
    let Some(current_grant) = active_grant_for_connection(principal, attached_session, grants)?
    else {
        return Ok(RpcAccess::Revoked);
    };

    let RpcInputRecord::Command(command) = record else {
        return Ok(match current_grant.permission {
            SessionGrantPermission::View => RpcAccess::Forbidden,
            SessionGrantPermission::Message => match record {
                RpcInputRecord::InteractionResponse(message)
                    if matches!(
                        message.response,
                        vanora_protocol::InteractionResponse::Answer(_)
                            | vanora_protocol::InteractionResponse::Answers(_)
                    ) =>
                {
                    RpcAccess::Allowed
                }
                _ => RpcAccess::Forbidden,
            },
            SessionGrantPermission::Full => RpcAccess::Allowed,
        });
    };

    if matches!(
        command,
        RpcCommand::ExportHtml { .. }
            | RpcCommand::GetTeam { .. }
            | RpcCommand::JoinTeam { .. }
            | RpcCommand::LeaveTeam { .. }
            | RpcCommand::GetTeamSession { .. }
            | RpcCommand::SendTeamMessage { .. }
            | RpcCommand::NewSession { .. }
            | RpcCommand::Fork { .. }
            | RpcCommand::Clone { .. }
            | RpcCommand::SwitchSession { .. }
            | RpcCommand::SetPermissionPreset { .. }
            | RpcCommand::SetPermissions { .. }
            | RpcCommand::SetImageAutoResize {
                save_default: true,
                ..
            }
            | RpcCommand::SetScopedModels {
                save_default: true,
                ..
            }
    ) {
        return Ok(RpcAccess::Forbidden);
    }

    Ok(match current_grant.permission {
        SessionGrantPermission::Full => RpcAccess::Allowed,
        SessionGrantPermission::Message => match command {
            RpcCommand::GetState { .. }
            | RpcCommand::GetMessages { .. }
            | RpcCommand::GetForkMessages { .. }
            | RpcCommand::GetEntries { .. }
            | RpcCommand::GetTree { .. }
            | RpcCommand::GetLastAssistantText { .. }
            | RpcCommand::GetSessionStats { .. }
            | RpcCommand::GetCommands { .. }
            | RpcCommand::Prompt { .. }
            | RpcCommand::Steer { .. }
            | RpcCommand::FollowUp { .. } => RpcAccess::Allowed,
            RpcCommand::ReplyInteraction {
                response:
                    vanora_protocol::InteractionResponse::Answer(_)
                    | vanora_protocol::InteractionResponse::Answers(_),
                ..
            } => RpcAccess::Allowed,
            _ => RpcAccess::Forbidden,
        },
        SessionGrantPermission::View => match command {
            RpcCommand::GetState { .. }
            | RpcCommand::GetMessages { .. }
            | RpcCommand::GetForkMessages { .. }
            | RpcCommand::GetEntries { .. }
            | RpcCommand::GetTree { .. }
            | RpcCommand::GetHtmlPreview { .. }
            | RpcCommand::GetLastAssistantText { .. }
            | RpcCommand::GetSessionStats { .. }
            | RpcCommand::GetCommands { .. } => RpcAccess::Allowed,
            RpcCommand::Prompt { .. }
            | RpcCommand::Steer { .. }
            | RpcCommand::FollowUp { .. }
            | RpcCommand::Abort { .. }
            | RpcCommand::ClearQueue { .. }
            | RpcCommand::SetSteeringMode { .. }
            | RpcCommand::SetFollowUpMode { .. }
            | RpcCommand::SetThinkingLevel { .. }
            | RpcCommand::SetModel { .. }
            | RpcCommand::CycleModel { .. }
            | RpcCommand::GetAvailableModels { .. }
            | RpcCommand::GetScopedModels { .. }
            | RpcCommand::SetScopedModels { .. }
            | RpcCommand::GetAvailableThinkingLevels { .. }
            | RpcCommand::CycleThinkingLevel { .. }
            | RpcCommand::SetAutoCompaction { .. }
            | RpcCommand::SetAutoRetry { .. }
            | RpcCommand::SetImageAutoResize { .. }
            | RpcCommand::AbortRetry { .. }
            | RpcCommand::ReplyInteraction { .. }
            | RpcCommand::Bash { .. }
            | RpcCommand::AbortBash { .. }
            | RpcCommand::ExportHtml { .. }
            | RpcCommand::SetSessionName { .. }
            | RpcCommand::SetEntryLabel { .. }
            | RpcCommand::NavigateTree { .. }
            | RpcCommand::Undo { .. }
            | RpcCommand::Redo { .. }
            | RpcCommand::GetTeam { .. }
            | RpcCommand::JoinTeam { .. }
            | RpcCommand::LeaveTeam { .. }
            | RpcCommand::GetTeamSession { .. }
            | RpcCommand::GetWorkflows { .. }
            | RpcCommand::StopWorkflow { .. }
            | RpcCommand::GetProcesses { .. }
            | RpcCommand::StopProcess { .. }
            | RpcCommand::SendTeamMessage { .. }
            | RpcCommand::SendSubagentMessage { .. }
            | RpcCommand::StopSubagent { .. }
            // Like the run snapshots it follows, a run's history needs write
            // access.
            | RpcCommand::GetSubagentHistory { .. }
            | RpcCommand::ReloadWorkspaceResources { .. }
            | RpcCommand::SetGoal { .. }
            | RpcCommand::SetPlan { .. }
            | RpcCommand::SetPermissionPreset { .. }
            | RpcCommand::SetPermissions { .. }
            | RpcCommand::Compact { .. }
            | RpcCommand::NewSession { .. }
            | RpcCommand::Fork { .. }
            | RpcCommand::Clone { .. }
            | RpcCommand::SwitchSession { .. } => RpcAccess::Forbidden,
        },
    })
}

pub(crate) fn active_grant_for_connection(
    principal: &AuthenticatedPrincipal,
    attached_session: SessionId,
    grants: &SessionGrantStore,
) -> Result<Option<SessionGrant>> {
    let AuthenticatedPrincipal::Grant {
        grant: handshake_grant,
        bearer_token,
    } = principal
    else {
        return Ok(None);
    };

    let Some(current_grant) = grants.lookup_token(bearer_token)? else {
        return Ok(None);
    };
    if current_grant.id != handshake_grant.id
        || current_grant.session_id != handshake_grant.session_id
        || current_grant.permission != handshake_grant.permission
        || current_grant.session_id != attached_session
    {
        return Ok(None);
    }
    Ok(Some(current_grant))
}

pub(crate) fn grant_recheck_delay(principal: &AuthenticatedPrincipal) -> std::time::Duration {
    let AuthenticatedPrincipal::Grant { grant, .. } = principal else {
        return std::time::Duration::from_secs(1);
    };
    let Some(expires_at_ms) = grant.expires_at_ms else {
        return std::time::Duration::from_secs(1);
    };
    let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return std::time::Duration::from_secs(1);
    };
    let Ok(now_ms) = u64::try_from(now.as_millis()) else {
        return std::time::Duration::from_secs(1);
    };
    if expires_at_ms <= now_ms {
        return std::time::Duration::ZERO;
    }

    // Recheck at the expiry boundary when it is nearby; otherwise the regular
    // one-second check is already the earliest useful wakeup.
    let remaining_ms = expires_at_ms.saturating_sub(now_ms);
    std::time::Duration::from_millis(remaining_ms.min(1_000))
}

pub(crate) fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    // Hash both sides to fixed 32-byte digests before comparing so differing
    // lengths cannot return early and leak the secret's length via timing.
    let left_digest: [u8; 32] = Sha256::digest(left).into();
    let right_digest: [u8; 32] = Sha256::digest(right).into();
    let digest_diff = left_digest
        .iter()
        .zip(right_digest.iter())
        .fold(0_u8, |difference, (left_byte, right_byte)| {
            difference | (*left_byte ^ *right_byte)
        });
    let length_diff = left.len() ^ right.len();
    (usize::from(std::hint::black_box(digest_diff)) | std::hint::black_box(length_diff)) == 0
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RpcAccess {
    Allowed,
    Forbidden,
    Revoked,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{SessionMetadata, SessionStore, ThinkingSelection};

    #[tokio::test]
    async fn personal_desktop_history_requires_confirmation_for_view_and_full_grants() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let store = SessionStore::project(workspace);
        let sessions = crate::server::SessionManager::new(
            store.clone(),
            crate::server::sessions::test_config::test_config(
                workspace,
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
        );
        let state =
            crate::server::http::lan_state_for_test(sessions, &workspace.join("grants.sqlite"))
                .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", state.owner_token).parse().unwrap(),
        );

        for (scope, personal) in [
            (json!({"kind":"target", "targetId":"window"}), true),
            (json!({"kind":"display", "targetId":"display"}), true),
            (json!({"kind":"test_desktop"}), false),
        ] {
            let session = store.create(SessionMetadata::new(json!({}))).unwrap().id;
            store
                .append(
                    session,
                    "message",
                    json!({
                        "type": "tool_result",
                        "payload": {
                            "id": "open",
                            "content": "Desktop opened",
                            "is_error": false,
                            "replay": {
                                "toolCallId": "open",
                                "toolName": "computer_use",
                                "content": [{"type":"text", "text":"Desktop opened"}],
                                "details": {"kind":"session", "session":{"scope":scope}},
                                "isError": false,
                                "timestamp": 1
                            }
                        }
                    }),
                )
                .unwrap();
            let create = |body| {
                create_session_grant(
                    State(state.clone()),
                    Path(session.to_string()),
                    headers.clone(),
                    Json(serde_json::from_value(body).unwrap()),
                )
            };

            for permission in [SessionGrantPermission::View, SessionGrantPermission::Full] {
                let before = state
                    .grants
                    .list_active_grants_for_session(session)
                    .unwrap()
                    .len();
                let mut response = create(json!({"permission":permission})).await.unwrap();
                if personal {
                    assert_eq!(response.status(), StatusCode::CONFLICT);
                    let bytes = axum::body::to_bytes(response.into_body(), 4096)
                        .await
                        .unwrap();
                    let error: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(
                        error["error"]["code"],
                        "personal_desktop_history_confirmation_required"
                    );
                    assert_eq!(
                        state
                            .grants
                            .list_active_grants_for_session(session)
                            .unwrap()
                            .len(),
                        before
                    );
                    response = create(
                        json!({"permission":permission, "confirmPersonalDesktopHistory":true}),
                    )
                    .await
                    .unwrap();
                }
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap();
                let created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let grant = state
                    .grants
                    .lookup_token(created["bearerToken"].as_str().unwrap())
                    .unwrap()
                    .unwrap();
                assert_eq!(grant.session_id, session);
                assert_eq!(grant.permission, permission);
                assert_eq!(
                    state
                        .grants
                        .list_active_grants_for_session(session)
                        .unwrap()
                        .len(),
                    before + 1
                );
            }
        }
    }

    #[test]
    fn constant_time_equal_handles_matching_and_differing_lengths() {
        assert!(constant_time_equal(b"", b""));
        assert!(constant_time_equal(
            b"owner-secret-token",
            b"owner-secret-token"
        ));
        assert!(!constant_time_equal(
            b"owner-secret-token",
            b"owner-secret-tokeN"
        ));
        assert!(!constant_time_equal(b"short", b"longer-secret-token"));
        assert!(!constant_time_equal(b"longer-secret-token", b"short"));
        assert!(!constant_time_equal(b"", b"non-empty"));
    }

    #[test]
    fn export_html_rpc_is_strictly_owner_only() {
        let directory = tempfile::tempdir().unwrap();
        let grants = SessionGrantStore::open(directory.path().join("grants.sqlite")).unwrap();
        let session = SessionId::new();
        let export = RpcInputRecord::Command(RpcCommand::ExportHtml {
            id: Some("export-1".to_owned()),
            output_path: Some("out.html".to_owned()),
        });

        assert_eq!(
            authorize_rpc_input(&AuthenticatedPrincipal::Owner, &export, session, &grants).unwrap(),
            RpcAccess::Allowed
        );

        let paired = crate::server::pairing::pair_device_for_test(&grants).unwrap();
        let paired_principal = AuthenticatedPrincipal::Paired(paired.device.id.clone());
        assert_eq!(
            authorize_rpc_input(&paired_principal, &export, session, &grants).unwrap(),
            RpcAccess::Forbidden
        );
        // Revoking the paired device returns Revoked even on ExportHtml.
        grants
            .connection()
            .unwrap()
            .execute("DELETE FROM lan_devices WHERE id = ?1", [&paired.device.id])
            .unwrap();
        assert_eq!(
            authorize_rpc_input(&paired_principal, &export, session, &grants).unwrap(),
            RpcAccess::Revoked
        );

        for permission in [
            SessionGrantPermission::View,
            SessionGrantPermission::Message,
            SessionGrantPermission::Full,
        ] {
            let created = grants.create(session, permission, None).unwrap();
            let principal = AuthenticatedPrincipal::Grant {
                grant: created.grant.clone(),
                bearer_token: created.bearer_token,
            };
            assert_eq!(
                authorize_rpc_input(&principal, &export, session, &grants).unwrap(),
                RpcAccess::Forbidden
            );
            assert!(grants.revoke(created.grant.id).unwrap());
            assert_eq!(
                authorize_rpc_input(&principal, &export, session, &grants).unwrap(),
                RpcAccess::Revoked
            );
        }
    }

    #[test]
    fn message_grant_allows_messages_and_answers_but_forbids_controls_and_approvals() {
        let directory = tempfile::tempdir().unwrap();
        let grants = SessionGrantStore::open(directory.path().join("grants.sqlite")).unwrap();
        let session = SessionId::new();
        let created = grants
            .create_with_participant(
                session,
                SessionGrantPermission::Message,
                None,
                Some("Alice"),
            )
            .unwrap();
        let principal = AuthenticatedPrincipal::Grant {
            grant: created.grant.clone(),
            bearer_token: created.bearer_token,
        };

        let allowed = [
            RpcInputRecord::Command(RpcCommand::GetState { id: None }),
            RpcInputRecord::Command(RpcCommand::Prompt {
                id: None,
                message: "hello".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: None,
            }),
            RpcInputRecord::Command(RpcCommand::FollowUp {
                id: None,
                message: "follow".to_owned(),
                images: Vec::new(),
                intent: Some(vanora_protocol::MessageIntent::ChatOnly),
            }),
            RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                id: None,
                interaction_id: 1,
                response: vanora_protocol::InteractionResponse::Answer("yes".to_owned()),
            }),
        ];
        for record in allowed {
            assert_eq!(
                authorize_rpc_input(&principal, &record, session, &grants).unwrap(),
                RpcAccess::Allowed
            );
        }

        let forbidden = [
            RpcInputRecord::Command(RpcCommand::Abort { id: None }),
            RpcInputRecord::Command(RpcCommand::Bash {
                id: None,
                command: "ls".to_owned(),
                exclude_from_context: false,
            }),
            RpcInputRecord::Command(RpcCommand::GetAvailableModels { id: None }),
            RpcInputRecord::Command(RpcCommand::Compact {
                id: None,
                custom_instructions: None,
            }),
            RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                id: None,
                interaction_id: 2,
                response: vanora_protocol::InteractionResponse::Permission(
                    vanora_protocol::PermissionDecision::AllowOnce,
                ),
            }),
            RpcInputRecord::Command(RpcCommand::ReplyInteraction {
                id: None,
                interaction_id: 3,
                response: vanora_protocol::InteractionResponse::Plan(
                    vanora_protocol::PlanDecision::Execute,
                ),
            }),
        ];
        for record in forbidden {
            assert_eq!(
                authorize_rpc_input(&principal, &record, session, &grants).unwrap(),
                RpcAccess::Forbidden
            );
        }
    }
}
