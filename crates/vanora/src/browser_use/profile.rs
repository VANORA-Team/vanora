//! The next browser launch reclaims its private profiles left by a killed controller.

use std::{
    env, fs,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

use crate::protocol::browser_use::Engine;
use tempfile::TempDir;

const OWNER_FILE: &str = "browser-pid";
const PROFILE_PREFIX: &str = "profile-";
const RANDOM_LENGTH: usize = 12;

pub(super) struct Profile {
    owner: Option<File>,
    directory: Option<TempDir>,
}

impl Profile {
    pub(super) fn create(engine: Engine) -> io::Result<Self> {
        Self::create_in(&profile_root(engine))
    }

    pub(super) fn owner(&self) -> &File {
        self.owner.as_ref().expect("managed profile owner")
    }

    pub(super) fn path(&self) -> &Path {
        self.directory.as_ref().expect("managed profile").path()
    }

    #[cfg(unix)]
    pub(super) fn leave_cleanup_to_reaper(&mut self) {
        self.directory
            .as_mut()
            .expect("managed profile")
            .disable_cleanup(true);
    }

    pub(super) fn close(mut self) -> io::Result<()> {
        #[cfg(windows)]
        {
            self.remove()
        }
        #[cfg(not(windows))]
        {
            drop(self.owner.take());
            if let Some(directory) = self.directory.take() {
                directory.close()?;
            }
            Ok(())
        }
    }

    #[cfg(windows)]
    fn remove(&mut self) -> io::Result<()> {
        drop(self.owner.take());
        if let Some(directory) = self.directory.take() {
            remove_windows_profile(&directory.keep())?;
        }
        Ok(())
    }

    fn create_in(root: &Path) -> io::Result<Self> {
        create_private_root(root)?;
        reclaim_abandoned(root, process_alive)?;
        let prefix = format!("{PROFILE_PREFIX}{}-", std::process::id());
        let mut builder = tempfile::Builder::new();
        builder.prefix(&prefix).rand_bytes(RANDOM_LENGTH);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir_in(root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))?;
            let metadata = fs::symlink_metadata(directory.path())?;
            if !metadata.is_dir() || !trusted_directory(&metadata) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Browser profile directory is not private",
                ));
            }
        }
        #[cfg(unix)]
        let owner = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(directory.path().join(OWNER_FILE))?
        };
        #[cfg(not(unix))]
        let owner = File::create_new(directory.path().join(OWNER_FILE))?;
        Ok(Self {
            owner: Some(owner),
            directory: Some(directory),
        })
    }
}

#[cfg(windows)]
impl Drop for Profile {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

#[cfg(windows)]
fn remove_windows_profile(path: &Path) -> io::Result<()> {
    use std::{
        io::Write,
        thread,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_DIR_NOT_EMPTY, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
    };

    let marker = path.join(OWNER_FILE);
    let owner = process_pid(&marker);
    let deadline = Instant::now() + Duration::from_secs(2);
    let failure = loop {
        let error = match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        let missing = error.kind() == io::ErrorKind::NotFound;
        if missing
            && fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero()
            || (!missing
                && !matches!(
                    error.raw_os_error().map(|code| code as u32),
                    Some(
                        ERROR_ACCESS_DENIED
                            | ERROR_DIR_NOT_EMPTY
                            | ERROR_LOCK_VIOLATION
                            | ERROR_SHARING_VIOLATION
                    )
                ))
        {
            break error;
        }
        // A job member can still be releasing profile files after its root exits.
        thread::sleep(remaining.min(Duration::from_millis(20)));
    };
    // A partial deletion can remove the ownership record before the locked entry.
    if let Some(pid) = owner
        && let Ok(mut marker) = File::create_new(marker)
    {
        let _ = marker.write_all(&pid.to_le_bytes());
    }
    Err(failure)
}

fn profile_root(engine: Engine) -> PathBuf {
    #[cfg(unix)]
    let name = {
        // SAFETY: geteuid has no preconditions and identifies the owner of our data.
        let uid = unsafe { libc::geteuid() };
        format!("vanora-{}-profiles-{uid}", engine.as_str())
    };
    #[cfg(windows)]
    let name = format!("vanora-{}-profiles", engine.as_str());
    env::temp_dir().join(name)
}

fn create_private_root(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    };
    #[cfg(windows)]
    let created = fs::create_dir(path);
    if let Err(error) = created
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || !trusted_directory(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Browser profile root is not a private directory",
        ));
    }
    Ok(())
}

fn reclaim_abandoned(root: &Path, alive: impl Fn(u32) -> bool) -> io::Result<()> {
    let root_metadata = fs::symlink_metadata(root)?;
    if !root_metadata.is_dir() || !trusted_directory(&root_metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Browser profile root is not a private directory",
        ));
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Some(controller) = controller_pid(&entry.file_name()) else {
            continue;
        };
        if alive(controller) {
            continue;
        }
        let metadata = match fs::symlink_metadata(entry.path()) {
            Ok(metadata) if trusted_directory(&metadata) => metadata,
            _ => continue,
        };
        if !metadata.is_dir() {
            continue;
        }
        let path = entry.path();
        let reclaim = match process_pid(&path.join(OWNER_FILE)) {
            Some(browser) => !alive(browser),
            // The child records its PID before it can write a profile. Preserve unexpected
            // contents when the record is missing or malformed.
            None => fs::read_dir(&path).is_ok_and(|mut entries| {
                entries.all(|entry| {
                    entry.is_ok_and(|entry| {
                        entry.file_name() == OWNER_FILE
                            && entry.file_type().is_ok_and(|kind| kind.is_file())
                    })
                })
            }),
        };
        if reclaim {
            let Ok(rechecked) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !rechecked.is_dir() || !trusted_directory(&rechecked) {
                continue;
            }
            if let Err(error) = fs::remove_dir_all(&path)
                && error.kind() != io::ErrorKind::NotFound
            {
                return Err(error);
            }
        }
    }
    Ok(())
}

