//! Permission settings shared by stdio and WebSocket session RPC.

use anyhow::{Result, bail};
use vanora_protocol::{PermissionPreset as RpcPermissionPreset, PermissionSettings};

use crate::runtime::AgentSession;

fn core_permission_preset(
    preset: vanora_protocol::PermissionPreset,
) -> crate::runtime::permissions::PermissionPreset {
    match preset {
        vanora_protocol::PermissionPreset::AskForApproval => {
            crate::runtime::permissions::PermissionPreset::AskForApproval
        }
        vanora_protocol::PermissionPreset::ApproveForMe => {
            crate::runtime::permissions::PermissionPreset::ApproveForMe
        }
        vanora_protocol::PermissionPreset::FullAccess => {
            crate::runtime::permissions::PermissionPreset::FullAccess
        }
        vanora_protocol::PermissionPreset::ReadOnly => {
            crate::runtime::permissions::PermissionPreset::ReadOnly
        }
        vanora_protocol::PermissionPreset::Custom => {
            crate::runtime::permissions::PermissionPreset::Custom
        }
    }
}

/// The core preset a `set_permission_preset` command may apply.
///
/// The `custom` label carries no bundle of its own, so applying it would
/// silently overwrite the caller's axes with defaults; a client that wants
/// individual axes must send `set_permissions` instead.
pub fn permission_preset_from_command(
    preset: vanora_protocol::PermissionPreset,
) -> Result<crate::runtime::permissions::PermissionPreset> {
    if preset == vanora_protocol::PermissionPreset::Custom {
        bail!(
            "set_permission_preset cannot apply \"custom\" because it carries no permission bundle; send set_permissions with explicit axes instead"
        );
    }
    Ok(core_permission_preset(preset))
}

/// Convert a core permission preset to its RPC representation.
pub fn rpc_permission_preset(
    preset: crate::runtime::permissions::PermissionPreset,
) -> RpcPermissionPreset {
    match preset {
        crate::runtime::permissions::PermissionPreset::AskForApproval => {
            RpcPermissionPreset::AskForApproval
        }
        crate::runtime::permissions::PermissionPreset::ApproveForMe => {
            RpcPermissionPreset::ApproveForMe
        }
        crate::runtime::permissions::PermissionPreset::FullAccess => {
            RpcPermissionPreset::FullAccess
        }
        crate::runtime::permissions::PermissionPreset::ReadOnly => RpcPermissionPreset::ReadOnly,
        crate::runtime::permissions::PermissionPreset::Custom => RpcPermissionPreset::Custom,
    }
}

fn core_sandbox_mode(
    mode: vanora_protocol::SandboxMode,
) -> crate::runtime::permissions::SandboxMode {
    match mode {
        vanora_protocol::SandboxMode::ReadOnly => {
            crate::runtime::permissions::SandboxMode::ReadOnly
        }
        vanora_protocol::SandboxMode::WorkspaceWrite => {
            crate::runtime::permissions::SandboxMode::WorkspaceWrite
        }
        vanora_protocol::SandboxMode::DangerFullAccess => {
            crate::runtime::permissions::SandboxMode::DangerFullAccess
        }
    }
}

fn rpc_sandbox_mode(
    mode: crate::runtime::permissions::SandboxMode,
) -> vanora_protocol::SandboxMode {
    match mode {
        crate::runtime::permissions::SandboxMode::ReadOnly => {
            vanora_protocol::SandboxMode::ReadOnly
        }
        crate::runtime::permissions::SandboxMode::WorkspaceWrite => {
            vanora_protocol::SandboxMode::WorkspaceWrite
        }
        crate::runtime::permissions::SandboxMode::DangerFullAccess => {
            vanora_protocol::SandboxMode::DangerFullAccess
        }
    }
}

/// Export the current permission axes as a wire value.
pub fn rpc_permission_settings(
    axes: crate::runtime::permissions::PermissionAxes,
) -> PermissionSettings {
    PermissionSettings {
        sandbox_mode: rpc_sandbox_mode(axes.sandbox_mode),
        approval_policy: axes.approval.into(),
        auto_review: axes.auto_review,
    }
}

/// Apply RPC preset and axis overrides to the current settings.
pub fn updated_permission_axes(
    current: crate::runtime::permissions::PermissionAxes,
    preset: Option<vanora_protocol::PermissionPreset>,
    sandbox_mode: Option<vanora_protocol::SandboxMode>,
    approval_policy: Option<vanora_protocol::ApprovalPolicy>,
    auto_review: Option<bool>,
) -> crate::runtime::permissions::PermissionAxes {
    let mut axes = match preset {
        Some(vanora_protocol::PermissionPreset::Custom) | None => current,
        Some(preset) => core_permission_preset(preset).axes(),
    };
    if let Some(mode) = sandbox_mode {
        axes.sandbox_mode = core_sandbox_mode(mode);
    }
    if let Some(policy) = approval_policy {
        axes.approval = policy.into();
    }
    if let Some(auto_review) = auto_review {
        axes.auto_review = auto_review;
    }
    axes
}

/// Start from the preset when the client supplied one, then apply the explicit
/// axes on top.
pub fn apply_permission_settings(
    agent: &mut AgentSession,
    preset: Option<vanora_protocol::PermissionPreset>,
    sandbox_mode: Option<vanora_protocol::SandboxMode>,
    approval_policy: Option<vanora_protocol::ApprovalPolicy>,
    auto_review: Option<bool>,
) -> Result<()> {
    let axes = updated_permission_axes(
        agent.permission_axes(),
        preset,
        sandbox_mode,
        approval_policy,
        auto_review,
    );
    agent.set_permission_axes(axes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_preset_rpc_values_map_to_core_presets() {
        for (rpc, core) in [
            (
                vanora_protocol::PermissionPreset::AskForApproval,
                crate::runtime::permissions::PermissionPreset::AskForApproval,
            ),
            (
                vanora_protocol::PermissionPreset::ApproveForMe,
                crate::runtime::permissions::PermissionPreset::ApproveForMe,
            ),
            (
                vanora_protocol::PermissionPreset::FullAccess,
                crate::runtime::permissions::PermissionPreset::FullAccess,
            ),
            (
                vanora_protocol::PermissionPreset::ReadOnly,
                crate::runtime::permissions::PermissionPreset::ReadOnly,
            ),
        ] {
            assert_eq!(core_permission_preset(rpc), core);
        }
    }
}
