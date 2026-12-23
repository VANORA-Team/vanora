//! Windows user identities and private access control for local endpoints.

use std::{
    ffi::c_void,
    fs::{self, File, OpenOptions},
    io,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr,
};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, HANDLE, LocalFree},
    Security::{
        ACL,
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
        },
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        CreateDirectoryW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL, WRITE_DAC,
    },
    System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    },
};

use super::PeerCheck;

/// Memory a Win32 API allocated with `LocalAlloc`.
struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from a Win32 API that allocates with
            // LocalAlloc (SID strings and security descriptors).
            let _ = unsafe { LocalFree(self.0) };
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

/// A security descriptor parsed from its SDDL text.
pub(crate) struct SecurityDescriptor(LocalAllocation);

impl SecurityDescriptor {
    pub(crate) fn from_sddl(sddl: &str) -> Result<Self> {
        let text = wide(sddl);
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: the text is NUL-terminated and descriptor is a valid out
        // pointer; LocalAllocation frees the result.
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if converted == 0 {
            return Err(io::Error::last_os_error())
                .context("build the local Core IPC security descriptor");
        }
        Ok(Self(LocalAllocation(descriptor)))
    }

    /// Attributes for creating an object with this descriptor, whose handle
    /// child processes do not inherit. They borrow the descriptor.
    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: 0,
        }
    }

    fn dacl(&self) -> Result<*const ACL> {
        let mut present = 0;
        let mut defaulted = 0;
        let mut dacl = ptr::null_mut();
        // SAFETY: the descriptor is live and every out pointer is valid.
        let read =
            unsafe { GetSecurityDescriptorDacl(self.0.0, &mut present, &mut dacl, &mut defaulted) };
        if read == 0 {
            return Err(io::Error::last_os_error()).context("read the local Core IPC DACL");
        }
        if present == 0 || dacl.is_null() {
            bail!("the local Core IPC security descriptor has no DACL");
        }
        Ok(dacl)
    }
}

/// The SID of the user this process runs as, in its text form.
pub(crate) fn current_user_sid() -> Result<String> {
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no close.
    let token = open_token(unsafe { GetCurrentProcess() })
        .context("open the token of the current process")?;
    token_user_sid(&token)
}

fn open_token(process: HANDLE) -> io::Result<OwnedHandle> {
    let mut token = ptr::null_mut();
    // SAFETY: process is a live process handle with query rights and the out
    // pointer is valid for the call.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken returned a fresh owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

fn token_user_sid(token: &OwnedHandle) -> Result<String> {
    let mut needed = 0_u32;
    // SAFETY: the first call with a null buffer and zero length asks for the
    // required size; its failure is expected.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    if (needed as usize) < size_of::<TOKEN_USER>() {
        bail!("the process token has no user SID");
    }
    let mut storage = vec![0_usize; (needed as usize).div_ceil(size_of::<usize>())];
    // SAFETY: storage is aligned and at least `needed` bytes long.
    let read = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if read == 0 {
        return Err(io::Error::last_os_error()).context("read the user SID of a process token");
    }
    // SAFETY: GetTokenInformation filled storage with a TOKEN_USER whose SID
    // points inside the same allocation.
    let user = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() };
    sid_text(user.User.Sid)
}

fn sid_text(sid: PSID) -> Result<String> {
    let mut raw = ptr::null_mut();
    // SAFETY: the caller passes a valid SID and the out pointer is valid.
    if unsafe { ConvertSidToStringSidW(sid, &mut raw) } == 0 {
        return Err(io::Error::last_os_error()).context("encode a user SID");
    }
    let _allocation = LocalAllocation(raw.cast());
    if raw.is_null() {
        bail!("the user SID is empty");
    }
    // SAFETY: ConvertSidToStringSidW returned a NUL-terminated wide string
    // that the LocalAllocation guard keeps alive.
    let text = unsafe {
        let mut length = 0_usize;
        while *raw.add(length) != 0 {
            length += 1;
        }
        String::from_utf16(std::slice::from_raw_parts(raw, length))
    };
    text.context("decode a user SID")
}

/// Check that the process at the other end of a private endpoint runs as the
/// user with the SID `expected`. A process of another user is an error.
///
/// An elevated process of the same user can be opened, but Windows does not
/// let an ordinary process read its token. It is accepted: it got past access
/// control that names only this user, and a process that can do more than this
/// one could read this user's files anyway.
pub(crate) fn check_process_user(process_id: u32, expected: &str) -> Result<PeerCheck> {
    // SAFETY: plain call; a null result is checked below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id) };
    if process.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(PeerCheck::Gone);
        }
        return Err(error).with_context(|| {
            format!("process {process_id} at the other end of the local IPC endpoint belongs to another user")
        });
    }
    // SAFETY: OpenProcess returned a fresh owned handle.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    let token = match open_token(process.as_raw_handle()) {
        Ok(token) => token,
        Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            return Ok(PeerCheck::SameUser);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("open the token of process {process_id}"));
        }
    };
    let actual = token_user_sid(&token)?;
    if !actual.eq_ignore_ascii_case(expected) {
        bail!(
            "process {process_id} at the other end of the local IPC endpoint runs as {actual}, expected {expected}"
        );
    }
    Ok(PeerCheck::SameUser)
}

