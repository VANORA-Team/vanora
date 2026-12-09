//! Host settings overrides shared by sandbox execution and administration.

use std::{ffi::OsString, path::PathBuf};

use super::SandboxSettings;

/// The runner override shared by status and command execution.
#[derive(Clone, Debug, Default)]
pub(super) struct Overrides {
    pub(super) runner: Option<PathBuf>,
}

impl Overrides {
    pub(super) fn from_environment() -> Self {
        Self::from_vars(|name| std::env::var_os(name))
    }

    pub(super) fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Self {
        Self {
            runner: var("VANORA_SANDBOX_RUNNER")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
        }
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
