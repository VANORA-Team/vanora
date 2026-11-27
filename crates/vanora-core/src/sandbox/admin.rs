//! Managing the OS sandbox: its status, installing and removing the Windows
//! broker service, tool-root grants and Git folder trust.
//!
//! `vanora sandbox` and the TUI's `/sandbox` both call this module. The
//! command executor in the parent module only runs commands; it never
//! installs anything.
//!
//! On Windows, `vanora` is the sandbox's client: it reaches the broker
//! service in-process through `agent-sandbox`, both to run commands and to
//! ask what the service supports. The service-side programs
//! (`sandbox-broker.exe`, `sandbox-runner.exe`, `sandbox-provisioner.exe`)
//! ship next to `vanora.exe`, built from the same vendored crate, and
//! `install` hands them to the provisioner, which stages its own copies.
//! `VANORA_SANDBOX_BIN_DIR` names another folder holding them.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use agent_sandbox::{Sandbox, SandboxProbe};
use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::{Map, Value};

pub use super::runtime::RuntimeStatus;
pub use super::windows::{
    ProvisionOperation as InstallOperation, ServiceState, ToolRootSuggestion, ToolRootSync,
};
use super::{
    SandboxExecutorConfig, SandboxPaths, SandboxSettings,
    runtime::{
        self, Overrides, WINDOWS_BROKER, WINDOWS_PROGRAMS, WINDOWS_PROVISIONER, WINDOWS_RUNNER,
    },
    windows::{self, ProvisionPaths},
};
use crate::permissions::SandboxMode;

/// Every folder that may hold a tool-root grant, so later syncs and the
/// uninstall can revoke it. The provisioner protects the folder it is in.
const TOOL_ROOTS_RECORD_FILE: &str = "sandbox-tool-roots.json";
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

impl InstallOperation {
    /// The operation a subcommand names: `install`, `reinstall` or `upgrade`.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "install" => Some(Self::Install),
            "reinstall" => Some(Self::Reinstall),
            "upgrade" => Some(Self::Upgrade),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Reinstall => "reinstall",
            Self::Upgrade => "upgrade",
        }
    }
}

/// What fixes an unavailable sandbox, when a subcommand does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Repair {
    Install,
    Upgrade,
}

impl Repair {
    pub fn subcommand(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Upgrade => "upgrade",
        }
    }
}

/// Why the sandbox cannot run commands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Problem {
    pub reason: String,
    pub repair: Option<Repair>,
}

impl Problem {
    fn new(reason: impl Into<String>, repair: Option<Repair>) -> Self {
        Self {
            reason: reason.into(),
            repair,
        }
    }
}

/// The sandbox as `status` found it.
#[derive(Clone, Debug)]
pub struct SandboxStatus {
    pub target: Option<&'static str>,
    pub workspace: PathBuf,
    pub settings_file: PathBuf,
    pub enabled: bool,
    pub mode: SandboxMode,
    /// The requested network mode, not proof that the host policy grants it.
    pub network_request: agent_sandbox::NetworkMode,
    network_confinement_required: bool,
    /// Windows: the folder of the service-side programs.
    pub programs_path: Option<PathBuf>,
    pub programs: RuntimeStatus,
    /// The broker service, on Windows.
    pub service: Option<(String, ServiceState)>,
    /// What the service and this client support together, such as
    /// `read-only`.
    pub features: Vec<String>,
    pub tool_roots: Vec<String>,
    pub git_trusted_folders: Vec<PathBuf>,
    /// The `safe.directory` values the workspace's commands get.
    pub git_safe_directories: Vec<String>,
    pub problem: Option<Problem>,
}

fn markdown_cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn code(text: &str) -> String {
    format!("`{}`", text.replace('`', "'"))
}

impl SandboxStatus {
    /// Whether the host sandbox passes the checks for the configured mode.
    pub fn is_ready(&self) -> bool {
        self.problem.is_none() && self.enabled && self.mode != SandboxMode::DangerFullAccess
    }

    /// One line for a status bar.
    pub fn headline(&self) -> String {
        if let Some(problem) = &self.problem {
            let effect = if self.network_confinement_required {
                "; shell commands refused with these defaults"
            } else {
                ""
            };
            return format!("Sandbox unavailable{effect}: {}", problem.reason);
        }
        if !self.enabled {
            return "Sandbox off (unconfined)".to_owned();
        }
        if self.mode == SandboxMode::DangerFullAccess {
            return "Sandbox off (danger-full-access, unconfined)".to_owned();
        }
        format!("Sandbox available (configured mode: {})", self.mode)
    }

