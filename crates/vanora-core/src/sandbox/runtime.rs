//! Host settings overrides shared by sandbox execution and administration.

use std::{ffi::OsString, path::PathBuf};

use super::{SandboxSettings, windows::DEFAULT_PIPE_NAME};

/// Environment overrides shared by provisioning, status, and command execution.
#[derive(Clone, Debug, Default)]
pub(super) struct Overrides {
    pub(super) install_root: Option<PathBuf>,
    pub(super) pipe: Option<String>,
    pub(super) service: Option<String>,
    pub(super) runner: Option<PathBuf>,
}

impl Overrides {
    pub(super) fn from_environment() -> Self {
        Self::from_vars(|name| std::env::var_os(name))
    }

    pub(super) fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Self {
        let text = |name: &str| {
            var(name)
                .and_then(|value| value.into_string().ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let path = |name: &str| text(name).map(PathBuf::from);
        Self {
            install_root: path("VANORA_SANDBOX_INSTALL_ROOT"),
            pipe: text("VANORA_SANDBOX_PIPE"),
            service: text("VANORA_SANDBOX_SERVICE"),
            runner: var("VANORA_SANDBOX_RUNNER")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
        }
    }

    pub(super) fn pipe_name(&self, settings: &SandboxSettings) -> String {
        self.pipe_override(settings)
            .unwrap_or_else(|| DEFAULT_PIPE_NAME.to_owned())
    }

    pub(super) fn pipe_override(&self, settings: &SandboxSettings) -> Option<String> {
        self.pipe.as_ref().or(settings.pipe_name.as_ref()).cloned()
    }

    pub(super) fn runner_override(&self, settings: &SandboxSettings) -> Option<PathBuf> {
        self.runner
            .as_ref()
            .or(settings.runner_path.as_ref())
            .cloned()
    }
}

/// The sandbox distribution name of this platform, if supported.
pub(crate) fn current_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("win32-x64"),
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("linux", "loongarch64") => Some("linux-loongarch64"),
        ("linux", "riscv64") => Some("linux-riscv64"),
        _ => None,
    }
}
