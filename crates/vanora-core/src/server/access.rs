//! Bearer-token principals, grant checks, and grant HTTP routes.

use crate::protocol::{PROTOCOL_VERSION, RpcCommand, RpcInputRecord};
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

/// Whether a host principal authenticated earlier may still use host-level
/// routes: the owner always, a paired device until it is revoked.
pub(crate) fn host_access_active(
    grants: &SessionGrantStore,
    principal: &AuthenticatedPrincipal,
) -> bool {
    match principal {
        AuthenticatedPrincipal::Owner => true,
        AuthenticatedPrincipal::Paired(id) => matches!(grants.lan_device_active(id), Ok(true)),
        AuthenticatedPrincipal::Grant { .. } => false,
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
        RpcInputRecord::Command(
            RpcCommand::ExportHtml { .. }
                | RpcCommand::Checkpoint { .. }
                | RpcCommand::EnableTerminalTools { .. }
                | RpcCommand::RegisterLocalPlugin { .. }
                | RpcCommand::UnregisterLocalPlugin { .. }
        )
    ) {
        // The first two can write files on the Core host, and the last gives
        // a session the host's own desktop and saved history, as a terminal
        // on the host does. Only the owner may use them. Still disconnect
        // paired devices and grants on revocation.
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
                        crate::protocol::InteractionResponse::Answer(_)
                            | crate::protocol::InteractionResponse::Answers(_)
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
            | RpcCommand::RegisterLocalPlugin { .. }
            | RpcCommand::UnregisterLocalPlugin { .. }
            | RpcCommand::GetTeam { .. }
            | RpcCommand::JoinTeam { .. }
            | RpcCommand::LeaveTeam { .. }
            | RpcCommand::GetTeamSession { .. }
            | RpcCommand::GetSubagents { .. }
            | RpcCommand::SendTeamMessage { .. }
            | RpcCommand::NewSession { .. }
            | RpcCommand::Fork { .. }
            | RpcCommand::Clone { .. }
            | RpcCommand::SwitchSession { .. }
            | RpcCommand::SetPermissionPreset { .. }
            | RpcCommand::SetPermissions { .. }
            // The owner's preferences and account quota, which only the owner's own clients reach.
            | RpcCommand::SetSubagentRoleModel { .. }
            | RpcCommand::SetTransport { .. }
            | RpcCommand::SetInstallTelemetry { .. }
            | RpcCommand::SetCompactionTrigger { .. }
            | RpcCommand::GetPlanQuota { .. }
            | RpcCommand::EnableAutomaticTitle { .. }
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
            | RpcCommand::GetSubagents { .. }
            | RpcCommand::Prompt { .. }
            | RpcCommand::Steer { .. }
            | RpcCommand::FollowUp { .. } => RpcAccess::Allowed,
            RpcCommand::ReplyInteraction {
                response:
                    crate::protocol::InteractionResponse::Answer(_)
                    | crate::protocol::InteractionResponse::Answers(_),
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
            | RpcCommand::GetCommands { .. }
            | RpcCommand::GetSubagents { .. } => RpcAccess::Allowed,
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
            | RpcCommand::SetSubagentRoleModel { .. }
            | RpcCommand::SetTransport { .. }
            | RpcCommand::SetInstallTelemetry { .. }
            | RpcCommand::SetCompactionTrigger { .. }
            | RpcCommand::GetPlanQuota { .. }
            | RpcCommand::EnableAutomaticTitle { .. }
            | RpcCommand::AbortRetry { .. }
            | RpcCommand::ReplyInteraction { .. }
            | RpcCommand::Bash { .. }
            | RpcCommand::AbortBash { .. }
            | RpcCommand::ExportHtml { .. }
            | RpcCommand::SetSessionName { .. }
            | RpcCommand::SetEntryLabel { .. }
            | RpcCommand::NavigateTree { .. }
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
            | RpcCommand::SwitchSession { .. }
            // Owner-only above; listed here so the grant arms stay exhaustive.
            | RpcCommand::Checkpoint { .. }
            | RpcCommand::EnableTerminalTools { .. }
            | RpcCommand::RegisterLocalPlugin { .. }
            | RpcCommand::UnregisterLocalPlugin { .. } => RpcAccess::Forbidden,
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

    fn bearer_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    fn access_test_state() -> (
        tempfile::TempDir,
        crate::server::SessionManager,
        ServerState,
        SessionId,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let sessions = crate::server::SessionManager::new(
            SessionStore::project(workspace),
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
        let session = state.sessions.create_session().unwrap().session_id();
        (directory, sessions, state, session)
    }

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

    #[tokio::test]
    async fn revoked_and_insufficient_grants_cannot_access_restricted_session_routes() {
        let (_directory, sessions, state, session) = access_test_state();
        let session_text = session.to_string();
        let owner = bearer_headers(&state.owner_token);

        let mut grants = Vec::new();
        for permission in [
            SessionGrantPermission::View,
            SessionGrantPermission::Message,
            SessionGrantPermission::Full,
        ] {
            let response = create_session_grant(
                State(state.clone()),
                Path(session_text.clone()),
                owner.clone(),
                Json(serde_json::from_value(json!({"permission": permission})).unwrap()),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            grants.push((
                permission,
                created["bearerToken"].as_str().unwrap().to_owned(),
                created["grantId"].as_str().unwrap().to_owned(),
            ));
        }
        let Json(listed) = list_session_grants(
            State(state.clone()),
            Path(session_text.clone()),
            owner.clone(),
        )
        .await
        .unwrap();
        assert_eq!(listed["grants"].as_array().unwrap().len(), grants.len());

        for (permission, token, grant_id) in &grants {
            let headers = bearer_headers(token);
            assert!(
                matches!(
                    list_session_grants(
                        State(state.clone()),
                        Path(session_text.clone()),
                        headers.clone(),
                    )
                    .await,
                    Err(StatusCode::UNAUTHORIZED)
                ),
                "{permission:?} grant listed session grants"
            );
            assert!(
                matches!(
                    create_session_grant(
                        State(state.clone()),
                        Path(session_text.clone()),
                        headers.clone(),
                        Json(serde_json::from_value(json!({"permission": "view"})).unwrap()),
                    )
                    .await,
                    Err(StatusCode::UNAUTHORIZED)
                ),
                "{permission:?} grant minted another grant"
            );
            assert!(
                matches!(
                    revoke_session_grant(
                        State(state.clone()),
                        Path(grant_id.clone()),
                        headers.clone(),
                    )
                    .await,
                    Err(StatusCode::UNAUTHORIZED)
                ),
                "{permission:?} grant revoked a grant"
            );
            let command = crate::server::commands::execute_command(
                State(state.clone()),
                Path(session_text.clone()),
                headers.clone(),
                Json(json!({"command": "plan", "arguments": "status"})),
            )
            .await
            .expect_err("grants cannot execute owner-only session commands");
            assert_eq!(
                axum::response::IntoResponse::into_response(command).status(),
                StatusCode::FORBIDDEN,
                "{permission:?} grant executed an owner-only command"
            );
            let browser = crate::server::browser::control(
                State(state.clone()),
                Path(session_text.clone()),
                headers.clone(),
                Json(serde_json::from_value(json!({"action": "status"})).unwrap()),
            )
            .await
            .expect_err("grants cannot control the host browser");
            assert_eq!(
                axum::response::IntoResponse::into_response(browser).status(),
                StatusCode::UNAUTHORIZED,
                "{permission:?} grant accessed owner-only browser control"
            );
            assert!(
                matches!(
                    crate::server::workspace::session_workspace(
                        State(state.clone()),
                        Path(session_text.clone()),
                        headers,
                    )
                    .await,
                    Err(StatusCode::UNAUTHORIZED)
                ),
                "{permission:?} grant accessed the host session workspace"
            );
        }

        for (permission, token, grant_id) in &grants {
            let Json(revoked) =
                revoke_session_grant(State(state.clone()), Path(grant_id.clone()), owner.clone())
                    .await
                    .unwrap();
            assert_eq!(revoked["revoked"], true);
            let headers = bearer_headers(token);
            assert!(matches!(
                authenticate(&headers, &state),
                Err(StatusCode::UNAUTHORIZED)
            ));
            assert!(matches!(
                access_info(State(state.clone()), headers.clone()).await,
                Err(StatusCode::UNAUTHORIZED)
            ));
            assert!(matches!(
                list_session_grants(
                    State(state.clone()),
                    Path(session_text.clone()),
                    headers.clone(),
                )
                .await,
                Err(StatusCode::UNAUTHORIZED)
            ));
            let command = crate::server::commands::execute_command(
                State(state.clone()),
                Path(session_text.clone()),
                headers.clone(),
                Json(json!({"command": "plan", "arguments": "status"})),
            )
            .await
            .expect_err("revoked grants cannot execute session commands");
            assert_eq!(
                axum::response::IntoResponse::into_response(command).status(),
                StatusCode::UNAUTHORIZED,
                "{permission:?} revoked grant reached an owner-only route"
            );
            assert!(matches!(
                crate::server::workspace::session_workspace(
                    State(state.clone()),
                    Path(session_text.clone()),
                    headers,
                )
                .await,
                Err(StatusCode::UNAUTHORIZED)
            ));
        }

        sessions.shutdown_workers().await.unwrap();
    }

    #[tokio::test]
    async fn owner_remains_allowed_after_revoking_a_paired_device() {
        let (_directory, sessions, state, session) = access_test_state();
        let session_text = session.to_string();
        let owner = bearer_headers(&state.owner_token);
        let paired = crate::server::pairing::pair_device_for_test(&state.grants).unwrap();
        let paired_headers = bearer_headers(&paired.bearer_token);

        let Json(paired_info) = access_info(State(state.clone()), paired_headers.clone())
            .await
            .unwrap();
        assert_eq!(paired_info["principal"]["kind"], "paired");
        assert!(
            crate::server::workspace::session_workspace(
                State(state.clone()),
                Path(session_text.clone()),
                paired_headers.clone(),
            )
            .await
            .is_ok(),
            "paired device reaches host-authorized session routes before revocation"
        );
        assert!(matches!(
            list_session_grants(
                State(state.clone()),
                Path(session_text.clone()),
                paired_headers.clone(),
            )
            .await,
            Err(StatusCode::UNAUTHORIZED)
        ));
        let command = crate::server::commands::execute_command(
            State(state.clone()),
            Path(session_text.clone()),
            paired_headers.clone(),
            Json(json!({"command": "plan", "arguments": "status"})),
        )
        .await
        .expect_err("paired devices cannot execute owner-only session commands");
        assert_eq!(
            axum::response::IntoResponse::into_response(command).status(),
            StatusCode::FORBIDDEN
        );

        state
            .grants
            .connection()
            .unwrap()
            .execute("DELETE FROM lan_devices WHERE id = ?1", [&paired.device.id])
            .unwrap();

        assert!(matches!(
            authenticate(&paired_headers, &state),
            Err(StatusCode::UNAUTHORIZED)
        ));
        assert!(matches!(
            access_info(State(state.clone()), paired_headers.clone()).await,
            Err(StatusCode::UNAUTHORIZED)
        ));
        assert!(matches!(
            crate::server::workspace::session_workspace(
                State(state.clone()),
                Path(session_text.clone()),
                paired_headers.clone(),
            )
            .await,
            Err(StatusCode::UNAUTHORIZED)
        ));
        let command = crate::server::commands::execute_command(
            State(state.clone()),
            Path(session_text.clone()),
            paired_headers,
            Json(json!({"command": "plan", "arguments": "status"})),
        )
        .await
        .expect_err("revoked paired device cannot execute session commands");
        assert_eq!(
            axum::response::IntoResponse::into_response(command).status(),
            StatusCode::UNAUTHORIZED
        );

        let Json(owner_info) = access_info(State(state.clone()), owner.clone())
            .await
            .unwrap();
        assert_eq!(owner_info["principal"]["kind"], "owner");
        let Json(listed) = list_session_grants(
            State(state.clone()),
            Path(session_text.clone()),
            owner.clone(),
        )
        .await
        .unwrap();
        assert_eq!(listed["grants"], json!([]));
        let response = create_session_grant(
            State(state.clone()),
            Path(session_text.clone()),
            owner.clone(),
            Json(serde_json::from_value(json!({"permission": "view"})).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = crate::server::commands::execute_command(
            State(state.clone()),
            Path(session_text.clone()),
            owner.clone(),
            Json(json!({"command": "plan", "arguments": "status"})),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = crate::server::browser::control(
            State(state.clone()),
            Path(session_text.clone()),
            owner.clone(),
            Json(serde_json::from_value(json!({"action": "status"})).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            crate::server::workspace::session_workspace(State(state), Path(session_text), owner,)
                .await
                .is_ok()
        );

        sessions.shutdown_workers().await.unwrap();
    }
}
