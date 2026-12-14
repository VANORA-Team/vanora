//! Approval for starting language servers.
//!
//! A language server runs as the user, outside the OS sandbox that confines
//! shell commands, and many run code from the workspace while they index it:
//! rust-analyzer runs build scripts and procedural macros,
//! typescript-language-server prefers the workspace's own TypeScript, and
//! gopls may fetch the toolchain `go.mod` names. A sandboxed command can write
//! that code. So in a session whose shell commands are confined (or would be,
//! but the sandbox is unavailable), starting a server is a step outside that
//! confinement: the user approves it once per server, as for an escalated
//! command. Full-access sessions start servers without asking, because their
//! commands are not confined either.

use std::path::Path;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::runtime::CancellationToken;
use crate::runtime::lsp::config::LspServerConfig;
use crate::runtime::permissions::{
    Boundary, DecisionAction, PermissionCall, SandboxMode, SessionPermissions,
    decide_language_server_start,
};
use crate::runtime::{InteractionClient, InteractionKind, InteractionResponse, PermissionDecision};

/// How long an approval of a server start lasts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StartApproval {
    /// This start only: a server that stops and starts again asks again.
    Once,
    /// The rest of the session, until its permissions change.
    Session,
}

/// What a tool call may do about starting language servers: the session's
/// permissions when the call was authorized, and the frontend that answers
/// approval prompts.
pub(crate) struct StartGate<'a> {
    permissions: &'a SessionPermissions,
    interaction: Option<&'a InteractionClient>,
}

impl<'a> StartGate<'a> {
    pub(crate) fn new(
        permissions: &'a SessionPermissions,
        interaction: Option<&'a InteractionClient>,
    ) -> Self {
        Self {
            permissions,
            interaction,
        }
    }

    /// Whether starting a server needs an approval in this session. Only
    /// full access runs commands as unconfined as a language server.
    pub(crate) fn needs_approval(&self) -> bool {
        self.permissions.effective_sandbox_mode() != SandboxMode::DangerFullAccess
    }

    /// The signal that ends approvals given under these permissions: it is
    /// cancelled when the session's permissions change.
    pub(crate) fn lifetime(&self) -> &CancellationToken {
        &self.permissions.approval_lifetime
    }

    /// Asks whether `server` may start in `root`, unless a permission rule,
    /// the approval policy or full access decides. Fails when the start is
    /// refused.
    pub(crate) async fn approve(
        &self,
        server: &LspServerConfig,
        root: &Path,
        cancellation: &CancellationToken,
    ) -> Result<StartApproval> {
        let input = start_request(server, root);
        let call = PermissionCall::new("lsp", &input);
        let once_only = self.permissions.rules.ask_match(&call).is_some();
        let boundary = if self.permissions.sandbox_active {
            Boundary::OutsideSandbox
        } else {
            Boundary::SandboxUnavailable
        };
        let decision = decide_language_server_start(&call, &self.permissions.context(boundary));
        match decision.action {
            // A standing rule or full access lasts as long as the session's
            // permissions do.
            DecisionAction::Allow => return Ok(StartApproval::Session),
            DecisionAction::Deny => bail!(
                "language server `{}` cannot start: {}",
                server.id,
                decision.reason
            ),
            DecisionAction::Ask | DecisionAction::Review => {}
        }
        let Some(interaction) = self.interaction else {
            bail!(
                "language server `{}` needs approval to start ({}), but no interaction frontend is connected",
                server.id,
                decision.reason
            );
        };
        let request = interaction.request(InteractionKind::Permission {
            tool_name: "language server".to_owned(),
            input,
            reason: Some(start_reason(server, self.permissions.sandbox_active)),
            prefix_rule: None,
            requested_by: None,
            owner_only: false,
            once_only,
        });
        let response = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            response = request => response?,
        };
        match response {
            InteractionResponse::Permission(PermissionDecision::AllowOnce) => {
                Ok(StartApproval::Once)
            }
            InteractionResponse::Permission(PermissionDecision::AllowSession) => {
                Ok(StartApproval::Session)
            }
            InteractionResponse::Permission(PermissionDecision::Deny) => {
                bail!("the user declined to start language server `{}`", server.id)
            }
            InteractionResponse::Permission(
                PermissionDecision::AllowPrefix
                | PermissionDecision::AllowScopedOnce
                | PermissionDecision::AllowTurn
                | PermissionDecision::AllowResourcesSession,
            ) => {
                bail!("a shell-specific grant cannot approve a language server")
            }
            _ => bail!("the language server approval received a non-permission response"),
        }
    }
}

/// What the approval prompt shows: the program that will run, where, and
/// the project's own overrides of its configuration, which can change what
/// it runs.
fn start_request(server: &LspServerConfig, root: &Path) -> Value {
    json!({
        "server": server.id,
        "command": server.command,
        "args": server.args,
        "root": root.to_string_lossy(),
        "projectOverrides": server.project_overrides,
    })
}

fn start_reason(server: &LspServerConfig, sandbox_active: bool) -> String {
    let confinement = if sandbox_active {
        "as you, outside the sandbox that confines shell commands"
    } else {
        "as you, unconfined"
    };
    let overrides = if server.project_overrides.is_some() {
        " This project's .vanora/lsp.json changes its configuration."
    } else {
        ""
    };
    format!(
        "Language server `{}` runs {confinement}, and can run code from this workspace while it indexes it (for example build scripts and procedural macros).{overrides}",
        server.id
    )
}
