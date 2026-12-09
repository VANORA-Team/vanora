//! Host sandbox readiness for the CLI, TUI and remote clients.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result};

use super::{
    MACOS_SANDBOX_DISABLED, MACOS_SANDBOX_DISABLED_MESSAGE, SandboxExecutorConfig, SandboxPaths,
    SandboxSettings, linux_runtime,
    runtime::{self, Overrides},
};
use crate::runtime::permissions::SandboxMode;

const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Why the sandbox cannot run commands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Problem {
    pub reason: String,
}

impl Problem {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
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
    /// Whether the current executable carries built-in sandbox dispatch.
    pub runtime_builtin: bool,
    /// Features reported by the local sandbox backend.
    pub features: Vec<String>,
    pub tool_roots: Vec<String>,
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
            return format!(
                "Sandbox unavailable; shell commands refused with these defaults: {}",
                problem.reason
            );
        }
        if !self.enabled {
            if MACOS_SANDBOX_DISABLED {
                return "Sandbox off on macOS (temporarily disabled)".to_owned();
            }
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
            (
                "Runtime",
                if self.runtime_builtin {
                    "built-in"
                } else {
                    "external"
                }
                .to_owned(),
            ),
        ];
        if !self.features.is_empty() {
            rows.push(("Features", self.features.join(", ")));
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
        rows
    }

    fn verdict(&self) -> String {
        if let Some(problem) = &self.problem {
            let mut verdict = format!("Unavailable: {}.", problem.reason);
            verdict.push_str(
                " With these defaults, shell commands are refused rather than run unconfined.",
            );
            return verdict;
        }
        if MACOS_SANDBOX_DISABLED && !self.enabled {
            return format!(
                "{MACOS_SANDBOX_DISABLED_MESSAGE}. Full-access shell commands use the local executor."
            );
        }
        if !self.enabled || self.mode == SandboxMode::DangerFullAccess {
            return "The host sandbox default is off; it does not confine shell commands or their network access.".to_owned();
        }
        "Host sandbox checks passed for the configured mode.".to_owned()
    }

    /// The status as a Markdown table.
    pub fn to_markdown(&self) -> String {
        let mut markdown = String::from(
            "### Sandbox\n\nHost configuration and readiness for this workspace. `/permissions` shows the session’s active sandbox mode and approval policy.\n\n| | |\n| --- | --- |\n",
        );
        for (name, value) in self.rows() {
            markdown.push_str(&format!("| {name} | {} |\n", markdown_cell(&value)));
        }
        markdown.push_str(&format!("\n**{}**\n", markdown_cell(&self.verdict())));
        markdown
    }

    /// Build the shared terminal UI report on the machine that performed the checks.
    pub fn report(&self) -> crate::protocol::SandboxHostStatus {
        crate::protocol::SandboxHostStatus {
            markdown: self.to_markdown(),
            headline: self.headline(),
        }
    }

    /// The status as plain lines for a terminal.
    pub fn to_text(&self) -> String {
        let mut text = String::new();
        for (name, value) in self.rows() {
            text.push_str(&format!("{name:<20} {}\n", value.replace('`', "")));
        }
        text.push('\n');
        text.push_str(&self.verdict());
        text.push('\n');
        text
    }
}

#[derive(Clone, Debug)]
pub struct SandboxAdmin {
    settings: SandboxSettings,
    settings_file: PathBuf,
    overrides: Overrides,
}

impl SandboxAdmin {
    pub fn from_environment() -> Result<Self> {
        let paths = SandboxPaths::from_environment()?;
        if MACOS_SANDBOX_DISABLED {
            return Ok(Self {
                settings: SandboxSettings {
                    enabled: false,
                    mode: SandboxMode::DangerFullAccess,
                    ..SandboxSettings::default()
                },
                settings_file: paths.config_file.clone(),
                overrides: Overrides::default(),
            });
        }
        let (settings, settings_file) = SandboxSettings::load_from_paths(&paths)?;
        Ok(Self {
            settings,
            settings_file,
            overrides: Overrides::from_environment(),
        })
    }

