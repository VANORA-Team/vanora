//! Authenticate a registered Windows desktop helper before sending protocol records.

use std::{
    ffi::c_void,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle},
    ptr,
};

use crate::protocol::computer_use::{
    ErrorCode, Failure, WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS, valid_windows_desktop_sid,
    windows_desktop_pipe_path,
};
use anyhow::{Context, Result, bail, ensure};
use tokio::net::windows::named_pipe::NamedPipeClient;
use windows_sys::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY, ERROR_SUCCESS, INVALID_HANDLE_VALUE, LocalFree,
    },
    Security::{
        Authorization::{ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT},
        EqualSid, OWNER_SECURITY_INFORMATION,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT,
    },
    System::Pipes::GetNamedPipeServerSessionId,
};

pub(super) fn connect(name: &str, helper_sid: &str, session_id: u32) -> Result<NamedPipeClient> {
    let path =
        windows_desktop_pipe_path(name).context("invalid registered Windows desktop name")?;
    ensure!(valid_windows_desktop_sid(helper_sid), "invalid helper SID");
    ensure!(
        session_id != 0,
        "the registered helper must run in a graphical login session"
    );
    let expected_owner = sid(helper_sid)?;
    let path = terminated_utf16(&path);
    // Identification prevents the desktop process from acting as the service
    // account. The explicit access mask excludes creation of new server instances.
    let raw = unsafe {
        CreateFileW(
            path.as_ptr(),
            WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS,
            0,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(|value| value as u32) {
            Some(ERROR_PIPE_BUSY) => bail!(Failure::new(
                ErrorCode::DesktopBusy,
                "The registered Windows desktop helper is already in use.",
            )),
            Some(ERROR_ACCESS_DENIED) => bail!(Failure::new(
                ErrorCode::PermissionDenied,
                "This Windows runtime does not have access to the registered desktop pipe.",
            )),
            _ => return Err(error).context("open the registered Windows desktop pipe"),
        }
    }
    // CreateFileW returned a fresh owned handle. Checking identity on this same
    // handle avoids a pathname race or relying on a recyclable process ID.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    verify_peer(&handle, &expected_owner, session_id)?;
    // The handle is overlapped and Tokio takes ownership even on registration failure.
    unsafe { NamedPipeClient::from_raw_handle(handle.into_raw_handle()) }
        .context("register the authenticated desktop pipe")
}

fn verify_peer(handle: &OwnedHandle, expected_owner: &LocalAllocation, session: u32) -> Result<()> {
    let handle = handle.as_raw_handle();
    let mut actual_session = 0;
    if unsafe { GetNamedPipeServerSessionId(handle, &mut actual_session) } == 0 {
        return Err(io::Error::last_os_error()).context("read the Windows desktop pipe session");
    }
    if actual_session != session {
        bail!(Failure::new(
            ErrorCode::PermissionDenied,
            "The Windows desktop pipe belongs to a different login session.",
        ));
    }

    let mut owner = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    // The owner pointer is borrowed from this descriptor.
    let _descriptor = LocalAllocation(descriptor);
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32))
            .context("read the Windows desktop pipe owner");
    }
    if owner.is_null() || unsafe { EqualSid(owner, expected_owner.0) } == 0 {
        bail!(Failure::new(
            ErrorCode::PermissionDenied,
            "The Windows desktop pipe does not belong to the configured helper account.",
        ));
    }
    Ok(())
}

fn sid(value: &str) -> Result<LocalAllocation> {
    let value = terminated_utf16(value);
    let mut sid = ptr::null_mut();
    if unsafe { ConvertStringSidToSidW(value.as_ptr(), &mut sid) } == 0 {
        return Err(io::Error::last_os_error())
            .context("resolve the configured Windows helper SID");
    }
    ensure!(!sid.is_null(), "the configured Windows helper SID is empty");
    Ok(LocalAllocation(sid))
}

fn terminated_utf16(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // Both Win32 SID and descriptor functions allocate with LocalAlloc.
            unsafe { LocalFree(self.0) };
        }
    }
}
