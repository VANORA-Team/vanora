//! The Windows sandbox's service-side programs on disk.
//!
//! `vanora` talks to the broker service in-process through `agent-sandbox`.
//! The service itself runs three programs that ship next to `vanora.exe`,
//! built from the same vendored crate as that client, so their protocols
//! always match it: the broker (the service), the runner (one per workload,
//! as the sandbox account) and the provisioner (install, upgrade, removal and
//! tool-root grants). Nothing is downloaded.

use std::path::{Path, PathBuf};

pub(crate) const WINDOWS_BROKER: &str = "sandbox-broker.exe";
pub(crate) const WINDOWS_RUNNER: &str = "sandbox-runner.exe";
pub(crate) const WINDOWS_PROVISIONER: &str = "sandbox-provisioner.exe";
/// Every program the Windows service needs.
pub(crate) const WINDOWS_PROGRAMS: [&str; 3] =
    [WINDOWS_BROKER, WINDOWS_RUNNER, WINDOWS_PROVISIONER];

/// The artifact name of this platform (`win32-x64`, `linux-x64`,
/// `linux-arm64`), or `None` where the sandbox has no backend.
pub(crate) fn current_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("win32-x64"),
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        _ => None,
    }
}

/// Whether the sandbox's programs are present.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeStatus {
    Installed,
    Missing,
    /// Some programs are missing or empty: which, and where.
    Incomplete(String),
}

/// The status of `programs` in `folder`. Each must be a non-empty file.
pub(crate) fn programs_status(folder: Option<&Path>, programs: &[&str]) -> RuntimeStatus {
    let Some(folder) = folder else {
        return RuntimeStatus::Missing;
    };
    let absent = programs
        .iter()
        .filter(|name| {
            std::fs::metadata(folder.join(name))
                .map(|metadata| !metadata.is_file() || metadata.len() == 0)
                .unwrap_or(true)
        })
        .copied()
        .collect::<Vec<_>>();
    if absent.len() == programs.len() {
        RuntimeStatus::Missing
    } else if absent.is_empty() {
        RuntimeStatus::Installed
    } else {
        RuntimeStatus::Incomplete(format!(
            "{} missing from {}",
            absent.join(" and "),
            folder.display()
        ))
    }
}

/// `name` in `folder`.
pub(crate) fn program(folder: &Path, name: &str) -> PathBuf {
    folder.join(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_missing_incomplete_or_installed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        assert_eq!(
            programs_status(None, &WINDOWS_PROGRAMS),
            RuntimeStatus::Missing
        );
        assert_eq!(
            programs_status(Some(dir.path()), &WINDOWS_PROGRAMS),
            RuntimeStatus::Missing
        );
        std::fs::write(dir.path().join(WINDOWS_BROKER), b"broker")?;
        // An empty file is as good as missing.
        std::fs::write(dir.path().join(WINDOWS_RUNNER), b"")?;
        let status = programs_status(Some(dir.path()), &WINDOWS_PROGRAMS);
        assert!(
            matches!(&status, RuntimeStatus::Incomplete(reason)
                if reason.contains(WINDOWS_RUNNER) && reason.contains(WINDOWS_PROVISIONER)),
            "{status:?}"
        );
        std::fs::write(dir.path().join(WINDOWS_RUNNER), b"runner")?;
        std::fs::write(dir.path().join(WINDOWS_PROVISIONER), b"provisioner")?;
        assert_eq!(
            programs_status(Some(dir.path()), &WINDOWS_PROGRAMS),
            RuntimeStatus::Installed
        );
        Ok(())
    }
}