    pub fn settings(&self) -> &SandboxSettings {
        &self.settings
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
            runtime_builtin: cfg!(windows) || linux_runtime::has_builtin_linux_runner(),
            features: Vec::new(),
            tool_roots: self.settings.tool_roots.clone(),
            problem: None,
        };
        if status.mode == SandboxMode::DangerFullAccess {
            status.problem = None;
        } else if let Err(error) = self
            .settings
            .validate_network_configuration()
            .and_then(|()| {
                self.settings
                    .validate_settings_location(&self.settings_file, workspace)
            })
        {
            status.problem = Some(Problem::new(format!("{error:#}")));
        } else if !status.enabled {
            status.problem = None;
        } else if status.problem.is_none() {
            match self.probe(workspace).await {
                Ok(true) => {
                    status.features.push("read-only".to_owned());
                    if cfg!(windows) {
                        status.features.push("AppContainer".to_owned());
                    }
                }
                Ok(false) if status.mode == SandboxMode::ReadOnly => {
                    status.problem =
                        Some(Problem::new("the sandbox does not support read-only mode"));
                }
                Ok(false) => {}
                Err(error) => status.problem = Some(Problem::new(format!("{error:#}"))),
            }
        }
        status
    }

    async fn probe(&self, workspace: &Path) -> Result<bool> {
        let config = SandboxExecutorConfig::from_settings(
            std::path::absolute(workspace).context("resolve sandbox workspace")?,
            self.settings.clone(),
            self.settings_file.clone(),
            &self.overrides,
            false,
        );
        let mode = self.settings.mode;
        tokio::time::timeout(
            PROBE_TIMEOUT,
            tokio::task::spawn_blocking(move || config.probe_sandbox(mode)),
        )
        .await
        .context("sandbox readiness check timed out")?
        .context("sandbox probe task failed")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(windows, target_os = "linux"))]
    fn admin_in(dir: &Path, settings: &str) -> SandboxAdmin {
        let paths = SandboxPaths {
            config_file: dir.join("sandbox.json"),
            legacy_config_file: dir.join("agent").join("sandbox.json"),
        };
        std::fs::write(&paths.config_file, settings).unwrap();
        let (settings, settings_file) = SandboxSettings::load_from_paths(&paths).unwrap();
        SandboxAdmin {
            settings,
            settings_file,
            overrides: Overrides::default(),
        }
    }

    fn status_with(problem: Option<Problem>) -> SandboxStatus {
        SandboxStatus {
            target: Some("win32-x64"),
            workspace: PathBuf::from("workspace"),
            settings_file: PathBuf::from(r"C:\Users\me\.vanora\sandbox.json"),
            enabled: true,
            mode: SandboxMode::WorkspaceWrite,
            network_request: agent_sandbox::NetworkMode::Offline,
            runtime_builtin: true,
            features: vec!["read-only".to_owned()],
            tool_roots: vec!["a|b".to_owned()],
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
        let report = ready.report();
        assert_eq!(report.headline, ready.headline());
        let markdown = report.markdown;
        assert!(markdown.contains("| Workspace | `workspace` |"));
        assert!(markdown.contains("`/permissions`"));
        assert!(markdown.contains("| Features | read-only |"), "{markdown}");
        assert!(markdown.contains("| Runtime | built-in |"), "{markdown}");
        assert!(markdown.contains("a\\|b"), "{markdown}");
        assert!(
            markdown.contains("Host sandbox checks passed"),
            "{markdown}"
        );

        let missing = status_with(Some(Problem::new("sandbox probe failed")));
        assert!(!missing.is_ready());
        let text = missing.to_text();
        assert!(text.contains("sandbox probe failed"), "{text}");
        assert!(text.contains("shell commands are refused"), "{text}");
        assert!(missing.headline().contains("shell commands refused"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_status_and_executor_reject_a_missing_or_non_executable_runner() -> Result<()> {
        if linux_runtime::has_builtin_linux_runner() {
            return Ok(());
        }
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
                admin.settings_file.clone(),
                &admin.overrides,
                false,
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
    async fn windows_status_probes_app_container_without_a_service() -> Result<()> {
        let home = std::env::var_os("USERPROFILE").context("missing USERPROFILE")?;
        let dir = tempfile::tempdir_in(home)?;
        let admin = admin_in(dir.path(), "{}");
        let status = admin.status(dir.path()).await;
        assert!(status.is_ready(), "{:?}", status.problem);
        assert!(
            status
                .features
                .iter()
                .any(|feature| feature == "AppContainer")
        );
        assert!(status.runtime_builtin);
        Ok(())
    }
}
