//! Host sandbox readiness for the CLI, TUI and remote clients.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result};
use serde_json::Value;

use super::{
    OS_SANDBOX_DISABLED, OS_SANDBOX_DISABLED_MESSAGE, SandboxExecutorConfig, SandboxPaths,
    SandboxSettings, resources::SandboxAuthority,
};
use crate::runtime::{permissions::SandboxMode, tool_shell::os_display_name};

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
    /// Present only after a successful probe of the configured sandbox.
    pub capabilities: Option<Value>,
    pub tool_roots: Vec<String>,
    pub platform_read_roots: Vec<String>,
    pub problem: Option<Problem>,
}

fn markdown_cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn code(text: &str) -> String {
    format!("`{}`", text.replace('`', "'"))
}

fn enabled_features(flags: &Value) -> Vec<String> {
    flags
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, value)| value.as_bool() == Some(true))
        .map(|(name, _)| name.clone())
        .collect()
}

fn capability_rows(capabilities: &Value) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    if let Some(version) = capabilities["policyVersion"].as_str() {
        rows.push(("Policy version", version.to_owned()));
    }
    let effective = &capabilities["effective"];
    if let Some(mode) = effective["mode"].as_str() {
        rows.push(("Effective mode", mode.to_owned()));
    }
    if let Some(network) = effective["network"].as_str() {
        rows.push(("Effective network", network.to_owned()));
    }
    if let Some(count) = effective["toolRootCount"].as_u64() {
        rows.push(("Active tool roots", count.to_string()));
    }
    for (field, label) in [
        ("readRootCount", "Granted read roots"),
        ("writeRootCount", "Granted write roots"),
        ("domainCount", "Granted proxy destinations"),
    ] {
        if let Some(count) = effective[field].as_u64().filter(|count| *count > 0) {
            rows.push((label, count.to_string()));
        }
    }
    for (field, label) in [
        ("allowed", "Allowed by host"),
        ("requestable", "Requestable"),
    ] {
        if !capabilities[field].is_object() {
            continue;
        }
        let requested = enabled_features(&capabilities[field]);
        rows.push((
            label,
            if requested.is_empty() {
                "none".to_owned()
            } else {
                requested.join(", ")
            },
        ));
    }
    if let Some(limitations) = capabilities["limitations"].as_array() {
        let text = limitations
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        if !text.is_empty() {
            rows.push(("Limitations", text));
        }
    }
    rows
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
            if cfg!(target_os = "android") {
                return "Sandbox off on Android (app isolation only)".to_owned();
            }
            return "Sandbox off (unconfined)".to_owned();
        }
        if self.mode == SandboxMode::DangerFullAccess {
            return "Sandbox off (danger-full-access, unconfined)".to_owned();
        }
        format!("Sandbox available (configured mode: {})", self.mode)
    }

    fn rows(&self) -> Vec<(&'static str, String)> {
        let platform = os_display_name(std::env::consts::OS);
        let mut rows = vec![
            (
                "Platform",
                match self.target {
                    Some(target) => format!("{platform} ({target})"),
                    None => platform.to_owned(),
                },
            ),
            ("Backend", agent_sandbox::backend_name().to_owned()),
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
            ("Runtime", agent_sandbox::runtime_description().to_owned()),
        ];
        if !self.features.is_empty() {
            rows.push(("Supported", self.features.join(", ")));
        }
        if let Some(capabilities) = &self.capabilities {
            rows.extend(capability_rows(capabilities));
        }
        if !self.platform_read_roots.is_empty() {
            rows.push((
                "Platform read roots",
                self.platform_read_roots
                    .iter()
                    .map(|root| code(root))
                    .collect::<Vec<_>>()
                    .join(", "),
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
        if OS_SANDBOX_DISABLED && !self.enabled {
            return format!(
                "{OS_SANDBOX_DISABLED_MESSAGE}. Full-access shell commands use the local executor."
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
            capabilities: self.capabilities.clone(),
        }
    }

    /// An attached session can use a different policy from the host defaults.
    pub fn session_report(&self, session: Option<&Value>) -> crate::protocol::SandboxHostStatus {
        let mut report = self.report();
        if let Some(capabilities) = session {
            report
                .markdown
                .push_str("\n### Active session\n\n| | |\n| --- | --- |\n");
            for (name, value) in capability_rows(capabilities) {
                report
                    .markdown
                    .push_str(&format!("| {name} | {} |\n", markdown_cell(&value)));
            }
        }
        report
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
}

impl SandboxAdmin {
    pub fn from_environment() -> Result<Self> {
        let paths = SandboxPaths::from_environment()?;
        if OS_SANDBOX_DISABLED {
            return Ok(Self {
                settings: SandboxSettings {
                    enabled: false,
                    mode: SandboxMode::DangerFullAccess,
                    ..SandboxSettings::default()
                },
                settings_file: paths.config_file.clone(),
            });
        }
        let (settings, settings_file) = SandboxSettings::load_from_paths(&paths)?;
        Ok(Self {
            settings,
            settings_file,
        })
    }

    pub fn settings(&self) -> &SandboxSettings {
        &self.settings
    }

    /// The sandbox's state for commands run in `workspace`.
    pub async fn status(&self, workspace: &Path) -> SandboxStatus {
        let mut status = SandboxStatus {
            target: agent_sandbox::distribution_target(),
            workspace: workspace.to_path_buf(),
            settings_file: self.settings_file.clone(),
            enabled: self.settings.enabled,
            mode: self.settings.mode,
            network_request: self.settings.requested_network(),
            runtime_builtin: agent_sandbox::runtime_builtin(),
            features: Vec::new(),
            capabilities: None,
            tool_roots: self.settings.tool_roots.clone(),
            platform_read_roots: Vec::new(),
            problem: None,
        };
        if status.mode == SandboxMode::DangerFullAccess {
            status.problem =
                super::resources::check_local_policy(workspace, Some(&self.settings_file))
                    .err()
                    .map(|error| Problem::new(format!("{error:#}")));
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
            status.problem =
                super::resources::check_local_policy(workspace, Some(&self.settings_file))
                    .err()
                    .map(|error| Problem::new(format!("{error:#}")));
        } else if status.problem.is_none() {
            match self.probe(workspace).await {
                Ok(authority) => {
                    #[cfg(windows)]
                    {
                        status.platform_read_roots = authority
                            .resources
                            .read_roots
                            .iter()
                            .map(|root| root.display().to_string())
                            .collect();
                        status.tool_roots = authority
                            .resources
                            .tool_roots
                            .iter()
                            .map(|root| root.display().to_string())
                            .collect();
                    }
                    let capabilities = authority.host_capabilities();
                    status.features = enabled_features(&capabilities["supported"]);
                    status.capabilities = Some(capabilities);
                }
                Err(error) => status.problem = Some(Problem::new(format!("{error:#}"))),
            }
        }
        status
    }

    async fn probe(&self, workspace: &Path) -> Result<SandboxAuthority> {
        let config = SandboxExecutorConfig::from_settings(
            std::path::absolute(workspace).context("resolve sandbox workspace")?,
            self.settings.clone(),
            self.settings_file.clone(),
            false,
        );
        let mode = self.settings.mode;
        tokio::time::timeout(
            PROBE_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let mut authority = SandboxAuthority::resolve(config)?;
                authority.probe(mode)?;
                Ok(authority)
            }),
        )
        .await
        .context("sandbox readiness check timed out")?
        .context("sandbox probe task failed")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn status_and_executor_reject_invalid_tool_roots() -> Result<()> {
        if OS_SANDBOX_DISABLED {
            return Ok(());
        }
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        let admin = SandboxAdmin {
            settings_file: directory.path().join("sandbox.json"),
            settings: SandboxSettings {
                tool_roots: vec!["relative".into()],
                ..Default::default()
            },
        };
        let status = admin.status(&workspace).await;
        assert!(!status.is_ready());
        assert!(status.report().capabilities.is_none());
        let config = SandboxExecutorConfig::from_settings(
            workspace,
            admin.settings,
            admin.settings_file,
            false,
        );
        let error = super::super::SandboxCommandExecutor::with_config(config).unwrap_err();
        assert_eq!(format!("{error:#}"), status.problem.unwrap().reason);
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_mxc_status_probes_process_container() -> Result<()> {
        let dir =
            tempfile::tempdir_in(std::env::var_os("USERPROFILE").context("missing USERPROFILE")?)?;
        let admin = SandboxAdmin {
            settings: SandboxSettings::default(),
            settings_file: dir.path().join("sandbox.json"),
        };
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace)?;
        let support = agent_sandbox::Sandbox::probe(&agent_sandbox::SandboxConfig::new(&workspace));
        let status = admin.status(&workspace).await;
        if let Err(error) = support {
            assert_eq!(
                error.stage,
                agent_sandbox::HostErrorStage::BackendUnavailable
            );
            assert!(!status.is_ready());
            let problem = status.problem.context("expected MXC probe error")?;
            assert!(problem.reason.contains(&error.message), "{problem:?}");
            return Ok(());
        }
        assert!(status.is_ready(), "{:?}", status.problem);
        let capabilities = status
            .report()
            .capabilities
            .context("missing probe capabilities")?;
        assert_eq!(capabilities["backend"], agent_sandbox::backend_name());
        assert_eq!(capabilities["supported"]["domains"], false);
        let system = std::env::var("SystemRoot")?;
        assert!(
            status
                .platform_read_roots
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&system))
        );

        // A host can opt out of discovery without disabling MXC.
        std::fs::write(
            dir.path().join("sandbox-policy.json"),
            r#"{"readRoots":[]}"#,
        )?;
        let restricted = admin.status(&workspace).await;
        assert!(restricted.is_ready(), "{:?}", restricted.problem);
        assert!(restricted.platform_read_roots.is_empty());
        assert!(restricted.tool_roots.is_empty());
        Ok(())
    }
}
