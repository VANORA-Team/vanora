//! Discovery file for the user-level Vanora daemon.
//!
//! `vanora daemon start` runs `vanora serve` as a detached background process so
//! goal continuation keeps running after the TUI exits. The server publishes
//! its URL, owner token, and PID in this file; `vanora daemon` and the TUI read
//! it back. The file holds the owner bearer token, so it is created with `0600`
//! on Unix and replaced atomically.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Environment variable that overrides the discovery file location.
pub const DAEMON_FILE_ENV: &str = "VANORA_DAEMON_FILE";

/// A running daemon's HTTP endpoint and owner credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonEndpoint {
    /// Base URL such as `http://127.0.0.1:41234`.
    pub url: String,
    /// Owner bearer token for that server.
    pub token: String,
    /// Process ID that published the file.
    pub pid: u32,
}

/// The discovery file: `VANORA_DAEMON_FILE`, else `~/.vanora/daemon.json`.
pub fn daemon_file_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os(DAEMON_FILE_ENV).filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .context("cannot locate the home directory for the Vanora daemon file")?;
    Ok(PathBuf::from(home).join(".vanora").join("daemon.json"))
}

/// Reads a published endpoint, or `None` when nothing has been published.
pub fn read_daemon_endpoint(path: &Path) -> Result<Option<DaemonEndpoint>> {
    let contents = match std::fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read Vanora daemon file {}", path.display()));
        }
    };
    let endpoint = serde_json::from_slice(&contents)
        .with_context(|| format!("parse Vanora daemon file {}", path.display()))?;
    Ok(Some(endpoint))
}

/// Publishes an endpoint, replacing any previous file atomically.
pub fn write_daemon_endpoint(path: &Path, endpoint: &DaemonEndpoint) -> Result<()> {
    let serialized = serde_json::to_vec_pretty(endpoint).context("serialize Vanora daemon file")?;
    let parent = path
        .parent()
        .context("Vanora daemon file has no parent directory")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create Vanora daemon directory {}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Vanora daemon file has an invalid file name")?;

    let mut temporary_path = PathBuf::new();
    let mut staged = None;
    for _ in 0..16 {
        temporary_path = parent.join(format!(".{file_name}.vanora-{}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temporary_path) {
            Ok(created) => {
                staged = Some(created);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "create temporary Vanora daemon file {}",
                        temporary_path.display()
                    )
                });
            }
        }
    }
    let mut staged = staged.context("could not allocate a Vanora daemon file")?;
    let write_result = staged
        .write_all(&serialized)
        .and_then(|()| staged.sync_all())
        .with_context(|| format!("write Vanora daemon file {}", temporary_path.display()));
    drop(staged);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temporary_path, path) {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(error)
            .with_context(|| format!("replace Vanora daemon file {}", path.display()));
    }
    Ok(())
}

/// Removes the discovery file; a missing file is not an error.
pub fn remove_daemon_endpoint(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("remove Vanora daemon file {}", path.display()))
        }
    }
}

