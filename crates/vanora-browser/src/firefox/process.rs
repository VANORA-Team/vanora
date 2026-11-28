//! Keeps the driver and the Firefox processes it starts in one owned group.

use std::{io, path::Path, time::Duration};

use tokio::process::{Child, Command};

#[cfg(unix)]
use std::{os::unix::process::CommandExt, process::Stdio};
#[cfg(unix)]
use tokio::process::ChildStdin;

#[cfg(unix)]
const WATCHED_LAUNCH: &str = r#"
command -v "$1" >/dev/null || exit 127
(
    trap '' HUP INT TERM
    IFS= read -r ignored <&3 || :
    # This process belongs to the same private group it is about to stop.
    kill -TERM 0 2>/dev/null || :
    /bin/sleep 1
    kill -KILL 0 2>/dev/null || :
) 3<&0 </dev/null >/dev/null 2>&1 &
"$@" </dev/null &
wait "$!"
"#;

pub(super) struct Process {
    pub(super) child: Child,
    #[cfg(unix)]
    lifeline: Option<ChildStdin>,
    #[cfg(unix)]
    group: i32,
    #[cfg(windows)]
    job: Option<windows::Job>,
}

impl Process {
    pub(super) fn command(binary: &Path) -> Command {
        #[cfg(unix)]
        {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", WATCHED_LAUNCH, "vanora-firefox-guardian"])
                .arg(binary)
                .stdin(Stdio::piped());
            command
        }

        #[cfg(not(unix))]
        {
            let mut command = Command::new(binary);
            command.stdin(std::process::Stdio::null());
            command
        }
    }

    pub(super) fn spawn(
        command: &mut Command,
        #[cfg(windows)] owner: &std::fs::File,
    ) -> io::Result<Self> {
        command.kill_on_drop(true);

        #[cfg(unix)]
        {
            command.as_std_mut().process_group(0);
            let mut child = command.spawn()?;
            let group = child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .ok_or_else(|| io::Error::other("geckodriver guardian has no process group"))?;
            let lifeline = child
                .stdin
                .take()
                .ok_or_else(|| io::Error::other("geckodriver guardian has no lifetime pipe"))?;
            Ok(Self {
                child,
                lifeline: Some(lifeline),
                group,
            })
        }

        #[cfg(windows)]
        {
            let (child, job) = windows::spawn(command, owner)?;
            Ok(Self {
                child,
                job: Some(job),
            })
        }

        #[cfg(not(any(unix, windows)))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "managed Firefox process groups are unavailable on this platform",
            ))
        }
    }

    pub(super) fn force_stop(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: only used when the owned process group has failed to shut down.
            unsafe { libc::kill(-self.group, libc::SIGKILL) };
        }
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            job.terminate();
        }
        let _ = self.child.start_kill();
    }

    fn request_shutdown(&mut self) {
        #[cfg(unix)]
        drop(self.lifeline.take());
        #[cfg(windows)]
        self.force_stop();
    }

    pub(super) async fn stop(&mut self) -> io::Result<()> {
        self.request_shutdown();
        let deadline = Duration::from_secs(3);
        if let Ok(status) = tokio::time::timeout(deadline, self.child.wait()).await {
            status?;
            return Ok(());
        }
        self.force_stop();
        tokio::time::timeout(deadline, self.child.wait())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "geckodriver did not exit"))??;
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.request_shutdown();
    }
}

#[cfg(windows)]
mod windows {
    use std::{
        fs::File,
        io::{self, Write},
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr::null,
    };

    use tokio::process::{Child, Command};
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
            },
        },
    };

    pub(super) struct Job(OwnedHandle);

    impl Job {
        fn new() -> io::Result<Self> {
            // SAFETY: default security and an unnamed job.
            let handle = unsafe { CreateJobObjectW(null(), null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: CreateJobObjectW returned a new owned handle.
            let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: both the handle and the correctly sized limits structure are live.
            let set = unsafe {
                SetInformationJobObject(
                    handle.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if set == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(handle))
        }

        pub(super) fn terminate(&self) {
            // SAFETY: the job handle remains open during the call.
            unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
        }
    }

    pub(super) fn spawn(command: &mut Command, mut owner: &File) -> io::Result<(Child, Job)> {
        let job = Job::new()?;
        // Assign the process before its first instruction, when it cannot yet start Firefox.
        command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        let child = command.spawn()?;
        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("geckodriver exited before job assignment"))?;
        // SAFETY: both handles remain open and are associated with this launch.
        if unsafe { AssignProcessToJobObject(job.0.as_raw_handle(), process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("geckodriver exited before startup"))?;
        // The recovery record must be visible before this process can create Firefox data.
        owner.write_all(&pid.to_le_bytes())?;
        resume(pid)?;
        Ok((child, job))
    }

    fn resume(pid: u32) -> io::Result<()> {
        // SAFETY: the return value is checked before becoming an owned handle.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the snapshot is uniquely owned here.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        // SAFETY: snapshot and entry remain live. dwSize is initialized as specified.
        let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: the thread belongs to the still-owned, suspended child.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if thread.is_null() {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: OpenThread returned a new owned handle.
                let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
                // SAFETY: the thread handle remains open and has the right access.
                return if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                };
            }
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            // SAFETY: same handle and entry as Thread32First.
            more = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) } != 0;
        }
        Err(io::Error::other("no suspended geckodriver thread found"))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{path::Path, process::Stdio, time::Instant};

    use tokio::io::AsyncReadExt;

    use super::*;

    #[tokio::test]
    async fn early_exit_closes_stdout_and_stderr_immediately_without_hanging() {
        let mut command = Process::command(Path::new("/bin/false"));
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut process = Process::spawn(&mut command).unwrap();
        let mut stdout = process.child.stdout.take().unwrap();
        let mut stderr = process.child.stderr.take().unwrap();

        let started = Instant::now();
        let mut out_bytes = Vec::new();
        let mut err_bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), async {
            let (out, err) = tokio::join!(
                stdout.read_to_end(&mut out_bytes),
                stderr.read_to_end(&mut err_bytes)
            );
            out.unwrap();
            err.unwrap();
        })
        .await
        .expect("watchdog must not hold stdout or stderr pipes open");
        assert!(started.elapsed() < Duration::from_secs(2));
        let _ = process.stop().await;
    }
}
