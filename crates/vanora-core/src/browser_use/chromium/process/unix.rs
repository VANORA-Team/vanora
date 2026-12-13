use std::{
    ffi::OsString,
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Child, Command, Stdio},
};

use super::Launched;

pub(super) fn launch(path: &Path, args: &[OsString], owner: &File) -> io::Result<Launched> {
    let (child_read, parent_write) = io::pipe()?;
    let (parent_read, child_write) = io::pipe()?;
    // Set both source descriptors above CDP's destinations so swapping or reusing FDs is safe.
    let source_read = duplicate(child_read.as_raw_fd())?;
    let source_write = duplicate(child_write.as_raw_fd())?;
    let owner = duplicate(owner.as_raw_fd())?;
    let controller = std::process::id();
    drop(child_read);
    drop(child_write);

    let mut command = Command::new(path);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    #[cfg(target_os = "linux")]
    if std::env::var_os("TMPDIR").is_some_and(|path| path.len() >= 60) {
        // Chromium appends its generated temp directory and SingletonSocket to TMPDIR.
        // Leave room within Linux's 108-byte socket address, using Chromium's default /tmp.
        command.env_remove("TMPDIR");
    }
    // SAFETY: The child only uses async-signal-safe system calls before exec. The pipes and
    // ownership file are distinct, valid descriptors. dup2 creates inheritable CDP endpoints.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(source_read.as_raw_fd(), 3) == -1
                || libc::dup2(source_write.as_raw_fd(), 4) == -1
            {
                return Err(io::Error::last_os_error());
            }
            // Record the child before Chromium can create data inside the temporary profile.
            let pid = (libc::getpid() as u32).to_le_bytes();
            if libc::pwrite(owner.as_raw_fd(), pid.as_ptr().cast(), pid.len(), 0)
                != pid.len() as isize
            {
                return Err(io::Error::last_os_error());
            }
            // Reclaimers may delete incomplete records after the controller is gone.
            // If it died before the PID was recorded, abort rather than recreating its profile.
            if libc::getppid() as u32 != controller {
                return Err(io::Error::from_raw_os_error(libc::ECANCELED));
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    Ok(Launched {
        process: Process(Some(child)),
        read: File::from(OwnedFd::from(parent_read)),
        write: File::from(OwnedFd::from(parent_write)),
    })
}

fn duplicate(fd: std::os::fd::RawFd) -> io::Result<OwnedFd> {
    // SAFETY: fd is borrowed from a live pipe, and a successful fcntl creates a new descriptor.
    let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 5) };
    if duplicate < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The new descriptor is owned by this process and has not been wrapped yet.
    Ok(unsafe { OwnedFd::from_raw_fd(duplicate) })
}

pub(in crate::browser_use::chromium) struct Process(Option<Child>);

impl Process {
    pub(in crate::browser_use::chromium) fn is_running(&mut self) -> bool {
        let Some(child) = &self.0 else {
            return false;
        };
        // Observe without reaping so the process group ID cannot be reused before cleanup.
        // SAFETY: siginfo is valid writable storage for waitid.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                child.id(),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) == 0
                && info.si_signo == 0
        }
    }

    pub(in crate::browser_use::chromium) fn terminate(&mut self) -> io::Result<()> {
        let Some(mut child) = self.0.take() else {
            return Ok(());
        };
        let pid = child.id() as libc::pid_t;
        // SAFETY: The unreaped child owns the group created at spawn.
        let result = unsafe { libc::kill(-pid, libc::SIGKILL) };
        let error = (result == -1).then(io::Error::last_os_error);
        if let Some(error) = error
            && error.raw_os_error() != Some(libc::ESRCH)
        {
            self.0 = Some(child);
            return Err(error);
        }
        child.wait().map(|_| ())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}
