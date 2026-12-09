//! Linux in-binary sandbox runner dispatch and safe workspace staging.
//!
//! On Linux, `vanora` serves as its own `linux-sandbox-runner` (multicall
//! dispatch at the top of `main()`, before any threads are spawned). When the
//! executable already lives outside the session's writable roots, the sandbox
//! executes it directly with zero copies. When a developer runs `vanora` from
//! inside a writable checkout (for example `./target/release/vanora`), this
//! module atomically stages a verified copy into the protected state directory
//! (`$XDG_STATE_HOME/vanora/sandbox/runtime/<sha256>/linux-sandbox-runner`) so
//! sandboxed commands can never overwrite the runner they execute.

#[cfg(target_os = "linux")]
use std::{
    ffi::OsStr,
    fs::{File, Permissions},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(target_os = "linux")]
use agent_sandbox::{
    HostError, HostErrorStage,
    platform::{
        LinuxSandboxConfig, namespaces_available,
        plan::{DenyScan, Roots, plan_mounts},
        policy::{HostContext, LinuxPolicyConfig, ResolvedPolicy},
    },
};
#[cfg(target_os = "linux")]
use rustix::fs::{
    Access, AtFlags, FileType, FlockOperation, Mode, OFlags, accessat, flock, fstat, mkdirat, open,
    openat, renameat, unlinkat,
};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};

#[cfg(target_os = "linux")]
const RUNNER_NAME: &str = "linux-sandbox-runner";
#[cfg(target_os = "linux")]
const DIR_MODE: u32 = 0o700;
#[cfg(target_os = "linux")]
const RUNNER_MODE: u32 = 0o500;
#[cfg(target_os = "linux")]
const MODE_MASK: u32 = 0o7777;

#[cfg(target_os = "linux")]
static BUILTIN_LINUX_RUNNER: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Eq, PartialEq)]
struct CachedExeDigest {
    path: PathBuf,
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    digest: [u8; 32],
    hex: String,
}

#[cfg(target_os = "linux")]
static EXE_DIGEST_CACHE: Mutex<Option<CachedExeDigest>> = Mutex::new(None);

/// Returns whether the current Linux process was invoked as the OS sandbox
/// runner rather than the interactive/headless CLI.
///
/// Must be called at the very start of `main()` before spawning any threads so
/// `unshare(CLONE_NEWUSER)` and `fork()` run in a strictly single-threaded
/// process.
#[cfg(target_os = "linux")]
pub fn is_linux_sandbox_runner_invocation() -> bool {
    let is_named_runner = |path: &Path| path.file_name() == Some(OsStr::new(RUNNER_NAME));
    if std::env::args_os()
        .next()
        .map(PathBuf::from)
        .is_some_and(|arg0| is_named_runner(&arg0))
        || std::env::current_exe()
            .ok()
            .is_some_and(|exe| is_named_runner(&exe))
    {
        return true;
    }
    // `LinuxSandbox` spawns the runner with no arguments, an empty environment,
    // and the control socket on `RUNNER_CONTROL_FD` (descriptor 3).
    std::env::args_os().len() == 1
        && std::env::vars_os().next().is_none()
        && fd_is_socket(agent_sandbox::platform::spec::RUNNER_CONTROL_FD)
}

#[cfg(target_os = "linux")]
fn fd_is_socket(fd: std::os::fd::RawFd) -> bool {
    // SAFETY: `fstat` only inspects descriptor metadata and never takes
    // ownership of or closes `fd`.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    fstat(borrowed).is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Socket)
}

/// Marks the current process executable as carrying the built-in Linux sandbox
/// runner dispatch. Called by the `vanora` CLI's `main()`, not by test harnesses.
#[cfg(target_os = "linux")]
pub fn register_builtin_linux_runner() {
    BUILTIN_LINUX_RUNNER.store(true, Ordering::Relaxed);
}

