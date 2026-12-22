//! Ownership that ends when the owning process does.
//!
//! A lease is an exclusive operating-system lock on a file. The system
//! releases it when the holder exits, however it exits, so another process can
//! tell a crashed owner from a live one. A recorded process ID cannot do that:
//! the system gives the ID of an exited process to a later one.

use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};

/// How long an owner waits for a process that is only checking its lease.
const PROBE_WAIT: Duration = Duration::from_millis(500);

/// Holds an exclusive lock on a file until it is dropped.
#[derive(Debug)]
pub(crate) struct Lease {
    file: File,
}

impl Lease {
    /// Take the lease at `path`, creating the file if needed. `None` means
    /// that another owner holds it.
    pub(crate) fn acquire(path: &Path) -> Result<Option<Self>> {
        let file = open(path, true)
            .with_context(|| format!("open the ownership file {}", path.display()))?;
        let deadline = Instant::now() + PROBE_WAIT;
        loop {
            match fs2::FileExt::try_lock_exclusive(&file) {
                Ok(()) => return Ok(Some(Self { file })),
                Err(error) if !is_contended(&error) => {
                    return Err(error)
                        .with_context(|| format!("lock the ownership file {}", path.display()));
                }
                // A check of the lease holds it for a moment.
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return Ok(None),
            }
        }
    }

    /// Whether a live process holds the lease at `path`. A lease that cannot
    /// be checked counts as held, so nothing takes over work that may still
    /// be running.
    pub(crate) fn is_held(path: &Path) -> bool {
        let file = match open(path, false) {
            Ok(file) => file,
            Err(error) => return error.kind() != io::ErrorKind::NotFound,
        };
        match fs2::FileExt::try_lock_shared(&file) {
            Ok(()) => {
                let _ = fs2::FileExt::unlock(&file);
                false
            }
            Err(_) => true,
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

fn open(path: &Path, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .create(create)
        .truncate(false)
        .read(true)
        .write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn is_contended(error: &io::Error) -> bool {
    error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lease_has_one_owner_and_ends_with_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("owner.lock");
        assert!(!Lease::is_held(&path), "nobody created it");

        let lease = Lease::acquire(&path).unwrap().expect("free lease");
        assert!(Lease::is_held(&path));
        assert!(Lease::acquire(&path).unwrap().is_none());

        drop(lease);
        assert!(path.exists(), "the file outlives its owner");
        assert!(!Lease::is_held(&path));
        assert!(Lease::acquire(&path).unwrap().is_some());
    }
}