    fn rows(&self) -> Vec<(&'static str, String)> {
        let platform = match std::env::consts::OS {
            "windows" => "Windows",
            "linux" => "Linux",
            "macos" => "macOS",
            other => other,
        };
        let mut rows = vec![
            (
                "Platform",
                match self.target {
                    Some(target) => format!("{platform} ({target})"),
                    None => platform.to_owned(),
                },
            ),
            ("Workspace", code(&self.workspace.display().to_string())),
            ("Settings", code(&self.settings_file.display().to_string())),
            (
                "Enabled",
                if self.enabled { "yes" } else { "no" }.to_owned(),
            ),
            ("Configured mode", self.mode.to_string()),
            (
                "Network request",
                match self.network_request {
                    agent_sandbox::NetworkMode::Offline => "offline",
                    agent_sandbox::NetworkMode::ProxyOnly => "proxy-only (requires host policy)",
                    agent_sandbox::NetworkMode::Unrestricted => {
                        "unrestricted (requires host policy)"
                    }
                }
                .to_owned(),
            ),
        ];
        let programs = match &self.programs {
            RuntimeStatus::Installed => "present".to_owned(),
            RuntimeStatus::Missing => "not found".to_owned(),
            RuntimeStatus::Incomplete(reason) => format!("incomplete ({reason})"),
        };
        if let Some((name, state)) = &self.service {
            rows.push((
                "Programs",
                match &self.programs_path {
                    Some(path) => format!("{programs} · {}", code(&path.display().to_string())),
                    None => programs,
                },
            ));
            let state = match state {
                ServiceState::Running => "running".to_owned(),
                ServiceState::NotInstalled => "not installed".to_owned(),
                ServiceState::Unavailable(reason) | ServiceState::Unknown(reason) => reason.clone(),
            };
            rows.push(("Service", format!("{} · {state}", code(name))));
            rows.push((
                "Features",
                if self.features.is_empty() {
                    "none reported".to_owned()
                } else {
                    self.features.join(", ")
                },
            ));
        }
        rows.push((
            "Tool roots",
            if self.tool_roots.is_empty() {
                "none".to_owned()
            } else {
                self.tool_roots
                    .iter()
                    .map(|root| code(root))
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        ));
        if cfg!(windows) {
            rows.push((
                "Git trusted folders",
                if self.git_trusted_folders.is_empty() {
                    "none".to_owned()
                } else {
                    self.git_trusted_folders
                        .iter()
                        .map(|folder| code(&folder.display().to_string()))
                        .collect::<Vec<_>>()
                        .join(", ")
                },
            ));
            rows.push((
                "Git in this folder",
                if self.git_safe_directories.is_empty() {
                    "not trusted: sandboxed git refuses the repository".to_owned()
                } else {
                    "trusted".to_owned()
                },
            ));
        }
        rows
    }

    fn verdict(&self, command: &str) -> String {
        if let Some(problem) = &self.problem {
            let mut verdict = format!("Unavailable: {}.", problem.reason);
            if self.network_confinement_required {
                verdict.push_str(
                    " With these defaults, shell commands are refused rather than run unconfined.",
                );
            } else {
                verdict.push_str(" With these defaults, shell commands may fall back to unconfined execution under the session's approval policy.");
            }
            if let Some(repair) = problem.repair {
                verdict.push_str(&format!(
                    " Run `{command} {}` to fix it.",
                    repair.subcommand()
                ));
            }
            return verdict;
        }
        if !self.enabled || self.mode == SandboxMode::DangerFullAccess {
            return "The host sandbox default is off; it does not confine shell commands or their network access.".to_owned();
        }
        "Host sandbox checks passed for the configured mode.".to_owned()
    }

    /// The status as a Markdown table. `command` is how the user runs
    /// sandbox subcommands here (`/sandbox` or `vanora sandbox`).
    pub fn to_markdown(&self, command: &str) -> String {
        let mut markdown = String::from(
            "### Sandbox\n\nHost configuration and readiness for this workspace. `/permissions` shows the session’s active sandbox mode and approval policy.\n\n| | |\n| --- | --- |\n",
        );
        for (name, value) in self.rows() {
            markdown.push_str(&format!("| {name} | {} |\n", markdown_cell(&value)));
        }
        markdown.push_str(&format!(
            "\n**{}**\n",
            markdown_cell(&self.verdict(command))
        ));
        markdown
    }

    /// Build the shared terminal UI report on the machine that performed the checks.
    pub fn report(&self, command: &str) -> vanora_protocol::SandboxHostStatus {
        vanora_protocol::SandboxHostStatus {
            markdown: self.to_markdown(command),
            headline: self.headline(),
        }
    }

    /// The status as plain lines for a terminal.
    pub fn to_text(&self, command: &str) -> String {
        let mut text = String::new();
        for (name, value) in self.rows() {
            text.push_str(&format!("{name:<20} {}\n", value.replace('`', "")));
        }
        text.push('\n');
        text.push_str(&self.verdict(command));
        text.push('\n');
        text
    }
}

/// What an install did.
#[derive(Clone, Debug)]
pub struct InstallReport {
    pub operation: InstallOperation,
    /// The folder whose programs the provisioner installed.
    pub programs: PathBuf,
    pub service: String,
    /// The tool-root sync after the install: its changes, or why it failed.
    pub tool_roots: Option<Result<ToolRootSync, String>>,
}

impl InstallReport {
    pub fn summary(&self) -> String {
        let mut summary = format!(
            "Sandbox {} finished: service {} is running the programs from {}.",
            self.operation.as_str(),
            self.service,
            self.programs.display()
        );
        match &self.tool_roots {
            Some(Ok(sync)) => {
                if let Some(changes) = tool_root_changes(sync) {
                    summary.push_str(&format!(" {changes}"));
                }
            }
            Some(Err(error)) => {
                summary.push_str(&format!(" Tool roots were not granted: {error}"));
            }
            None => {}
        }
        summary
    }
}

/// A sentence on what a tool-root sync changed, or `None` when nothing did.
pub fn tool_root_changes(sync: &ToolRootSync) -> Option<String> {
    let mut changes = Vec::new();
    if !sync.granted.is_empty() {
        changes.push(format!("granted {}", sync.granted.len()));
    }
    if !sync.revoked.is_empty() {
        changes.push(format!("revoked {}", sync.revoked.len()));
    }
    (!changes.is_empty()).then(|| format!("Sandbox tool roots updated: {}.", changes.join(", ")))
}

fn windows_only(what: &str) -> anyhow::Error {
    if cfg!(target_os = "linux") {
        anyhow!(
            "{what} applies to the Windows sandbox only. On Linux, the runner ships next to vanora, needs no installation and reads toolRoots from sandbox.json at every command"
        )
    } else {
        anyhow!("{what} applies to the Windows sandbox only")
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    windows::path_is_within(left, right) && windows::path_is_within(right, left)
}

/// Manages the sandbox described by `sandbox.json` and the environment.
#[derive(Clone, Debug)]
pub struct SandboxAdmin {
    settings: SandboxSettings,
    settings_file: PathBuf,
    paths: SandboxPaths,
    overrides: Overrides,
    exe_dir: Option<PathBuf>,
}

impl SandboxAdmin {
    pub fn from_environment() -> Result<Self> {
        let paths = SandboxPaths::from_environment()?;
        let (settings, settings_file) = SandboxSettings::load_from_paths(&paths)?;
        Ok(Self {
            settings,
            settings_file,
            paths,
            overrides: Overrides::from_environment(),
            exe_dir: runtime::executable_directory(),
        })
    }

    pub fn settings(&self) -> &SandboxSettings {
        &self.settings
    }

    /// The `sandbox.json` that is read and that edits are written to.
    pub fn settings_file(&self) -> &Path {
        &self.settings_file
    }

    fn install_root(&self) -> PathBuf {
        self.overrides
            .install_root
            .clone()
            .or_else(|| self.settings.install_root.clone())
            .unwrap_or_else(|| PathBuf::from(windows::DEFAULT_INSTALL_ROOT))
    }

    fn service_name(&self) -> String {
        self.overrides
            .service
            .clone()
            .or_else(|| self.settings.service_name.clone())
            .unwrap_or_else(|| windows::DEFAULT_SERVICE_NAME.to_owned())
    }

    fn pipe_name(&self) -> String {
        self.overrides.pipe_name(&self.settings)
    }

    fn record_path(&self) -> PathBuf {
        self.paths.agent_dir.join(TOOL_ROOTS_RECORD_FILE)
    }

    /// The folder of the Windows service-side programs: next to `vanora`,
    /// unless `VANORA_SANDBOX_BIN_DIR` names another.
    fn programs_dir(&self) -> Option<PathBuf> {
        self.overrides
            .bin_dir
            .clone()
            .or_else(|| self.exe_dir.clone())
    }

    /// The folder of the Windows programs, when every one of them is there.
    fn complete_programs_dir(&self) -> Result<PathBuf> {
        let folder = self.programs_dir().context(
            "cannot locate the folder of vanora.exe; set VANORA_SANDBOX_BIN_DIR to the folder of the sandbox programs",
        )?;
        match runtime::programs_status(Some(&folder), &WINDOWS_PROGRAMS) {
            RuntimeStatus::Installed => Ok(folder),
            RuntimeStatus::Missing => bail!(
                "the sandbox programs ({}) are not in {}; install a Vanora build that ships them, or set VANORA_SANDBOX_BIN_DIR to a folder that has them",
                WINDOWS_PROGRAMS.join(", "),
                folder.display()
            ),
            RuntimeStatus::Incomplete(reason) => {
                bail!("the sandbox programs are incomplete: {reason}")
            }
        }
    }

    /// The folder of the Windows programs, for a step that runs them as
    /// administrator: refused when sandboxed commands could have replaced
    /// them (see [`windows::programs_writable_by_sandbox`]).
    fn trusted_programs_dir(&self) -> Result<PathBuf> {
        let folder = self.complete_programs_dir()?;
        let folder = dunce::canonicalize(&folder).unwrap_or(folder);
        if let Some(writer) = windows::programs_writable_by_sandbox(&folder, &WINDOWS_PROGRAMS) {
            bail!(
                "refusing to run the sandbox programs as administrator: {writer}, so sandboxed commands could have replaced them. Install from a folder outside every sandbox workspace (set VANORA_SANDBOX_BIN_DIR to it)"
            );
        }
        Ok(folder)
    }

    /// The tool roots as paths, with `~` expanded.
    fn tool_root_paths(&self) -> Vec<PathBuf> {
        self.settings
            .tool_roots
            .iter()
            .map(|root| windows::expand_home(root, &self.paths.home))
            .collect()
    }

    /// The sandbox's state for commands run in `workspace`.
    pub async fn status(&self, workspace: &Path) -> SandboxStatus {
        let mut status = SandboxStatus {
            target: runtime::current_target(),
            workspace: workspace.to_path_buf(),
            settings_file: self.settings_file.clone(),
            enabled: self.settings.enabled,
            mode: self.settings.mode,
            network_request: self.settings.requested_network(),
            network_confinement_required: self.settings.requires_network_confinement(),
            programs_path: None,
            programs: RuntimeStatus::Missing,
            service: None,
            features: Vec::new(),
            tool_roots: self.settings.tool_roots.clone(),
            git_trusted_folders: self.settings.git_trusted_folders.clone(),
            git_safe_directories: Vec::new(),
            problem: None,
        };
        if cfg!(windows) {
            self.windows_installation_status(workspace, &mut status)
                .await;
        }
        if !status.enabled || status.mode == SandboxMode::DangerFullAccess {
            status.problem = None;
        } else if status.problem.is_none() {
            match self.probe(workspace).await {
                Ok(probe) if probe.supports_read_only() => {
                    status.features.push("read-only".to_owned());
                }
                Ok(_) if status.mode == SandboxMode::ReadOnly => {
                    let repair = status.service.is_some().then_some(Repair::Upgrade);
                    status.problem = Some(Problem::new(
                        "the installed sandbox does not support read-only mode",
                        repair,
                    ));
                }
                Ok(_) => {}
                Err(error) => status.problem = Some(Problem::new(format!("{error:#}"), None)),
            }
            // The folder itself is not opened here: opening records it as a
            // workspace for good, and a later session in any folder below
            // it would then run in it, writable as a whole. A session that
            // the service refuses says why on its next prompt instead.
        }
        status
    }

    async fn windows_installation_status(&self, workspace: &Path, status: &mut SandboxStatus) {
        let folder = self.programs_dir();
        status.programs = runtime::programs_status(folder.as_deref(), &WINDOWS_PROGRAMS);
        status.programs_path = folder;
        status.git_safe_directories =
            super::trusted_git_safe_directories(workspace, &self.settings.git_trusted_folders);
        let service = self.service_name();
        let state = windows::query_service(&service, &self.install_root()).await;
        // Commands reach the installed service; the programs next to vanora
        // matter only for installing, upgrading and tool roots.
        status.problem = match &state {
            ServiceState::Running => None,
            ServiceState::NotInstalled => Some(match &status.programs {
                RuntimeStatus::Installed => Problem::new(
                    format!("sandbox service {service} is not installed"),
                    Some(Repair::Install),
                ),
                _ => Problem::new(
                    format!(
                        "sandbox service {service} is not installed, and this Vanora build has no sandbox programs to install it with"
                    ),
                    None,
                ),
            }),
            ServiceState::Unavailable(reason) | ServiceState::Unknown(reason) => {
                Some(Problem::new(reason.clone(), None))
            }
        };
        status.service = Some((service, state));
    }

    async fn probe(&self, workspace: &Path) -> Result<SandboxProbe> {
        let config = SandboxExecutorConfig::from_settings(
            std::path::absolute(workspace).context("resolve sandbox workspace")?,
            self.settings.clone(),
            &self.overrides,
        )
        .sdk_config(self.settings.mode)?;
        tokio::time::timeout(
            PROBE_TIMEOUT,
            tokio::task::spawn_blocking(move || Sandbox::probe(&config)),
        )
        .await
        .context("sandbox readiness check timed out")?
        .context("sandbox probe task failed")?
        .map_err(anyhow::Error::new)
    }

    /// Installs, reinstalls or upgrades the Windows broker service with the
    /// programs next to `vanora`. Provisioning runs elevated through one UAC
    /// prompt; `progress` hears each step.
    pub async fn install(
        &self,
        operation: InstallOperation,
        workspace: &Path,
        progress: &mut (dyn FnMut(&str) + Send),
    ) -> Result<InstallReport> {
        if !cfg!(windows) {
            return Err(windows_only(&format!("`sandbox {}`", operation.as_str())));
        }
        let workspace = dunce::canonicalize(workspace)
            .with_context(|| format!("resolve the workspace {}", workspace.display()))?;
        let folder = self.trusted_programs_dir()?;
        // The provisioner refuses programs inside any sandbox workspace too;
        // this says so before the UAC prompt, for the folder at hand.
        if windows::path_is_within(&folder, &workspace) {
            bail!(
                "the sandbox programs in {} are inside this workspace, which sandboxed commands can write; copy them to a folder outside every sandbox workspace and set VANORA_SANDBOX_BIN_DIR to it",
                folder.display()
            );
        }
        let broker = runtime::program(&folder, WINDOWS_BROKER);
        let runner = runtime::program(&folder, WINDOWS_RUNNER);
        let provisioner = runtime::program(&folder, WINDOWS_PROVISIONER);
        let service = self.service_name();
        let install_root = self.install_root();
        let pipe = self.pipe_name();
        let args = windows::provision_args(
            operation,
            &ProvisionPaths {
                broker: &broker,
                runner: &runner,
                install_root: &install_root,
                workspace: &workspace,
                pipe: &pipe,
                service: &service,
            },
        );
        progress(&format!(
            "Approve the Windows UAC prompt to {} the sandbox service",
            operation.as_str()
        ));
        let outcome = windows::run_elevated_provisioner(
            &provisioner,
            &args,
            &windows::start_service_script(&service),
        )
        .await?;
        if outcome.code != Some(0) {
            bail!(
                "sandbox service {} failed{}: {}",
                operation.as_str(),
                outcome
                    .code
                    .map(|code| format!(" with exit code {code}"))
                    .unwrap_or_default(),
                if outcome.detail.is_empty() {
                    "no output"
                } else {
                    &outcome.detail
                }
            );
        }
        let tool_roots = if !self.settings.tool_roots.is_empty() || self.record_path().exists() {
            progress("Granting the sandbox access to the tool roots");
            Some(
                self.sync_with(&provisioner)
                    .await
                    .map_err(|error| format!("{error:#}")),
            )
        } else {
            None
        };
        Ok(InstallReport {
            operation,
            programs: folder,
            service,
            tool_roots,
        })
    }

    /// Removes the broker service and the sandbox account, revoking their
    /// tool-root grants first. `sandbox.json` is kept.
    pub async fn uninstall(&self, progress: &mut (dyn FnMut(&str) + Send)) -> Result<()> {
        if !cfg!(windows) {
            return Err(windows_only("`sandbox uninstall`"));
        }
        let provisioner = runtime::program(&self.trusted_programs_dir()?, WINDOWS_PROVISIONER);
        progress("Approve the Windows UAC prompt to remove the sandbox service and account");
        let args = windows::uninstall_args(
            &self.install_root(),
            &self.service_name(),
            &self.record_path(),
        );
        let outcome = windows::run_elevated_provisioner(&provisioner, &args, &[]).await?;
        if outcome.code != Some(0) {
            bail!(
                "sandbox uninstall failed{}: {}",
                outcome
                    .code
                    .map(|code| format!(" with exit code {code}"))
                    .unwrap_or_default(),
                if outcome.detail.is_empty() {
                    "no output"
                } else {
                    &outcome.detail
                }
            );
        }
        remove_if_present(&self.record_path())?;
        Ok(())
    }

    async fn sync_with(&self, provisioner: &Path) -> Result<ToolRootSync> {
        let record = self.record_path();
        let roots = self.tool_root_paths();
        if roots.is_empty() && !record.exists() {
            return Ok(ToolRootSync::default());
        }
        std::fs::create_dir_all(&self.paths.agent_dir)
            .with_context(|| format!("create {}", self.paths.agent_dir.display()))?;
        windows::sync_tool_roots(provisioner, &record, &roots).await
    }

    /// Grants the sandbox account read/execute on `toolRoots` and revokes
    /// the roots removed since the last sync. No UAC prompt is needed: the
    /// user owns these folders.
    pub async fn sync_tool_roots(&self) -> Result<ToolRootSync> {
        if !cfg!(windows) {
            return Err(windows_only("`sandbox sync`"));
        }
        if self.settings.tool_roots.is_empty() && !self.record_path().exists() {
            return Ok(ToolRootSync::default());
        }
        let provisioner = runtime::program(&self.complete_programs_dir()?, WINDOWS_PROVISIONER);
        self.sync_with(&provisioner).await
    }

    /// Tool folders on `PATH` under the user profile that sandboxed commands
    /// cannot reach yet, without the ones already configured.
    pub async fn suggest_tool_roots(&self) -> Result<Vec<ToolRootSuggestion>> {
        if !cfg!(windows) {
            return Err(windows_only("`sandbox suggest`"));
        }
        let provisioner = runtime::program(&self.complete_programs_dir()?, WINDOWS_PROVISIONER);
        let configured = self.tool_root_paths();
        Ok(
            windows::suggest_tool_roots(&provisioner, &self.record_path())
                .await?
                .into_iter()
                .filter(|suggestion| {
                    !configured
                        .iter()
                        .any(|root| same_path(root, Path::new(&suggestion.root)))
                })
                .collect(),
        )
    }

    /// Adds `roots` to `toolRoots` in `sandbox.json` and returns the ones
    /// that were not listed yet. The grants follow with the next sync.
    pub fn add_tool_roots(&self, roots: &[String]) -> Result<Vec<String>> {
        let mut added = Vec::new();
        self.update_settings_file(|object| {
            let list = string_list(object, "toolRoots")?;
            for root in roots {
                let path = windows::expand_home(root, &self.paths.home);
                let known = list.iter().chain(added.iter()).any(|existing: &String| {
                    same_path(&windows::expand_home(existing, &self.paths.home), &path)
                });
                if !known {
                    added.push(root.clone());
                }
            }
            let mut values = list.into_iter().map(Value::String).collect::<Vec<_>>();
            values.extend(added.iter().cloned().map(Value::String));
            object.insert("toolRoots".to_owned(), Value::Array(values));
            Ok(())
        })?;
        Ok(added)
    }

    /// Trusts the Git repository that contains `directory` for sandboxed
    /// Git: its root is added to `gitTrustedFolders` in `sandbox.json`, and
    /// sandboxed commands in it get the root and the repositories below it
    /// as `safe.directory`. Returns the repository root.
    pub fn trust_git_folder(&self, directory: &Path) -> Result<PathBuf> {
        let directory = dunce::canonicalize(directory)
            .with_context(|| format!("resolve {}", directory.display()))?;
        let root = windows::git_worktree_root(&directory)
            .with_context(|| format!("{} is not inside a Git repository", directory.display()))?;
        self.update_settings_file(|object| {
            let list = string_list(object, "gitTrustedFolders")?;
            if !list
                .iter()
                .any(|folder| same_path(Path::new(folder), &root))
            {
                let mut values = list.into_iter().map(Value::String).collect::<Vec<_>>();
                values.push(Value::String(root.to_string_lossy().into_owned()));
                object.insert("gitTrustedFolders".to_owned(), Value::Array(values));
            }
            Ok(())
        })?;
        Ok(root)
    }

    /// Edits `sandbox.json` as JSON, so fields this version does not know
    /// are kept, and replaces it in one step.
    fn update_settings_file(
        &self,
        edit: impl FnOnce(&mut Map<String, Value>) -> Result<()>,
    ) -> Result<()> {
        let path = &self.settings_file;
        let mut object = match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<Value>(&text)
                .with_context(|| format!("invalid sandbox settings in {}", path.display()))?
            {
                Value::Object(object) => object,
                _ => bail!("{} must hold a JSON object", path.display()),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", path.display()));
            }
        };
        edit(&mut object)?;
        let directory = path
            .parent()
            .context("the sandbox settings file has no folder")?;
        std::fs::create_dir_all(directory)
            .with_context(|| format!("create {}", directory.display()))?;
        let mut staged = tempfile::NamedTempFile::new_in(directory)
            .with_context(|| format!("create a temporary file in {}", directory.display()))?;
        std::io::Write::write_all(
            &mut staged,
            format!(
                "{}\n",
                serde_json::to_string_pretty(&Value::Object(object))?
            )
            .as_bytes(),
        )
        .with_context(|| format!("write {}", path.display()))?;
        staged
            .persist(path)
            .with_context(|| format!("replace {}", path.display()))?;
        Ok(())
    }
}

/// The strings of the array `key` in `object`; a missing key is empty.
fn string_list(object: &Map<String, Value>, key: &str) -> Result<Vec<String>> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(values)) => Ok(values
            .iter()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect()),
        Some(_) => bail!("\"{key}\" in sandbox.json must be an array of strings"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admin_in(dir: &Path, settings: &str) -> SandboxAdmin {
        let paths = SandboxPaths {
            config_file: dir.join("sandbox.json"),
            legacy_config_file: dir.join("agent").join("sandbox.json"),
            agent_dir: dir.join("agent"),
            home: dir.to_path_buf(),
        };
        std::fs::write(&paths.config_file, settings).unwrap();
        let (settings, settings_file) = SandboxSettings::load_from_paths(&paths).unwrap();
        SandboxAdmin {
            settings,
            settings_file,
            paths,
            overrides: Overrides::default(),
            exe_dir: None,
        }
    }

    #[test]
    fn operations_round_trip_through_their_names() {
        for operation in [
            InstallOperation::Install,
            InstallOperation::Reinstall,
            InstallOperation::Upgrade,
        ] {
            assert_eq!(InstallOperation::parse(operation.as_str()), Some(operation));
        }
        assert_eq!(InstallOperation::parse("uninstall"), None);
    }

    #[test]
    fn environment_overrides_ignore_empty_values() {
        let overrides = Overrides::from_vars(|name| match name {
            "VANORA_SANDBOX_SERVICE" => Some("Custom".into()),
            "VANORA_SANDBOX_BIN_DIR" => Some("   ".into()),
            _ => None,
        });
        assert_eq!(overrides.service.as_deref(), Some("Custom"));
        assert_eq!(overrides.bin_dir, None);
    }

    #[test]
    fn settings_choose_the_service_and_fall_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let admin = admin_in(dir.path(), "{}");
        assert_eq!(admin.service_name(), windows::DEFAULT_SERVICE_NAME);
        assert_eq!(admin.pipe_name(), windows::DEFAULT_PIPE_NAME);
        assert_eq!(
            admin.install_root(),
            PathBuf::from(windows::DEFAULT_INSTALL_ROOT)
        );
        let admin = admin_in(
            dir.path(),
            r#"{"serviceName":"Svc","pipeName":"\\\\.\\pipe\\p","installRoot":"D:\\Install"}"#,
        );
        assert_eq!(admin.service_name(), "Svc");
        assert_eq!(admin.pipe_name(), r"\\.\pipe\p");
        assert_eq!(admin.install_root(), PathBuf::from(r"D:\Install"));
    }

    #[test]
    fn the_programs_come_from_the_bin_dir_override_or_next_to_vanora() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut admin = admin_in(dir.path(), "{}");
        assert!(admin.complete_programs_dir().is_err());

        let next_to_vanora = dir.path().join("vanora");
        std::fs::create_dir_all(&next_to_vanora)?;
        admin.exe_dir = Some(next_to_vanora.clone());
        let error = admin.complete_programs_dir().unwrap_err().to_string();
        assert!(error.contains("sandbox-broker.exe"), "{error}");
        for program in WINDOWS_PROGRAMS {
            std::fs::write(next_to_vanora.join(program), program)?;
        }
        assert_eq!(admin.complete_programs_dir()?, next_to_vanora);

        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere)?;
        std::fs::write(elsewhere.join(WINDOWS_BROKER), b"broker")?;
        admin.overrides.bin_dir = Some(elsewhere);
        let error = admin.complete_programs_dir().unwrap_err().to_string();
        assert!(error.contains("incomplete"), "{error}");
        Ok(())
    }

    #[test]
    fn tool_roots_are_added_once_and_other_settings_are_kept() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let admin = admin_in(
            dir.path(),
            r#"{"mode":"read-only","toolRoots":["~/.cargo/bin"],"futureField":7}"#,
        );
        let added = admin.add_tool_roots(&[
            "~/.cargo/bin".to_owned(),
            dir.path().join("scoop").to_string_lossy().into_owned(),
        ])?;
        assert_eq!(added, [dir.path().join("scoop").to_string_lossy()]);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(admin.settings_file())?)?;
        assert_eq!(saved["mode"], "read-only");
        assert_eq!(saved["futureField"], 7);
        assert_eq!(saved["toolRoots"].as_array().map(Vec::len), Some(2));
        Ok(())
    }

    #[test]
    fn git_trust_records_the_repository_root_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let admin = admin_in(dir.path(), "{}");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git"))?;
        std::fs::create_dir_all(repo.join("src"))?;
        let root = admin.trust_git_folder(&repo.join("src"))?;
        assert!(same_path(&root, &dunce::canonicalize(&repo)?), "{root:?}");
        admin.trust_git_folder(&repo)?;
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(admin.settings_file())?)?;
        assert_eq!(saved["gitTrustedFolders"].as_array().map(Vec::len), Some(1));

        let outside = dir.path().join("plain");
        std::fs::create_dir_all(&outside)?;
        assert!(admin.trust_git_folder(&outside).is_err());
        Ok(())
    }

    #[test]
    fn a_settings_file_that_is_not_an_object_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let admin = admin_in(dir.path(), "{}");
        std::fs::write(admin.settings_file(), "[1,2]").unwrap();
        assert!(admin.add_tool_roots(&["x".to_owned()]).is_err());
        assert_eq!(
            std::fs::read_to_string(admin.settings_file()).unwrap(),
            "[1,2]"
        );
    }

    fn status_with(problem: Option<Problem>) -> SandboxStatus {
        SandboxStatus {
            target: Some("win32-x64"),
            workspace: PathBuf::from("workspace"),
            settings_file: PathBuf::from(r"C:\Users\me\.vanora\sandbox.json"),
            enabled: true,
            mode: SandboxMode::WorkspaceWrite,
            network_request: agent_sandbox::NetworkMode::Offline,
            network_confinement_required: false,
            programs_path: Some(PathBuf::from(r"C:\vanora")),
            programs: RuntimeStatus::Installed,
            service: Some(("Svc".to_owned(), ServiceState::Running)),
            features: vec!["read-only".to_owned()],
            tool_roots: vec!["a|b".to_owned()],
            git_trusted_folders: Vec::new(),
            git_safe_directories: Vec::new(),
            problem,
        }
    }

    #[test]
    fn sandbox_status_reports_say_what_fixes_the_sandbox() {
        let ready = status_with(None);
        assert!(ready.is_ready());
        assert_eq!(
            ready.headline(),
            "Sandbox available (configured mode: workspace-write)"
        );
        let report = ready.report("/sandbox");
        assert_eq!(report.headline, ready.headline());
        let markdown = report.markdown;
        assert!(markdown.contains("| Workspace | `workspace` |"));
        assert!(markdown.contains("`/permissions`"));
        assert!(
            markdown.contains("| Service | `Svc` · running |"),
            "{markdown}"
        );
        assert!(markdown.contains("a\\|b"), "{markdown}");
        assert!(
            markdown.contains("Host sandbox checks passed"),
            "{markdown}"
        );

        let mut missing = status_with(Some(Problem::new(
            "sandbox service Svc is not installed",
            Some(Repair::Install),
        )));
        assert!(!missing.is_ready());
        let text = missing.to_text("vanora sandbox");
        assert!(
            text.contains("Run `vanora sandbox install` to fix it."),
            "{text}"
        );
        assert!(missing.headline().starts_with("Sandbox unavailable"));
        assert!(
            text.contains("may fall back to unconfined execution"),
            "{text}"
        );

        // Legacy offline and explicit offline have the same network request,
        // but only the explicit mode forbids fallback if the sandbox fails.
        missing.network_confinement_required = true;
        let text = missing.to_text("vanora sandbox");
        assert!(!text.contains("may fall back"), "{text}");
        assert!(text.contains("shell commands are refused"), "{text}");
        assert!(missing.headline().contains("shell commands refused"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_status_and_executor_reject_a_missing_or_non_executable_runner() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut admin = admin_in(directory.path(), "{}");
        let runner = directory.path().join("linux-sandbox-runner");
        admin.settings.runner_path = Some(runner.clone());

        for message in ["not usable", "not executable"] {
            let status = admin.status(directory.path()).await;
            assert!(!status.is_ready());
            let problem = status.problem.expect("the runner failed preflight");
            assert!(problem.reason.contains(message), "{problem:?}");

            let config = SandboxExecutorConfig::from_settings(
                directory.path().to_owned(),
                admin.settings.clone(),
                &admin.overrides,
            );
            let error = super::super::SandboxCommandExecutor::with_config(config)
                .expect_err("the same runner must fail executor construction");
            assert!(format!("{error:#}").ends_with(&problem.reason), "{error:#}");
            std::fs::write(&runner, b"runner")?;
        }
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn status_on_this_machine_names_a_missing_service_and_its_repair() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut admin = admin_in(
            dir.path(),
            r#"{"serviceName":"VanoraSandboxServiceThatDoesNotExist"}"#,
        );
        let programs = dir.path().join("programs");
        std::fs::create_dir_all(&programs)?;
        for program in WINDOWS_PROGRAMS {
            std::fs::write(programs.join(program), program)?;
        }
        admin.overrides.bin_dir = Some(programs);
        let status = admin.status(dir.path()).await;
        assert_eq!(
            status.service.as_ref().map(|(_, state)| state),
            Some(&ServiceState::NotInstalled)
        );
        assert_eq!(
            status.problem.as_ref().and_then(|problem| problem.repair),
            Some(Repair::Install)
        );
        assert_eq!(status.programs, RuntimeStatus::Installed);
        Ok(())
    }

    #[test]
    fn tool_root_changes_are_summarised_only_when_something_changed() {
        assert_eq!(tool_root_changes(&ToolRootSync::default()), None);
        assert_eq!(
            tool_root_changes(&ToolRootSync {
                granted: vec!["a".to_owned(), "b".to_owned()],
                revoked: vec!["c".to_owned()],
            })
            .as_deref(),
            Some("Sandbox tool roots updated: granted 2, revoked 1.")
        );
    }
}
