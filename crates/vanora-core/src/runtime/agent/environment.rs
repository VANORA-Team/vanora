//! What the model is told about where its tools and commands run.
//!
//! Every request's system prompt has an environment section. It replaces the
//! previous one, while the conversation keeps what the previous permissions
//! refused, so a change between two requests also adds a notice there. A
//! command that fails in the sandbox carries a note about its confinement.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use agent_sandbox::NetworkMode;
use serde::{Deserialize, Serialize};

use super::unix_timestamp_ms;
use crate::runtime::{
    model::Message,
    permissions::{ApprovalPolicy, SandboxMode, SessionPermissions},
    sandbox::resources::ScopedGrant,
    tool_command::{CommandConfinement, ToolCommandExecutor},
    tool_fs::{ToolPath, ToolWorkspace},
};

/// How the session's ordinary shell commands run.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum CommandAccess {
    /// The required sandbox is unavailable, so no command runs.
    Refused,
    /// Commands run with the user's own access.
    Unconfined,
    /// Commands run in the OS sandbox. The network is `None` when the
    /// executor does not report it.
    Sandboxed(Option<NetworkMode>),
}

impl CommandAccess {
    fn current(permissions: &SessionPermissions, executor: &dyn ToolCommandExecutor) -> Self {
        if permissions.sandbox_refusal.is_some() {
            return Self::Refused;
        }
        match permissions.command_confinement() {
            CommandConfinement::Unconfined => Self::Unconfined,
            CommandConfinement::Sandbox(_) => Self::Sandboxed(executor.sandbox_network()),
        }
    }
}

fn network_state(network: NetworkMode) -> &'static str {
    match network {
        NetworkMode::Offline => "offline",
        NetworkMode::ProxyOnly => "limited to allowed hosts",
        NetworkMode::Unrestricted => "available",
    }
}

/// The permissions a request runs under, as far as they decide which calls are
/// refused. A grant is not part of them: the model asked for it and has seen
/// the answer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AnnouncedPermissions {
    sandbox_mode: SandboxMode,
    approval: ApprovalPolicy,
    auto_review: bool,
    plan: bool,
    commands: CommandAccess,
}

impl AnnouncedPermissions {
    fn current(permissions: &SessionPermissions, executor: &dyn ToolCommandExecutor) -> Self {
        let axes = permissions.effective_axes();
        Self {
            sandbox_mode: axes.sandbox_mode,
            approval: axes.approval,
            auto_review: axes.auto_review,
            plan: permissions.plan.is_active(),
            commands: CommandAccess::current(permissions, executor),
        }
    }

    fn notice(&self) -> String {
        let plan = if self.plan { " (plan mode)" } else { "" };
        let review = if self.auto_review {
            " with automatic review"
        } else {
            ""
        };
        let commands = match self.commands {
            CommandAccess::Refused => {
                "Commands are refused, because the required sandbox is unavailable.".to_owned()
            }
            CommandAccess::Unconfined => "Commands run without a sandbox.".to_owned(),
            CommandAccess::Sandboxed(None) => "Commands run in the sandbox.".to_owned(),
            CommandAccess::Sandboxed(Some(network)) => {
                format!(
                    "Commands run in the sandbox, network {}.",
                    network_state(network)
                )
            }
        };
        format!(
            "Permissions changed: the sandbox mode is now `{}`{plan} and the approval policy is `{}`{review}. \
             {commands} Refusals caused by the previous permissions no longer apply. Refusals by the user still hold.",
            self.sandbox_mode, self.approval
        )
    }
}

/// The permissions the model knows in one conversation, shared with the
/// callback that saves its messages. `None` until its first request.
pub(crate) type AnnouncedState = Arc<Mutex<Option<AnnouncedPermissions>>>;

