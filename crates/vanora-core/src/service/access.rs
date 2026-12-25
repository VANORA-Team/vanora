//! What an authenticated principal may do with a session.

use crate::protocol::{RpcCommand, RpcInputRecord};
use crate::runtime::SessionId;
use anyhow::Result;

use crate::service::grants::{SessionGrant, SessionGrantPermission, SessionGrantStore};

/// Who a transport authenticated a client as.
pub(crate) enum AuthenticatedPrincipal {
    Owner,
    Paired(String),
    Grant {
        grant: SessionGrant,
        bearer_token: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RpcAccess {
    Allowed,
    Forbidden,
    Revoked,
}

/// Why a principal that authenticated earlier may not go on.
#[derive(Debug)]
pub(crate) enum RecheckError {
    /// The device or grant was revoked, expired or no longer covers the session.
    Revoked,
    /// The grant store could not be read.
    Unreadable,
}

/// Read a paired device's or a grant's record again, after work that took
/// long enough for it to have been revoked meanwhile.
pub(crate) fn recheck_session_access(
    principal: &AuthenticatedPrincipal,
    session_id: SessionId,
    grants: &SessionGrantStore,
) -> std::result::Result<(), RecheckError> {
    let active = match principal {
        AuthenticatedPrincipal::Owner => Ok(true),
        AuthenticatedPrincipal::Paired(id) => grants.lan_device_active(id),
        AuthenticatedPrincipal::Grant { .. } => {
            active_grant_for_connection(principal, session_id, grants).map(|grant| grant.is_some())
        }
    };
    match active {
        Ok(true) => Ok(()),
        Ok(false) => Err(RecheckError::Revoked),
        Err(_) => Err(RecheckError::Unreadable),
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
            | RpcCommand::SetUltracode { .. }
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
