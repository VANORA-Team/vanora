//! What the model is told about where its tools and commands run.

use std::path::{Path, PathBuf};

use agent_sandbox::NetworkMode;

use crate::runtime::{
    permissions::{SandboxMode, SessionPermissions},
    tool_command::{CommandConfinement, ToolCommandExecutor},
    tool_fs::{ToolPath, ToolWorkspace},
};

/// How the session's ordinary shell commands run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
                    && !(self.permissions.multi_user_privacy
                        && crate::runtime::privacy::is_privacy_protected_path(root))
            })
            .cloned()
            .collect()
    }
}
