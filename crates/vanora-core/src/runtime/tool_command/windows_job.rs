//! Job objects that hold a Windows command's whole process tree.
//!
//! Unix ends a command by signalling its process group. Windows has no such
//! group, and `taskkill /T` walks parent process IDs, which miss most of a Git
//! Bash command: for `a; b`, `a | b` or `a && b` bash forks a copy of itself
//! that exits once it has started the program, so the program's parent is a
//! process that no longer exists. A process belongs to the Job object its
//! creator was in whatever happens to its parent, so ending the job ends
//! every process the command started.
//!
//! Only managed servers use kill on close. A shell command that completes
//! leaves the background processes it started running.
//! Its handle also stays valid after the command exits, unlike a process ID,
//! which Windows hands to the next process soon after.

use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    ptr,
};

use tokio::process::{Child, Command};
use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        Threading::{
            CREATE_SUSPENDED, OpenProcess, OpenThread, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
            ResumeThread, THREAD_SUSPEND_RESUME,
        },
    },
};

/// The exit code of processes ended through their job, as `taskkill /F` uses.
const TERMINATED_EXIT_CODE: u32 = 1;

/// An unnamed Job object holding one command's processes.
#[derive(Debug)]
pub(super) struct CommandJob {
    handle: OwnedHandle,
}

impl CommandJob {
    fn new() -> io::Result<Self> {
        // SAFETY: null attributes and a null name create an unnamed job with
        // the default security descriptor.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `handle` is a new job handle that nothing else owns.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        Ok(Self { handle })
    }

    fn kill_on_close(&self) -> io::Result<()> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the job handle and the correctly sized limits structure
        // remain valid throughout the call.
        let set = unsafe {
            SetInformationJobObject(
                self.handle.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn assign(&self, process: RawHandle) -> io::Result<()> {
        // SAFETY: both handles are open for the duration of the call.
        if unsafe { AssignProcessToJobObject(self.handle.as_raw_handle(), process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Ends every process in the job. Returns false when Windows refused,
    /// so the caller can try another way.
    pub(super) fn terminate(&self) -> bool {
        // SAFETY: the job handle is open until `self` drops.
        unsafe { TerminateJobObject(self.handle.as_raw_handle(), TERMINATED_EXIT_CODE) != 0 }
    }
}

/// Spawns `command` in a new job. The process starts suspended and runs only
/// once it is in the job, so nothing it starts can be created outside it.
///
/// The job is `None` when Windows refuses one, which leaves the caller to
/// end the command through its process ID as before. `creation_flags` are
/// the command's own flags, which this adds to.
pub(super) fn spawn_in_job(
    command: &mut Command,
    creation_flags: u32,
    kill_on_close: bool,
) -> io::Result<(Child, Option<CommandJob>)> {
    command.creation_flags(creation_flags | CREATE_SUSPENDED);
    let mut child = command.spawn()?;
    let job = child.raw_handle().and_then(|process| {
        let job = CommandJob::new().ok()?;
        if kill_on_close {
            job.kill_on_close().ok()?;
        }
        job.assign(process).ok()?;
        Some(job)
    });
    let resumed = match child.id() {
        Some(process_id) => resume_process(process_id),
        None => Err(io::Error::other("the shell exited before it started")),
    };
    if let Err(error) = resumed {
        let _ = child.start_kill();
        return Err(error);
    }
    Ok((child, job))
}

/// Puts the process `process_id`, which the caller started and still holds,
/// in a new job, or returns `None` when Windows refuses.
///
/// A pseudoterminal cannot start its process suspended, so whatever that
/// process starts before this call stays outside the job. A shell takes
/// milliseconds to start anything; this call takes microseconds.
pub(super) fn job_for_process(process_id: u32) -> Option<CommandJob> {
    // SAFETY: plain call; a null result is checked below.
    let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, process_id) };
    if process.is_null() {
        return None;
    }
    // SAFETY: `process` is a new handle that nothing else owns.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    let job = CommandJob::new().ok()?;
    job.assign(process.as_raw_handle()).ok()?;
    Some(job)
}

/// Resumes the threads of `process_id`, which was created suspended.
fn resume_process(process_id: u32) -> io::Result<()> {
    // SAFETY: plain call; the invalid handle result is checked below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `snapshot` is a new handle that nothing else owns.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..THREADENTRY32::default()
    };
    let mut resumed = false;
    // SAFETY: `entry` is a THREADENTRY32 whose size field is set, as both
    // calls require, and the snapshot handle is open.
    let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == process_id {
            // SAFETY: plain call; a null result is checked below.
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if thread.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `thread` is a new handle that nothing else owns.
            let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
            // SAFETY: the thread handle is open and has THREAD_SUSPEND_RESUME.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            resumed = true;
        }
        // SAFETY: as for `Thread32First`.
        more = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) } != 0;
    }
    if resumed {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "found no thread to resume in the shell process {process_id}"
        )))
    }
}