/// Record what the next request tells the model, and return a notice if its
/// earlier requests ran under other permissions.
///
/// Comparing with the last request, not with each setting, reports several
/// changes once and a change that was undone not at all. The notice is a new
/// message at the end, so the history before it and the provider's cache of it
/// stay valid, and a runtime notification, which every provider accepts there.
/// Clients do not show it: they show the setting itself.
pub(super) fn permission_notice(
    state: &AnnouncedState,
    permissions: &SessionPermissions,
    executor: &dyn ToolCommandExecutor,
) -> Option<Message> {
    let current = AnnouncedPermissions::current(permissions, executor);
    let mut state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let changed = state.as_ref().is_some_and(|known| *known != current);
    let notice = changed.then(|| Message::Notification {
        text: current.notice(),
        timestamp: unix_timestamp_ms(),
        display: false,
    });
    *state = Some(current);
    notice
}

/// How a confined command was confined, for the result of one that failed.
/// `None` for a command that has the user's own access.
///
/// The error a program prints for a hidden path or a blocked connection looks
/// like an ordinary one, so the note only states what applied to the command.
pub(crate) fn sandbox_note(
    executor: &dyn ToolCommandExecutor,
    grant: Option<&ScopedGrant>,
) -> Option<String> {
    let mode = executor.confinement().sandbox_mode()?;
    let approved = grant.map(ScopedGrant::approved).unwrap_or_default();
    let network = if approved.domains.is_empty() {
        executor.sandbox_network().map(network_state)
    } else {
        Some("limited to the approved hosts")
    };
    let network = network
        .map(|state| format!("network {state}, "))
        .unwrap_or_default();
    let mut writable = match mode {
        SandboxMode::ReadOnly => "private temporary files",
        _ => "the working directory",
    }
    .to_owned();
    if !approved.write_roots.is_empty() {
        writable.push_str(" and approved directories");
    }
    Some(format!(
        "Sandboxed command: {network}writes limited to {writable}. Paths outside the working directory may appear missing."
    ))
}

/// A path on one line, without the verbatim prefix that canonical Windows
/// paths have and that shells and most programs do not accept.
fn shown(path: &Path) -> String {
    let mut text = String::new();
    for character in dunce::simplified(path).to_string_lossy().chars() {
        if character.is_control() {
            text.extend(character.escape_default());
        } else {
            text.push(character);
        }
    }
    text
}

fn shown_list(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| shown(path))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The facts behind the environment section of one request's system prompt.
///
/// The section states what is in force for this request, so it is rendered
/// again every time. The same facts give the same bytes, which keeps the
/// provider's prompt cache valid while nothing changes.
pub(crate) struct Environment<'a> {
    pub(crate) working_directory: &'a Path,
    pub(crate) workspace: &'a ToolWorkspace,
    pub(crate) permissions: &'a SessionPermissions,
    pub(crate) executor: &'a dyn ToolCommandExecutor,
    /// Whether the request offers the shell, directly or through CodeMode.
    pub(crate) offers_shell: bool,
    /// Whether the client can review requests for single directories and hosts.
    pub(crate) resource_review: bool,
}