/// Whether the current executable supports in-binary Linux runner dispatch.
pub(crate) fn has_builtin_linux_runner() -> bool {
    #[cfg(target_os = "linux")]
    {
        BUILTIN_LINUX_RUNNER.load(Ordering::Relaxed)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Checks Linux sandbox readiness for the built-in runner without creating any
/// state directory or copying the executable.
#[cfg(target_os = "linux")]
pub(crate) fn probe_builtin(workspace: &Path, read_only: bool) -> Result<(), HostError> {
    let exe = current_executable()?;
    let (host, roots) = check_policy_and_state(workspace, read_only)?;
    let needs_staging = exe_in_write_roots(&exe, &roots)?;
    if needs_staging {
        probe_state_prefix(&host.state_dir).map_err(HostError::configuration)?;
    }
    check_executable_file(&exe)?;
    namespaces_available()
        .map_err(|message| HostError::new(HostErrorStage::BrokerUnavailable, message))
}

/// Resolves the trusted Linux runner path for the built-in multicall binary.
///
/// Returns `current_exe()` directly when it is already outside all writable
/// roots; otherwise atomically stages a verified copy under
/// `<state_dir>/runtime/<sha256>/linux-sandbox-runner`.
#[cfg(target_os = "linux")]
pub(crate) fn prepare_builtin(workspace: &Path, read_only: bool) -> Result<PathBuf, HostError> {
    let exe = current_executable()?;
    let (host, roots) = check_policy_and_state(workspace, read_only)?;
    check_executable_file(&exe)?;
    namespaces_available()
        .map_err(|message| HostError::new(HostErrorStage::BrokerUnavailable, message))?;
    if !exe_in_write_roots(&exe, &roots)? {
        return Ok(exe);
    }
    stage_executable(&exe, &host.state_dir).map_err(HostError::configuration)
}

#[cfg(target_os = "linux")]
fn current_executable() -> Result<PathBuf, HostError> {
    std::env::current_exe().map_err(|error| {
        HostError::configuration(format!("cannot locate the current executable: {error}"))
    })
}

#[cfg(target_os = "linux")]
fn check_executable_file(path: &Path) -> Result<(), HostError> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        HostError::configuration(format!(
            "sandbox runner {} is not usable: {error}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(HostError::configuration(format!(
            "sandbox runner {} is not a file",
            path.display()
        )));
    }
    if metadata.mode() & 0o111 == 0 {
        return Err(HostError::configuration(format!(
            "sandbox runner {} is not executable",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn check_policy_and_state(
    workspace: &Path,
    read_only: bool,
) -> Result<(HostContext, Roots), HostError> {
    if !workspace.is_absolute() {
        return Err(HostError::configuration("workspace must be absolute"));
    }
    let locations = LinuxSandboxConfig::from_environment().map_err(HostError::configuration)?;
    let mut protected = vec![locations.policy_file.clone()];
    protected.extend(locations.vanora_settings.clone());
    let host = HostContext::from_environment(locations.state_dir.clone(), protected)
        .map_err(HostError::configuration)?;
    let mut policy_config =
        LinuxPolicyConfig::load(&locations.policy_file).map_err(HostError::configuration)?;
    if let Some(settings) = &locations.vanora_settings {
        policy_config
            .read_roots
            .extend(read_vanora_tool_roots(settings).map_err(HostError::configuration)?);
    }
    let mut policy = ResolvedPolicy::resolve(&policy_config, workspace, &host)
        .map_err(HostError::configuration)?;
    if read_only {
        policy = policy.read_only().map_err(HostError::configuration)?;
    }
    let roots = Roots::resolve(&policy, &host).map_err(HostError::configuration)?;
    plan_mounts(
        &policy,
        &roots,
        &DenyScan::default(),
        policy.network_ceiling,
    )
    .map_err(HostError::configuration)?;
    Ok((host, roots))
}

#[cfg(target_os = "linux")]
fn read_vanora_tool_roots(settings: &Path) -> Result<Vec<String>, String> {
    let text = match std::fs::read_to_string(settings) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("cannot read {}: {error}", settings.display())),
    };
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("invalid {}: {error}", settings.display()))?;
    let Some(roots) = value.get("toolRoots") else {
        return Ok(Vec::new());
    };
    let array = roots
        .as_array()
        .ok_or_else(|| format!("toolRoots in {} must be an array", settings.display()))?;
    array
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("toolRoots in {} must contain strings", settings.display()))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn exe_in_write_roots(exe: &Path, roots: &Roots) -> Result<bool, HostError> {
    let canonical = std::fs::canonicalize(exe).map_err(|error| {
        HostError::configuration(format!(
            "sandbox runner {} is not usable: {error}",
            exe.display()
        ))
    })?;
    let location = exe
        .parent()
        .and_then(|parent| std::fs::canonicalize(parent).ok());
    Ok(roots.write.iter().any(|(lexical, root)| {
        canonical.starts_with(root)
            || exe.starts_with(lexical)
            || location.as_ref().is_some_and(|dir| dir.starts_with(root))
    }))
}

#[cfg(target_os = "linux")]
fn probe_state_prefix(state: &Path) -> Result<(), String> {
    open_runtime(state, false).map(|_| ())
}

#[cfg(target_os = "linux")]
fn digest_executable(exe: &Path) -> Result<CachedExeDigest, String> {
    let file = File::open(exe)
        .map_err(|error| format!("cannot read sandbox runner {}: {error}", exe.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect sandbox runner {}: {error}", exe.display()))?;
    let (dev, ino, len, mtime, mtime_nsec) = (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
    );
    if let Some(cached) = EXE_DIGEST_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .filter(|cached| {
            cached.path == exe
                && cached.dev == dev
                && cached.ino == ino
                && cached.len == len
                && cached.mtime == mtime
                && cached.mtime_nsec == mtime_nsec
        })
    {
        return Ok(cached.clone());
    }
    let (copied, digest) = hash_reader(&mut io::BufReader::new(file))
        .map_err(|error| format!("cannot hash sandbox runner {}: {error}", exe.display()))?;
    if copied == 0 || copied != len {
        return Err(format!(
            "sandbox runner {} changed while hashing",
            exe.display()
        ));
    }
    let hex = hex_digest(&digest);
    let entry = CachedExeDigest {
        path: exe.to_path_buf(),
        dev,
        ino,
        len,
        mtime,
        mtime_nsec,
        digest,
        hex,
    };
    *EXE_DIGEST_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(entry.clone());
    Ok(entry)
}

#[cfg(target_os = "linux")]
fn hash_reader(reader: &mut impl Read) -> io::Result<(u64, [u8; 32])> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        total += n as u64;
    }
    Ok((total, hasher.finalize().into()))
}

#[cfg(target_os = "linux")]
fn hex_digest(digest: &[u8; 32]) -> String {
    use std::fmt::Write as _;

    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

#[cfg(target_os = "linux")]
fn stage_executable(exe: &Path, state: &Path) -> Result<PathBuf, String> {
    let image = digest_executable(exe)?;
    let runtime = open_runtime(state, true)?.expect("create mode opens or errors");
    let version_path = state.join("runtime").join(&image.hex);
    let version =
        child_dir(&runtime, &version_path, true, true)?.expect("create mode opens or errors");
    let target_path = version_path.join(RUNNER_NAME);
    let result = (|| -> io::Result<()> {
        // Lock the per-digest directory so concurrent first launches serialize
        // without creating a separate lockfile that could be pre-seeded.
        lock_dir(&version)?;
        if !staged_matches(&version, &image)? {
            publish_copy(exe, &version, &image)?;
        }
        accessat(
            version.as_fd(),
            RUNNER_NAME,
            Access::EXEC_OK,
            AtFlags::EACCESS | AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(io::Error::from)
    })();
    result.map_err(|error| {
        format!(
            "cannot prepare sandbox runner {}: {error}",
            target_path.display()
        )
    })?;
    Ok(target_path)
}

#[cfg(target_os = "linux")]
fn staged_matches(dir: &File, image: &CachedExeDigest) -> io::Result<bool> {
    let entry = match open_at(dir, RUNNER_NAME, OFlags::PATH, Mode::empty()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let existing = entry.metadata()?;
    let uid = rustix::process::geteuid().as_raw();
    if !existing.is_file()
        || existing.uid() != uid
        || existing.nlink() != 1
        || existing.mode() & 0o7022 != 0
    {
        return Err(io::Error::other(
            "cache entry must be a singly linked, user-owned regular file with safe permissions",
        ));
    }
    if existing.mode() & MODE_MASK != RUNNER_MODE || existing.len() != image.len {
        return Ok(false);
    }
    let file = open_at(
        dir,
        RUNNER_NAME,
        OFlags::RDONLY | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    let opened = file.metadata()?;
    if (opened.dev(), opened.ino()) != (existing.dev(), existing.ino()) {
        return Err(io::Error::other("cache entry changed during verification"));
    }
    let (size, digest) = hash_reader(&mut file.take(image.len + 1))?;
    Ok(size == image.len && digest == image.digest)
}

#[cfg(target_os = "linux")]
fn publish_copy(exe: &Path, dir: &File, image: &CachedExeDigest) -> io::Result<()> {
    let temp = format!(".staging-{}", uuid::Uuid::new_v4().simple());
    let mut dst = open_at(
        dir,
        &temp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        Mode::from_raw_mode(0o600),
    )?;
    let result = (|| -> io::Result<()> {
        let mut src = io::BufReader::new(File::open(exe)?);
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut written = 0u64;
        loop {
            let n = src.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
            dst.write_all(&buffer[..n])?;
            written += n as u64;
        }
        let digest: [u8; 32] = hasher.finalize().into();
        if written != image.len || digest != image.digest {
            return Err(io::Error::other("sandbox runner changed while staging"));
        }
        dst.set_permissions(Permissions::from_mode(RUNNER_MODE))?;
        dst.sync_all()?;
        // Close the writer before exposing the executable name.
        drop(dst);
        renameat(dir.as_fd(), &temp, dir.as_fd(), RUNNER_NAME).map_err(io::Error::from)?;
        dir.sync_all()
    })();
    if result.is_err() {
        let _ = unlinkat(dir.as_fd(), &temp, AtFlags::empty());
    }
    result
}

#[cfg(target_os = "linux")]
fn open_runtime(state: &Path, create: bool) -> Result<Option<File>, String> {
    if !state.is_absolute() || state == Path::new("/") {
        return Err("sandbox state must be an absolute path other than /".into());
    }
    let mut prefix = PathBuf::from("/");
    let mut dir = File::from(
        open(
            &prefix,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("cannot open /: {error}"))?,
    );
    check_dir(&dir, &prefix, false)?;
    for name in state.iter().skip(1) {
        prefix.push(name);
        let Some(child) = child_dir(&dir, &prefix, create, prefix == state)? else {
            return Ok(None);
        };
        dir = child;
    }
    for name in ["sessions", "quarantine"] {
        child_dir(&dir, &state.join(name), false, true)?;
    }
    child_dir(&dir, &state.join("runtime"), create, true)
}

#[cfg(target_os = "linux")]
fn child_dir(
    parent: &File,
    path: &Path,
    create: bool,
    private: bool,
) -> Result<Option<File>, String> {
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| format!("invalid directory name in {}", path.display()))?;
    let open_child = || {
        open_at(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )
    };
    let dir = match open_child() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            match mkdirat(parent.as_fd(), name, Mode::from_raw_mode(DIR_MODE)) {
                Ok(()) => {}
                Err(error) => {
                    let error = io::Error::from(error);
                    if error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(format!("cannot create {}: {error}", path.display()));
                    }
                }
            }
            open_child()
        }
        result => result,
    }
    .map_err(|error| {
        format!(
            "cannot open {} without following links: {error}",
            path.display()
        )
    })?;
    check_dir(&dir, path, private)?;
    Ok(Some(dir))
}

#[cfg(target_os = "linux")]
fn check_dir(dir: &File, path: &Path, private: bool) -> Result<(), String> {
    let metadata = dir
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    let uid = rustix::process::geteuid().as_raw();
    let mode = metadata.mode() & MODE_MASK;
    if private {
        if metadata.uid() != uid || mode != DIR_MODE {
            return Err(format!(
                "sandbox directory {} must be owned by the effective user and have mode 0700",
                path.display()
            ));
        }
    } else if (metadata.uid() != 0 && metadata.uid() != uid)
        || (mode & 0o022 != 0 && mode & 0o1000 == 0)
    {
        return Err(format!("unsafe sandbox state ancestor {}", path.display()));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_at(parent: &File, name: &str, flags: OFlags, mode: Mode) -> io::Result<File> {
    openat(
        parent.as_fd(),
        name,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        mode,
    )
    .map(File::from)
    .map_err(io::Error::from)
}

#[cfg(target_os = "linux")]
fn lock_dir(dir: &File) -> io::Result<()> {
    loop {
        match flock(dir.as_fd(), FlockOperation::LockExclusive) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let error = io::Error::from(error);
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::{DirBuilderExt, symlink};

    fn private_temp() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), Permissions::from_mode(DIR_MODE)).unwrap();
        let canonical = fs::canonicalize(dir.path()).unwrap();
        (dir, canonical)
    }

    #[test]
    fn stages_reuses_and_repairs_runner_copy_without_following_links() {
        let (_dir, root) = private_temp();
        let exe = root.join("vanora");
        let bytes = b"#!/bin/sh\nexit 0\n";
        fs::write(&exe, bytes).unwrap();
        fs::set_permissions(&exe, Permissions::from_mode(0o700)).unwrap();

        let state = root.join("missing/state");
        probe_state_prefix(&state).unwrap();
        assert!(!root.join("missing").exists());

        let staged = stage_executable(&exe, &state).unwrap();
        assert_eq!(staged.file_name(), Some(OsStr::new(RUNNER_NAME)));
        assert_eq!(fs::read(&staged).unwrap(), bytes);
        let meta = fs::metadata(&staged).unwrap();
        assert_eq!(meta.mode() & MODE_MASK, RUNNER_MODE);

        // Second call reuses the exact inode.
        let second = stage_executable(&exe, &state).unwrap();
        assert_eq!(second, staged);
        assert_eq!(fs::metadata(&second).unwrap().ino(), meta.ino());

        // Corrupted file is atomically replaced.
        let mut corrupt = bytes.to_vec();
        corrupt[0] ^= 1;
        fs::set_permissions(&staged, Permissions::from_mode(0o600)).unwrap();
        fs::write(&staged, &corrupt).unwrap();
        fs::set_permissions(&staged, Permissions::from_mode(RUNNER_MODE)).unwrap();
        let repaired = stage_executable(&exe, &state).unwrap();
        assert_ne!(fs::metadata(&repaired).unwrap().ino(), meta.ino());
        assert_eq!(fs::read(&repaired).unwrap(), bytes);

        // Symlinked runtime directory is refused without creating anything outside.
        let outside = root.join("outside");
        DirBuilder::new().mode(DIR_MODE).create(&outside).unwrap();
        let bad_state = root.join("bad-state");
        DirBuilder::new().mode(DIR_MODE).create(&bad_state).unwrap();
        symlink(&outside, bad_state.join("runtime")).unwrap();
        assert!(probe_state_prefix(&bad_state).is_err());
        assert!(stage_executable(&exe, &bad_state).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }
}
