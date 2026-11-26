use std::{
    ffi::{CStr, OsStr, c_int, c_void},
    io,
    os::unix::ffi::OsStrExt as _,
    path::PathBuf,
};

use anyhow::{Context, Result, ensure};

// The SDK defines PROC_PIDPATHINFO_MAXSIZE as four times MAXPATHLEN (1024).
const PROC_PIDPATHINFO_MAXSIZE: u32 = 4096;

#[link(name = "System")]
unsafe extern "C" {
    fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffer_size: u32) -> c_int;
}

pub(super) fn process_image(pid: u32) -> Result<PathBuf> {
    let pid = c_int::try_from(pid).context("invalid macOS process ID")?;
    ensure!(pid > 0, "invalid macOS process ID");
    let mut buffer = [0_u8; PROC_PIDPATHINFO_MAXSIZE as usize];
    // The writable buffer is exactly the length passed to libSystem.
    let length = unsafe { proc_pidpath(pid, buffer.as_mut_ptr().cast(), PROC_PIDPATHINFO_MAXSIZE) };
    if length <= 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("query executable path for macOS process {pid}"));
    }

    let bytes = buffer
        .get(..=length as usize)
        .context("macOS returned an oversized process executable path")?;
    let path = CStr::from_bytes_with_nul(bytes).context("invalid macOS process executable path")?;
    let path = PathBuf::from(OsStr::from_bytes(path.to_bytes()));
    ensure!(
        path.is_absolute(),
        "macOS returned a relative process executable path"
    );
    Ok(path)
}