impl Environment<'_> {
    /// Add the section to a prompt, including one that replaces the default.
    ///
    /// It names the working directory and the workspace folders, which any
    /// command can print. Other host paths appear only if the owner approved
    /// them for commands, and denied paths never do.
    pub(crate) fn append_to(&self, prompt: &mut String) {
        prompt.push_str("\n\n# Environment\n");
        for fact in self.facts() {
            prompt.push_str("\n- ");
            prompt.push_str(&fact);
        }
    }

    fn facts(&self) -> Vec<String> {
        let access = CommandAccess::current(self.permissions, self.executor);
        let confined = matches!(access, CommandAccess::Sandboxed(_));
        let mut facts = vec![format!(
            "Working directory: {}",
            shown(self.working_directory)
        )];
        if let Some(checkout) = &self.permissions.host_task_checkout {
            facts.push(
                if dunce::simplified(checkout) == dunce::simplified(self.working_directory) {
                    "File tools cannot leave the working directory, which is this task's checkout."
                        .to_owned()
                } else {
                    format!(
                        "Task checkout: {}. File tools cannot leave it.",
                        shown(checkout)
                    )
                },
            );
        }
        let folders = self.additional_folders();
        if !folders.is_empty() {
            let limit = if self.offers_shell && confined {
                ". File tools can use them, but the command sandbox does not include them."
            } else {
                ""
            };
            facts.push(format!(
                "Additional workspace folders: {}{limit}",
                shown_list(&folders)
            ));
        }
        if !self.offers_shell {
            return facts;
        }
        if access != CommandAccess::Refused {
            let shell = self.permissions.tool_shell();
            facts.push(format!("Shell: {}.", shell.environment_name()));
        }
        match access {
            CommandAccess::Refused => facts
                .push("Commands: refused, because the required sandbox is unavailable.".to_owned()),
            CommandAccess::Unconfined => facts.push(
                "Sandbox: none. Commands have the user's own file and network access.".to_owned(),
            ),
            CommandAccess::Sandboxed(network) => self.push_sandbox_facts(network, &mut facts),
        }
        facts
    }

    fn push_sandbox_facts(&self, network: Option<NetworkMode>, facts: &mut Vec<String>) {
        let writable = match self.permissions.effective_sandbox_mode() {
            SandboxMode::ReadOnly => "private temporary files",
            _ => "the working directory (except `.git` and `.vanora`) and private temporary files",
        };
        facts.push(format!(
            "Sandbox: commands can write only to {writable}. Other paths may be read-only or appear missing."
        ));
        let approved = self
            .permissions
            .approved_resources(self.resource_review)
            .unwrap_or_default();
        if !approved.domains.is_empty() {
            facts.push("Network for commands: limited to the approved hosts.".to_owned());
        } else if let Some(network) = network {
            facts.push(format!("Network for commands: {}.", network_state(network)));
        }
        let mut grants = Vec::new();
        if !approved.read_roots.is_empty() {
            grants.push(format!("read {}", shown_list(&approved.read_roots)));
        }
        if !approved.write_roots.is_empty() {
            grants.push(format!("write {}", shown_list(&approved.write_roots)));
        }
        if !approved.domains.is_empty() {
            let hosts = approved
                .domains
                .iter()
                .map(|target| format!("{}:{}", target.host, target.port))
                .collect::<Vec<_>>();
            grants.push(format!("connect to {}", hosts.join(", ")));
        }
        if !grants.is_empty() {
            facts.push(format!("Approved for commands: {}.", grants.join("; ")));
        }

        let requestable = if self.resource_review {
            self.permissions.requestable()
        } else {
            Default::default()
        };
        let requests = [
            (requestable.read_roots, "reading other directories"),
            (requestable.write_roots, "writing other directories"),
            (requestable.domains, "connecting to specific hosts"),
        ]
        .into_iter()
        .filter_map(|(offered, request)| offered.then_some(request))
        .collect::<Vec<_>>();
        if requests.is_empty() {
            let mut fact =
                "Cannot be requested for commands: other directories or specific hosts.".to_owned();
            if let Some(reason) = self
                .permissions
                .resource_request_limit(self.resource_review)
            {
                fact.push(' ');
                fact.push_str(reason);
            }
            facts.push(fact);
        } else {
            let mut fact = format!("Can be requested for commands: {}.", requests.join(", "));
            if !requestable.domains && network == Some(NetworkMode::Offline) {
                fact.push_str(" Connecting to specific hosts cannot.");
            }
            facts.push(fact);
        }
    }

    /// The extra workspace folders that file tools may read. A folder that
    /// the host policy or multi-user privacy hides is not named either.
    fn additional_folders(&self) -> Vec<PathBuf> {
        self.permissions
            .additional_workspace_roots
            .iter()
            .filter(|root| {
                let path = ToolPath::new(root.to_string_lossy().into_owned());
                self.workspace.file_system.local_path(&path).is_some()
                    && !(self.permissions.protects_host_secrets()
                        && crate::runtime::privacy::is_privacy_protected_path(root))
            })
            .cloned()
            .collect()
    }
}
