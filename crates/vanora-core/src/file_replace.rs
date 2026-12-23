//! Moves a finished temporary file to its final path, and opens a file that others may be reading.
//!
//! Windows refuses to rename a file that another program has open without sharing deletion, and
//! often refuses to replace a file that is open at all. It also refuses to open a file for writing
//! while another program shares it only for reading. Virus scanners, indexers and backup tools
//! open each changed file for a moment, so the functions here try again for a short time before
//! they report the error. Other systems do not mind open files, and there the first result is
//! final.

use std::{
    fs::{self, File, OpenOptions},
    io,
    path::Path,
};
#[cfg(windows)]
use std::{
    thread,
    time::{Duration, Instant},
};

use tempfile::{NamedTempFile, PersistError};
#[cfg(windows)]
use tokio::runtime::{Handle, RuntimeFlavor};

/// Replace `path` with `file`, like [`NamedTempFile::persist`].
pub fn persist(mut file: NamedTempFile, path: &Path) -> Result<File, PersistError> {
    let mut retry = Retry::default();
    loop {
        match file.persist(path) {
            Err(error) if retry.after(path, &error.error) => file = error.file,
            result => return result,
        }
    }
}

/// Move `file` to `path` unless a file exists there, like [`NamedTempFile::persist_noclobber`].
pub fn persist_new(mut file: NamedTempFile, path: &Path) -> Result<File, PersistError> {
    let mut retry = Retry::default();
    loop {
        match file.persist_noclobber(path) {
            Err(error) if retry.after(path, &error.error) => file = error.file,
            result => return result,
        }
    }
}

/// Replace the file `to` with the file `from`, like [`fs::rename`].
pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let mut retry = Retry::default();
    loop {
        match fs::rename(from, to) {
            Err(error) if retry.after(to, &error) => {}
            result => return result,
        }
    }
}

/// Open the file at `path`, like [`OpenOptions::open`].
pub(crate) fn open(path: &Path, options: &OpenOptions) -> io::Result<File> {
    let mut retry = Retry::default();
    loop {
        let error = match options.open(path) {
            Ok(file) => return Ok(file),
            Err(error) => error,
        };
        // Unlike a move, an open that is denied needs a permission that waiting does not bring.
        if error.kind() == io::ErrorKind::PermissionDenied || !retry.after(path, &error) {
            return Err(error);
        }
    }
}

/// Decides whether to repeat a failed move or open. The functions above cover the usual case; a
/// caller that must check something before each attempt repeats the move itself.
#[derive(Default)]
pub(crate) struct Retry {
    #[cfg(windows)]
    deadline: Option<Instant>,
}

impl Retry {
    /// Wait a moment and return true if moving a file to `path` or opening it failed with `error`
    /// because another program has one of the files open, until the time for that runs out.
    #[cfg(windows)]
    pub(crate) fn after(&mut self, path: &Path, error: &io::Error) -> bool {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};

        let locked = match error.raw_os_error().map(|code| code as u32) {
            // The file to move or to open is in use.
            Some(ERROR_SHARING_VIOLATION) => true,
            // The file to replace is open. Windows reports a directory or a read-only file in
            // the same way, and waiting does not change those.
            Some(ERROR_ACCESS_DENIED) => !fs::metadata(path)
                .is_ok_and(|metadata| metadata.is_dir() || metadata.permissions().readonly()),
            _ => false,
        };
        if !locked {
            return false;
        }
        let now = Instant::now();
        let deadline = *self.deadline.get_or_insert(now + Duration::from_secs(2));
        let remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            return false;
        }
        let pause = || thread::sleep(remaining.min(Duration::from_millis(20)));
        // Sessions are saved from async tasks, and the others on this thread must not wait too.
        if Handle::try_current()
            .is_ok_and(|runtime| runtime.runtime_flavor() == RuntimeFlavor::MultiThread)
        {
            tokio::task::block_in_place(pause);
        } else {
            pause();
        }
        true
    }

    #[cfg(not(windows))]
    pub(crate) fn after(&mut self, _path: &Path, _error: &io::Error) -> bool {
        false
    }
}
