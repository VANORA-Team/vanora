use std::{
    ffi::{OsStr, OsString, c_void},
    fs::{File, OpenOptions},
    io::{self, Write},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        Pipes::CreatePipe,
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, DeleteProcThreadAttributeList,
            EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
            LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, ResumeThread,
            STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

use super::Launched;

pub(super) fn launch(path: &Path, args: &[OsString], mut owner: &File) -> io::Result<Launched> {
    let (child_read, parent_write) = pipe()?;
    let (parent_read, child_write) = pipe()?;
    let nul = OpenOptions::new().read(true).write(true).open("NUL")?;
    let inherited = [
        child_read.as_raw_handle(),
        child_write.as_raw_handle(),
        nul.as_raw_handle(),
    ];
    for handle in inherited {
        // SAFETY: Each handle is owned locally and remains open through CreateProcessW.
        check(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })?;
    }
    let job = new_job()?;
    let jobs = [job.as_raw_handle()];
    let attributes = LaunchAttributes::new(&inherited, &jobs)?;
    let read_number = u32::try_from(inherited[0] as usize)
        .map_err(|_| io::Error::other("Chrome requires a 32-bit pipe handle value"))?;
    let write_number = u32::try_from(inherited[1] as usize)
        .map_err(|_| io::Error::other("Chrome requires a 32-bit pipe handle value"))?;
    let pipes = OsString::from(format!(
        "--remote-debugging-io-pipes={read_number},{write_number}"
    ));
    let mut command = Vec::new();
    for argument in std::iter::once(path.as_os_str())
        .chain(args.iter().map(OsString::as_os_str))
        .chain(std::iter::once(pipes.as_os_str()))
    {
        if !command.is_empty() {
            command.push(b' ' as u16);
        }
        quote_argument(argument, &mut command)?;
    }
    command.push(0);
    let executable: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = inherited[2];
    startup.StartupInfo.hStdOutput = inherited[2];
    startup.StartupInfo.hStdError = inherited[2];
    startup.lpAttributeList = attributes.list;
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: All buffers and the explicit handle allowlist stay alive for this call.
    // The job is assigned during creation and the browser starts suspended until its PID is recorded.
    check(unsafe {
        CreateProcessW(
            executable.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_NO_WINDOW,
            null(),
            null(),
            &startup.StartupInfo,
            &mut info,
        )
    })?;
    // SAFETY: A successful launch transfers these unique handles to the caller.
    let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
    let thread = unsafe { OwnedHandle::from_raw_handle(info.hThread) };
    owner.write_all(&info.dwProcessId.to_le_bytes())?;
    // SAFETY: Only the newly created primary thread is resumed. A failure drops the job.
    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    Ok(Launched {
        process: Process { process, job },
        read: File::from(parent_read),
        write: File::from(parent_write),
    })
}

fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read = null_mut();
    let mut write = null_mut();
    // SAFETY: The output pointers are valid. Default security creates non-inheritable handles.
    check(unsafe { CreatePipe(&mut read, &mut write, null(), 0) })?;
    // SAFETY: Both handles were just created and are uniquely owned.
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(read),
            OwnedHandle::from_raw_handle(write),
        )
    })
}

fn new_job() -> io::Result<OwnedHandle> {
    // SAFETY: Null pointers request default security and an unnamed job.
    let handle = unsafe { CreateJobObjectW(null(), null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateJobObjectW returned an owned handle.
    let job = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: limits points to the documented structure and the handle is live.
    check(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    })?;
    Ok(job)
}

pub(in crate::browser_use::chromium) struct Process {
    process: OwnedHandle,
    job: OwnedHandle,
}

impl Process {
    pub(in crate::browser_use::chromium) fn is_running(&mut self) -> bool {
        // SAFETY: We only observe the owned process handle with zero timeout.
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }

    pub(in crate::browser_use::chromium) fn terminate(&mut self) -> io::Result<()> {
        // SAFETY: The job only contains this browser and its descendants.
        check(unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) })?;
        // SAFETY: The owned process handle stays valid during the bounded wait.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 2_000) } {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Chrome did not exit",
            )),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

struct LaunchAttributes<'a> {
    _storage: Vec<usize>,
    _handles: &'a [HANDLE],
    _jobs: &'a [HANDLE],
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl<'a> LaunchAttributes<'a> {
    fn new(handles: &'a [HANDLE], jobs: &'a [HANDLE]) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: The first call only measures the attribute list.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        // SAFETY: storage is pointer-aligned and at least the size requested by Windows.
        check(unsafe { InitializeProcThreadAttributeList(list, 2, 0, &mut size) })?;
        let attributes = Self {
            _storage: storage,
            _handles: handles,
            _jobs: jobs,
            list,
        };
        for (key, values) in [
            (PROC_THREAD_ATTRIBUTE_HANDLE_LIST, handles),
            (PROC_THREAD_ATTRIBUTE_JOB_LIST, jobs),
        ] {
            // SAFETY: Each attribute has a free slot and its handle slice outlives the list.
            check(unsafe {
                UpdateProcThreadAttribute(
                    list,
                    0,
                    key as usize,
                    values.as_ptr().cast::<c_void>(),
                    size_of_val(values),
                    null_mut(),
                    null(),
                )
            })?;
        }
        Ok(attributes)
    }
}

impl Drop for LaunchAttributes<'_> {
    fn drop(&mut self) {
        // SAFETY: The list was initialized and its backing storage is still live.
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn quote_argument(argument: &OsStr, output: &mut Vec<u16>) -> io::Result<()> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    let mut backslashes = 0;
    output.push(QUOTE);
    for unit in argument.encode_wide() {
        match unit {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL in browser argument",
                ));
            }
            SLASH => backslashes += 1,
            _ => {
                let count = if unit == QUOTE {
                    2 * backslashes + 1
                } else {
                    backslashes
                };
                output.extend(std::iter::repeat_n(SLASH, count));
                output.push(unit);
                backslashes = 0;
            }
        }
    }
    output.extend(std::iter::repeat_n(SLASH, 2 * backslashes));
    output.push(QUOTE);
    Ok(())
}