/// Open the entry at `path` itself, never what a link at `path` points to.
pub(crate) fn open_no_follow(path: &Path, access: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

fn open_owned_directory(path: &Path, access: u32) -> Result<File> {
    let directory = open_no_follow(path, READ_CONTROL | FILE_READ_ATTRIBUTES | access)
        .with_context(|| format!("open the local IPC folder {}", path.display()))?;
    let attributes = directory
        .metadata()
        .with_context(|| format!("inspect the local IPC folder {}", path.display()))?
        .file_attributes();
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        bail!(
            "refusing to use symlinked local IPC folder {}",
            path.display()
        );
    }
    if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        bail!("local IPC folder is not a folder: {}", path.display());
    }
    let mut owner: PSID = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: the handle is open with READ_CONTROL and the out pointers are
    // valid; owner points into descriptor, which LocalAllocation frees.
    let status = unsafe {
        GetSecurityInfo(
            directory.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    let _descriptor = LocalAllocation(descriptor);
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32))
            .with_context(|| format!("read the owner of {}", path.display()));
    }
    let owner = sid_text(owner)?;
    let expected = current_user_sid()?;
    if !owner.eq_ignore_ascii_case(&expected) {
        bail!(
            "local IPC folder {} is owned by {owner}, expected {expected}",
            path.display()
        );
    }
    Ok(directory)
}

/// The SID of every entry in the access control list of `path`. The text form of
/// a descriptor would not do: it shortens well-known accounts, such as the
/// built-in administrator to `LA`.
#[cfg(test)]
pub(crate) fn allowed_sids(path: &Path) -> Result<Vec<String>> {
    use windows_sys::Win32::Security::{ACCESS_ALLOWED_ACE, GetAce};

    let file = open_no_follow(path, READ_CONTROL)?;
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    let mut dacl = ptr::null_mut();
    // SAFETY: the handle is open with READ_CONTROL and the out pointers are valid.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    let _descriptor = LocalAllocation(descriptor);
    anyhow::ensure!(status == 0, "GetSecurityInfo failed with {status}");
    anyhow::ensure!(!dacl.is_null(), "{} lets everybody in", path.display());
    // SAFETY: the list belongs to the descriptor, which lives until the end.
    let entries = unsafe { (*dacl).AceCount };
    (0..u32::from(entries))
        .map(|index| {
            let mut entry = ptr::null_mut();
            // SAFETY: the list is live, and GetAce checks the index.
            let found = unsafe { GetAce(dacl, index, &mut entry) };
            anyhow::ensure!(found != 0, "{}", io::Error::last_os_error());
            let entry = entry.cast::<ACCESS_ALLOWED_ACE>();
            // SAFETY: entries that allow or deny access share this layout, in
            // which the SID begins at SidStart.
            sid_text(unsafe { &raw mut (*entry).SidStart }.cast())
        })
        .collect()
}

/// Check that `path` is a real folder the current user owns. Only that user
/// can have put a socket in a folder [`ensure_private_directory`] made.
pub(super) fn ensure_owned_directory(path: &Path) -> Result<()> {
    open_owned_directory(path, 0).map(drop)
}

/// Create `path`, or take over the one a previous Core left, so that only the
/// current user can open it and everything created in it.
pub(crate) fn ensure_private_directory(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create the parent of {}", path.display()))?;
    }
    let sid = current_user_sid()?;
    // Protected (P) keeps permissions of the parent out, and OICI passes the
    // single entry on to files and folders created inside.
    let descriptor = SecurityDescriptor::from_sddl(&format!("O:{sid}D:P(A;OICI;FA;;;{sid})"))?;
    let name = wide(
        path.to_str()
            .context("local IPC folder is not valid Unicode")?,
    );
    let attributes = descriptor.attributes();
    // SAFETY: the name is NUL-terminated and the attributes point to a live
    // descriptor for the duration of the call.
    if unsafe { CreateDirectoryW(name.as_ptr(), &attributes) } != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() != io::ErrorKind::AlreadyExists {
        return Err(error)
            .with_context(|| format!("create the local IPC folder {}", path.display()));
    }
    let directory = open_owned_directory(path, WRITE_DAC)?;
    // SAFETY: the handle is open with WRITE_DAC, and the DACL belongs to the
    // descriptor, which outlives the call.
    let status = unsafe {
        SetSecurityInfo(
            directory.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            descriptor.dacl()?,
            ptr::null(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32))
            .with_context(|| format!("restrict the local IPC folder {}", path.display()));
    }
    Ok(())
}
