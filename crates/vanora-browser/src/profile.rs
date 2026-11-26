//! The next browser launch reclaims its private profiles left by a killed controller.

use std::{
    env, fs,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

use tempfile::TempDir;
use vanora_protocol::browser::Engine;

const OWNER_FILE: &str = "browser-pid";
const PROFILE_PREFIX: &str = "profile-";
const RANDOM_LENGTH: usize = 12;

pub(super) struct Profile {
    pub owner: File,
    directory: TempDir,
}

impl Profile {
    pub(super) fn create(engine: Engine) -> io::Result<Self> {
        Self::create_in(&profile_root(engine))
    }

    pub(super) fn path(&self) -> &Path {
        self.directory.path()
    }

    #[cfg(windows)]
    pub(super) fn close(self) -> io::Result<()> {
        let Self { owner, directory } = self;
        drop(owner);
        directory.close()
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
        let owner = File::create_new(directory.path().join(OWNER_FILE))?;
        Ok(Self { owner, directory })
    }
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
        if reclaim
            && let Err(error) = fs::remove_dir_all(&path)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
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
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0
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
        let root = tempfile::tempdir().unwrap();
        for (controller, browser) in [(10_u32, 11_u32), (20, 21), (30, 31)] {
            let path = root
                .path()
                .join(format!("profile-{controller}-aaaaaaaaaaaa"));
            create_private_root(&path).unwrap();
            fs::write(path.join(OWNER_FILE), browser.to_le_bytes()).unwrap();
        }
        let incomplete = root.path().join("profile-40-aaaaaaaaaaaa");
        create_private_root(&incomplete).unwrap();
        File::create_new(incomplete.join(OWNER_FILE)).unwrap();
        let unverified = root.path().join("profile-50-aaaaaaaaaaaa");
        create_private_root(&unverified).unwrap();
        fs::create_dir(unverified.join("data")).unwrap();
        reclaim_abandoned(root.path(), |pid| matches!(pid, 20 | 31)).unwrap();
        assert!(!root.path().join("profile-10-aaaaaaaaaaaa").exists());
        assert!(root.path().join("profile-20-aaaaaaaaaaaa").exists());
        assert!(root.path().join("profile-30-aaaaaaaaaaaa").exists());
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
        let Profile {
            mut owner,
            directory,
        } = Profile::create_in(&root).unwrap();
        owner.write_all(&123_u32.to_le_bytes()).unwrap();
        drop(owner);
        let abandoned = directory.keep();
        reclaim_abandoned(&root, |_| false).unwrap();
        assert!(!abandoned.exists());
    }
}