fn controller_pid(name: &std::ffi::OsStr) -> Option<u32> {
    let name = name.to_str()?.strip_prefix(PROFILE_PREFIX)?;
    let (pid, random) = name.split_once('-')?;
    let pid = pid.parse::<u32>().ok()?;
    (pid != 0
        && random.len() == RANDOM_LENGTH
        && random.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    .then_some(pid)
}

fn process_pid(path: &Path) -> Option<u32> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() != 4 {
        return None;
    }
    let mut bytes = [0; 4];
    File::open(path).ok()?.read_exact(&mut bytes).ok()?;
    let pid = u32::from_le_bytes(bytes);
    (pid != 0).then_some(pid)
}

#[cfg(unix)]
fn trusted_directory(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o7077 == 0
}

#[cfg(windows)]
fn trusted_directory(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    // The per-user temporary directory supplies the ACL. Reject junctions and links.
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    // SAFETY: Positive PID and signal zero only check for process existence.
    let result = unsafe { libc::kill(pid, 0) };
    if result == -1 {
        return io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
    }
    #[cfg(target_os = "linux")]
    {
        // An orphaned zombie retains its PID but cannot be using the profile.
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"));
        if stat.is_ok_and(|stat| {
            stat.rsplit_once(')')
                .is_some_and(|(_, rest)| rest.starts_with(" Z "))
        }) {
            return false;
        }
    }
    true
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        Storage::FileSystem::SYNCHRONIZE,
        System::Threading::{OpenProcess, WaitForSingleObject},
    };
    // SAFETY: The access mask only permits waiting on a process handle.
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return io::Error::last_os_error().raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32);
    }
    // SAFETY: OpenProcess returned a live owned handle.
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    // SAFETY: The owned handle remains valid during this nonblocking wait.
    unsafe { WaitForSingleObject(process.as_raw_handle(), 0) != WAIT_OBJECT_0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaim_requires_both_owned_processes_to_be_dead() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("profiles");
        create_private_root(&root).unwrap();
        for (controller, browser) in [(10_u32, 11_u32), (20, 21), (30, 31)] {
            let path = root.join(format!("profile-{controller}-aaaaaaaaaaaa"));
            create_private_root(&path).unwrap();
            fs::write(path.join(OWNER_FILE), browser.to_le_bytes()).unwrap();
        }
        let incomplete = root.join("profile-40-aaaaaaaaaaaa");
        create_private_root(&incomplete).unwrap();
        File::create_new(incomplete.join(OWNER_FILE)).unwrap();
        let unverified = root.join("profile-50-aaaaaaaaaaaa");
        create_private_root(&unverified).unwrap();
        fs::create_dir(unverified.join("data")).unwrap();
        reclaim_abandoned(&root, |pid| matches!(pid, 20 | 31)).unwrap();
        assert!(!root.join("profile-10-aaaaaaaaaaaa").exists());
        assert!(root.join("profile-20-aaaaaaaaaaaa").exists());
        assert!(root.join("profile-30-aaaaaaaaaaaa").exists());
        assert!(!incomplete.exists());
        assert!(unverified.exists());
    }

    #[test]
    fn engines_have_separate_reclamation_roots() {
        assert_ne!(
            profile_root(Engine::Chromium),
            profile_root(Engine::Firefox)
        );
    }

    #[test]
    fn generated_profile_can_be_recovered_after_controller_loss() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("profiles");
        let mut profile = Profile::create_in(&root).unwrap();
        profile.owner().write_all(&123_u32.to_le_bytes()).unwrap();
        drop(profile.owner.take());
        let abandoned = profile.directory.take().unwrap().keep();
        reclaim_abandoned(&root, |_| false).unwrap();
        assert!(!abandoned.exists());
    }

    #[cfg(unix)]
    #[test]
    fn unix_profile_root_and_directory_enforce_0700_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("profiles");
        let profile = Profile::create_in(&root).unwrap();
        let profile_path = profile.path().to_owned();

        assert_eq!(
            fs::symlink_metadata(&root).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(&profile_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(profile_path.join(OWNER_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        profile.close().unwrap();
        assert!(!profile_path.exists());

        let permissive = temp.path().join("permissive");
        fs::create_dir(&permissive).unwrap();
        fs::set_permissions(&permissive, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            create_private_root(&permissive).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        let linked = temp.path().join("linked");
        symlink(&root, &linked).unwrap();
        assert_eq!(
            create_private_root(&linked).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[cfg(windows)]
    #[test]
    fn closing_waits_for_a_profile_file_to_unlock() {
        use std::{os::windows::fs::OpenOptionsExt, thread, time::Duration};

        let root = tempfile::tempdir().unwrap();
        let profile = Profile::create_in(&root.path().join("profiles")).unwrap();
        let directory = profile.path().to_owned();
        let locked = File::options()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(directory.join("locked"))
            .unwrap();
        assert!(fs::remove_dir_all(&directory).is_err());
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            drop(locked);
        });
        profile.close().unwrap();
        release.join().unwrap();
        assert!(!directory.exists());
    }
}