/// Whether `pid` still identifies a running process.
///
/// Unix checks without signaling. Other platforms report `true`, so a stale
/// file is only replaced by a daemon that fails to start.
pub fn endpoint_is_live(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        let Some(pid) = rustix::process::Pid::from_raw(pid) else {
            return false;
        };
        match rustix::process::test_kill_process(pid) {
            Ok(()) => true,
            // The process exists but belongs to another user.
            Err(rustix::io::Errno::PERM) => true,
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Detaches a spawned daemon from the terminal's session so it outlives the
/// TUI and ignores the terminal's hangup.
#[cfg(unix)]
pub fn detach_from_terminal(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: the closure runs in the child between `fork` and `exec`, where it
    // may only call async-signal-safe functions. `setsid` is one, and the
    // closure allocates nothing and touches no shared state.
    unsafe {
        command.pre_exec(|| {
            rustix::process::setsid().map_err(std::io::Error::from)?;
            Ok(())
        });
    }
}

/// Detaches a spawned daemon from the terminal; a no-op outside Unix.
#[cfg(not(unix))]
pub fn detach_from_terminal(command: &mut std::process::Command) {
    let _ = command;
}

/// Asks the process at `pid` to shut down gracefully, as `vanora daemon stop`
/// does after reading the discovery file.
#[cfg(unix)]
pub fn terminate_process(pid: u32) -> Result<()> {
    let raw = i32::try_from(pid).with_context(|| format!("invalid Vanora daemon PID {pid}"))?;
    let pid = rustix::process::Pid::from_raw(raw)
        .with_context(|| format!("invalid Vanora daemon PID {raw}"))?;
    rustix::process::kill_process(pid, rustix::process::Signal::TERM)
        .with_context(|| format!("send SIGTERM to the Vanora daemon (pid {raw})"))
}

/// Stopping a daemon by PID needs platform signal support.
#[cfg(not(unix))]
pub fn terminate_process(pid: u32) -> Result<()> {
    anyhow::bail!("stopping the Vanora daemon is not supported on this platform (pid {pid})")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> DaemonEndpoint {
        DaemonEndpoint {
            url: "http://127.0.0.1:41234".to_owned(),
            token: "owner-token-with-at-least-32-visible-ascii-chars".to_owned(),
            pid: std::process::id(),
        }
    }

    #[test]
    fn endpoint_round_trips_through_the_discovery_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");

        assert_eq!(read_daemon_endpoint(&path).unwrap(), None);

        let written = endpoint();
        write_daemon_endpoint(&path, &written).unwrap();
        assert_eq!(read_daemon_endpoint(&path).unwrap(), Some(written.clone()));

        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored["url"], serde_json::json!(written.url));
        assert_eq!(stored["token"], serde_json::json!(written.token));
        assert_eq!(stored["pid"], serde_json::json!(written.pid));
    }

    #[test]
    fn writing_replaces_a_previous_endpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        write_daemon_endpoint(&path, &endpoint()).unwrap();
        let replacement = DaemonEndpoint {
            url: "http://127.0.0.1:41235".to_owned(),
            ..endpoint()
        };

        write_daemon_endpoint(&path, &replacement).unwrap();

        assert_eq!(
            read_daemon_endpoint(&path).unwrap(),
            Some(replacement.clone())
        );
        let names: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            [std::ffi::OsString::from("daemon.json")],
            "no staging file is left behind"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_discovery_file_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        write_daemon_endpoint(&path, &endpoint()).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }

    #[test]
    fn removing_a_missing_discovery_file_succeeds() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        remove_daemon_endpoint(&path).unwrap();

        write_daemon_endpoint(&path, &endpoint()).unwrap();
        remove_daemon_endpoint(&path).unwrap();
        assert_eq!(read_daemon_endpoint(&path).unwrap(), None);
    }

    #[test]
    fn a_live_pid_is_reported_as_live_and_a_reaped_pid_as_stale() {
        assert!(endpoint_is_live(std::process::id()));

        let child = std::process::Command::new("true").spawn();
        let Ok(mut child) = child else {
            // `true` is unavailable; the reaped-PID case is Unix-only below.
            return;
        };
        let pid = child.id();
        child.wait().unwrap();
        assert!(!endpoint_is_live(pid), "pid {pid} was reaped");
    }

    #[cfg(unix)]
    #[test]
    fn a_stale_discovery_file_names_a_dead_process() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        write_daemon_endpoint(
            &path,
            &DaemonEndpoint {
                pid: dead_pid,
                ..endpoint()
            },
        )
        .unwrap();

        let read = read_daemon_endpoint(&path).unwrap().expect("endpoint");
        assert!(!endpoint_is_live(read.pid));
    }

    #[test]
    fn a_corrupt_discovery_file_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        std::fs::write(&path, b"not json").unwrap();

        let error = read_daemon_endpoint(&path).unwrap_err();
        assert!(format!("{error:#}").contains("parse Vanora daemon file"));
    }

    #[test]
    fn the_discovery_path_follows_the_override_then_the_home_directory() {
        // The environment is process-wide, so this only asserts the fallback
        // shape; the override is covered by the CLI smoke run.
        if std::env::var_os(DAEMON_FILE_ENV).is_some() {
            return;
        }
        let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
        else {
            return;
        };
        assert_eq!(
            daemon_file_path().unwrap(),
            PathBuf::from(home).join(".vanora").join("daemon.json")
        );
    }
}
