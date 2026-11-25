//! Bearer-token principals, grant checks, and grant HTTP routes.

use anyhow::Result;
use axum::{Json, extract::Path, extract::State, http::HeaderMap, http::StatusCode, http::header};
use serde::Deserialize;
use serde_json::json;
use vanora_core::SessionId;
use vanora_protocol::{PROTOCOL_VERSION, RpcCommand, RpcInputRecord};

use crate::ServerState;
use crate::grants::{
    CreatedSessionGrant, InvalidGrantExpiry, SessionGrant, SessionGrantId, SessionGrantPermission,
    SessionGrantStore,
};
use crate::http::{ensure_session_exists, parse_session_id};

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
        AuthenticatedPrincipal::Grant { grant, .. } => json!({
            "kind": "grant",
            "grantId": grant.id.to_string(),
            "sessionId": grant.session_id.to_string(),
            "permission": grant.permission,
            "expiresAtMs": grant.expires_at_ms,
        }),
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
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let session_id = parse_session_id(&raw_session_id)?;
    ensure_session_exists(&state.sessions, session_id)?;
    // The grant is committed with a full fsync, so it is written on a
    // blocking thread instead of an async worker.
    let grants = Arc::clone(&state.grants);
    let CreatedSessionGrant {
        grant,
        bearer_token,
    } = tokio::task::spawn_blocking(move || {
        grants.create(session_id, request.permission, request.expires_in_ms)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|error| {
        if error.downcast_ref::<InvalidGrantExpiry>().is_some() {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    })?;
    if grant.permission == SessionGrantPermission::Full
        && let Some(session) = state.sessions.supervisor.get(session_id)
    {
        session.computer_use.disable_for_shared_session();
    }
    let mut response = grant_metadata(&grant);
    response["protocolVersion"] = json!(PROTOCOL_VERSION);
    response["bearerToken"] = json!(bearer_token);
    Ok(Json(response))
}

pub(crate) async fn revoke_session_grant(
    State(state): State<ServerState>,
    Path(raw_grant_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let grant_id = SessionGrantId::from_str(&raw_grant_id).map_err(|_| StatusCode::NOT_FOUND)?;
    let grants = Arc::clone(&state.grants);
    let revoked = tokio::task::spawn_blocking(move || grants.revoke(grant_id))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if !revoked {
        return Err(StatusCode::NOT_FOUND);
    }
    let _ = state.grant_revocations.send(grant_id);
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "grantId": grant_id.to_string(),
        "revoked": true,
    })))
}

fn grant_metadata(grant: &SessionGrant) -> serde_json::Value {
    json!({
        "grantId": grant.id.to_string(),
        "sessionId": grant.session_id.to_string(),
        "permission": grant.permission,
        "createdAtMs": grant.created_at_ms,
        "revokedAtMs": grant.revoked_at_ms,
        "expiresAtMs": grant.expires_at_ms,
    })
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
    if state.lan_pairing.is_some() && provided.starts_with(crate::pairing::DEVICE_TOKEN_PREFIX) {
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
            SessionGrantPermission::Full => RpcAccess::Allowed,
        });
    };

    if matches!(
        command,
        RpcCommand::ExportHtml { .. }
            | RpcCommand::GetTeam { .. }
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
        SessionGrantPermission::View => match command {
            RpcCommand::GetState { .. }
            | RpcCommand::GetMessages { .. }
            | RpcCommand::GetForkMessages { .. }
            | RpcCommand::GetEntries { .. }
            | RpcCommand::GetTree { .. }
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
            | RpcCommand::GetTeam { .. }
            | RpcCommand::GetWorkflows { .. }
            | RpcCommand::SendTeamMessage { .. }
            | RpcCommand::SendSubagentMessage { .. }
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

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (left, right)| {
            difference | (*left ^ *right)
        })
        == 0
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RpcAccess {
    Allowed,
    Forbidden,
    Revoked,
}
