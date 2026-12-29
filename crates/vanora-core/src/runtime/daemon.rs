//! Discovery file for the user-level Vanora daemon.
//!
//! `vanora daemon start` runs `vanora serve` as a detached background process so
//! goal continuation keeps running after the TUI exits. The server publishes
//! its URL, owner token, and PID in this file; `vanora daemon` and the TUI read
//! it back. The file holds the owner bearer token, so it is created with `0600`
//! on Unix and replaced atomically.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

static NEXT_TEMP_NONCE: AtomicU64 = AtomicU64::new(0);

/// Environment variable that overrides the discovery file location.
pub const DAEMON_FILE_ENV: &str = "VANORA_DAEMON_FILE";

/// A running daemon's HTTP endpoint and owner credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonEndpoint {
    /// Base URL such as `http://127.0.0.1:41234`.
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_lan_addresses: Vec<std::net::SocketAddr>,
    /// Owner bearer token for that server.
    pub token: String,
    /// Process ID that published the file.
    pub pid: u32,
    /// When the publishing process started, in Linux clock ticks since boot.
    /// `None` where the platform cannot read it or in files written before
    /// the field existed; it lets the liveness check reject a PID the kernel
    /// has since recycled for an unrelated process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start_ticks: Option<u64>,
    /// The [`core_identity`] of the Vanora that started this Core. `None` for
    /// a Core an older Vanora started, before Cores published it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_identity: Option<String>,
    /// The native `AF_UNIX` socket a Core on Windows serves its local clients
    /// on, with the same authenticated API as `url`.
    ///
    /// It has a field of its own instead of an entry in
    /// [`DaemonDiscovery::local_endpoints`]: Vanora Desktop for Windows rejects
    /// a discovery file whose list holds anything but a named pipe, while every
    /// reader ignores a field it does not know. On Unix the socket is in that
    /// list, where it has always been, and this is `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_socket: Option<PathBuf>,
}

/// A typed local transport endpoint published next to the TCP URL.
///
/// Older clients ignore this list and keep using `url`; newer clients can
/// prefer an endpoint that carries the same authenticated HTTP/WebSocket API
/// without a loopback port or TLS: the Unix domain socket on Unix, or the
/// named pipe on Windows, which serves Vanora Desktop.
///
/// Both transports share the same `Unix { path }` payload variant so existing
/// pattern matches keep compiling. The serialized `kind` is `"unix"` for a
/// Unix socket path and `"windowsPipe"` for a local Windows named pipe path
/// (`\\.\pipe\...`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalEndpoint {
    /// A local transport endpoint path: a Unix domain socket or a Windows
    /// named pipe path.
    Unix { path: PathBuf },
}

impl LocalEndpoint {
    pub fn unix(path: impl Into<PathBuf>) -> Self {
        Self::Unix { path: path.into() }
    }

    /// A local Windows named pipe serving the shared Core.
    pub fn windows_pipe(path: impl Into<PathBuf>) -> Self {
        Self::Unix { path: path.into() }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Unix { path } if is_windows_pipe_path(path) => "windowsPipe",
            Self::Unix { .. } => "unix",
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Unix { path } => path,
        }
    }
}

fn is_windows_pipe_path(path: &Path) -> bool {
    path.to_str().is_some_and(|path| {
        path.get(..r"\\.\pipe\".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\.\pipe\"))
    })
}

impl Serialize for LocalEndpoint {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct as _;

        let mut state = serializer.serialize_struct("LocalEndpoint", 2)?;
        state.serialize_field("kind", self.kind())?;
        state.serialize_field("path", self.path())?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for LocalEndpoint {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            kind: String,
            path: PathBuf,
        }

        let raw = Raw::deserialize(deserializer)?;
        match raw.kind.as_str() {
            "unix" | "windowsPipe" => Ok(Self::Unix { path: raw.path }),
            other => Err(<D::Error as serde::de::Error>::unknown_variant(
                other,
                &["unix", "windowsPipe"],
            )),
        }
    }
}

/// The complete discovery document: the fields older clients read, plus the
/// typed local endpoints newer clients may use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonDiscovery {
    #[serde(flatten)]
    pub endpoint: DaemonEndpoint,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_endpoints: Vec<LocalEndpoint>,
}

/// The revision of what a terminal relies on its shared Core to do, beyond
/// the wire protocol other clients share: the launch options it sends with
/// each conversation and the commands it sends. Raise it whenever a terminal
/// starts relying on something a Core of the same Vanora version and
/// protocol did not do before.
///
/// 2: a Core on Windows serves [`DaemonEndpoint::local_socket`].
const CORE_REVISION: u32 = 2;

/// What a terminal compares with the shared Core it found before it uses it:
/// a Core another Vanora started (an upgrade, or a build from before the
/// Core published this) would silently ignore the options and commands this
/// one sends, so the terminal runs a private Core instead.
pub fn core_identity() -> String {
    format!("{}+core.{CORE_REVISION}", env!("CARGO_PKG_VERSION"))
}

/// The discovery file: `VANORA_DAEMON_FILE`, else `~/.vanora/run/daemon.json`.
pub fn daemon_file_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os(DAEMON_FILE_ENV).filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    Ok(default_daemon_path(&crate::runtime::resolve_agent_dir()?))
}

pub fn default_daemon_path(data_dir: &Path) -> PathBuf {
    data_dir.join("run").join("daemon.json")
}

pub fn lan_identity_path(data_dir: &Path, ip: std::net::IpAddr) -> PathBuf {
    data_dir
        .join("identity")
        .join(format!("lan-{}.pem", ip.to_string().replace(':', "_")))
}

/// Reads a published endpoint, or `None` when nothing has been published.
///
/// Unknown fields, including `localEndpoints` written by newer servers, are
/// ignored so older clients keep reading the document unchanged.
pub fn read_daemon_endpoint(path: &Path) -> Result<Option<DaemonEndpoint>> {
    let Some(contents) = read_published(path)? else {
        return Ok(None);
    };
    let endpoint = serde_json::from_slice(&contents)
        .with_context(|| format!("parse Vanora daemon file {}", path.display()))?;
    Ok(Some(endpoint))
}

/// Reads a published discovery document including its typed local endpoints.
pub fn read_daemon_discovery(path: &Path) -> Result<Option<DaemonDiscovery>> {
    let Some(contents) = read_published(path)? else {
        return Ok(None);
    };
    let discovery = serde_json::from_slice(&contents)
        .with_context(|| format!("parse Vanora daemon file {}", path.display()))?;
    Ok(Some(discovery))
}

/// Reads the published document, or `None` when nothing has been published.
///
/// Windows denies access to a file that is being deleted while somebody still
/// has it open, as when a Core stops, so this asks again for a moment.
fn read_published(path: &Path) -> Result<Option<Vec<u8>>> {
    let mut retry = crate::file_replace::Retry::default();
    loop {
        match std::fs::read(path) {
            Ok(contents) => return Ok(Some(contents)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) if retry.after(path, &error) => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read Vanora daemon file {}", path.display()));
            }
        }
    }
}

/// Restricts the daemon directory to its owner and rejects symlinks.
fn ensure_private_directory(parent: &Path) -> Result<()> {
    match std::fs::symlink_metadata(parent) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                anyhow::bail!(
                    "refusing to use symlinked Vanora daemon directory {}",
                    parent.display()
                );
            }
            if !metadata.is_dir() {
                anyhow::bail!(
                    "Vanora daemon directory is not a directory: {}",
                    parent.display()
                );
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                let euid = unsafe { libc::geteuid() };
                if metadata.uid() != euid {
                    anyhow::bail!(
                        "Vanora daemon directory {} is owned by uid {}, expected {}",
                        parent.display(),
                        metadata.uid(),
                        euid
                    );
                }
                if metadata.mode() & 0o777 != 0o700 {
                    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                        .with_context(|| {
                            format!("restrict Vanora daemon directory {}", parent.display())
                        })?;
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create Vanora daemon directory {}", parent.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let metadata = std::fs::symlink_metadata(parent)?;
                if metadata.file_type().is_symlink() {
                    anyhow::bail!(
                        "refusing to use symlinked Vanora daemon directory {}",
                        parent.display()
                    );
                }
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                    .with_context(|| {
                        format!("restrict Vanora daemon directory {}", parent.display())
                    })?;
            }
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect Vanora daemon directory {}", parent.display()));
        }
    }
    Ok(())
}

/// Publishes an endpoint, replacing any previous file atomically.
pub fn write_daemon_endpoint(path: &Path, endpoint: &DaemonEndpoint) -> Result<()> {
    write_daemon_discovery(
        path,
        &DaemonDiscovery {
            endpoint: endpoint.clone(),
            local_endpoints: Vec::new(),
        },
    )
}

/// Publishes an endpoint together with its typed local transport endpoints.
pub fn write_daemon_endpoint_with_local_endpoints(
    path: &Path,
    endpoint: &DaemonEndpoint,
    local_endpoints: Vec<LocalEndpoint>,
) -> Result<()> {
    write_daemon_discovery(
        path,
        &DaemonDiscovery {
            endpoint: endpoint.clone(),
            local_endpoints,
        },
    )
}

/// Publishes a complete discovery document, replacing any previous file
/// atomically.
pub fn write_daemon_discovery(path: &Path, discovery: &DaemonDiscovery) -> Result<()> {
    let serialized =
        serde_json::to_vec_pretty(discovery).context("serialize Vanora daemon file")?;
    let parent = path
        .parent()
        .context("Vanora daemon file has no parent directory")?;
    ensure_private_directory(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Vanora daemon file has an invalid file name")?;

    let mut temporary_path = PathBuf::new();
    let mut staged = None;
    for attempt in 0..16 {
        let nonce = NEXT_TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
        temporary_path = parent.join(format!(
            ".{file_name}.vanora-{}-{attempt}-{nonce}.tmp",
            std::process::id()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temporary_path) {
            Ok(created) => {
                staged = Some(created);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "create temporary Vanora daemon file {}",
                        temporary_path.display()
                    )
                });
            }
        }
    }
    let mut staged = staged.context("could not allocate a Vanora daemon file")?;
    let write_result = staged
        .write_all(&serialized)
        .and_then(|()| staged.sync_all())
        .with_context(|| format!("write Vanora daemon file {}", temporary_path.display()));
    drop(staged);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(error);
    }
    if let Err(error) = crate::file_replace::rename(&temporary_path, path) {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(error)
            .with_context(|| format!("replace Vanora daemon file {}", path.display()));
    }
    Ok(())
}

/// Removes the discovery file; a missing file is not an error.
pub fn remove_daemon_endpoint(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("remove Vanora daemon file {}", path.display()))
        }
    }
}

/// Whether the process `pid` still identifies a running process.
///
/// Unix checks without signaling. Windows also requires the process to run
/// a program of this one's name, because it hands an exited process's ID to
/// the next process soon after, so a discovery file left by a daemon that
/// died, or by the session before a reboot, would otherwise name some other
/// program. Other platforms report `true`, so a stale file is only replaced
/// by a daemon that fails to start.
pub fn endpoint_is_live(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        let Some(pid) = rustix::process::Pid::from_raw(pid) else {
            return false;
        };
        match rustix::process::test_kill_process(pid) {
            Ok(()) => true,
            // The process exists but belongs to another user.
            Err(rustix::io::Errno::PERM) => true,
            Err(_) => false,
        }
    }
    #[cfg(windows)]
    {
        windows::runs_this_program(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

/// When the process `pid` started, in Linux clock ticks since boot. `None`
/// where the platform cannot read it.
pub fn process_start_ticks(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The comm field can contain spaces and parentheses, so the fields
        // after the last ')' are the ones to count: starttime is field 22
        // overall, the 20th field counting from `state` right after it.
        let after_comm = stat.rfind(')')? + 2;
        stat[after_comm..].split_whitespace().nth(19)?.parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// Whether the endpoint still names the live process that published it: the
/// PID exists, and on platforms that record a start time, the process now
/// running under that PID started at the recorded moment. A recycled PID
/// fails the second check, so a stale discovery file cannot name - or stop -
/// an unrelated process.
pub fn endpoint_owner_is_live(endpoint: &DaemonEndpoint) -> bool {
    if !endpoint_is_live(endpoint.pid) {
        return false;
    }
    endpoint
        .pid_start_ticks
        .is_none_or(|recorded| process_start_ticks(endpoint.pid) == Some(recorded))
}

/// Whether the Core a discovery file names still serves its endpoint.
///
/// Where a process's start time cannot be read (macOS, other Unixes), a PID
/// the system recycled for another program still passes
/// [`endpoint_owner_is_live`], so the published address is checked too: a
/// Core publishes it only once it listens, and nothing else listens there
/// once it is gone. A file that fails this is stale, and a new Core may
/// replace it.
///
/// On Windows that address is the local socket, so finding the Core needs no
/// loopback connection; a Core from before it had one is checked at its URL.
pub fn endpoint_is_running(endpoint: &DaemonEndpoint) -> bool {
    if !endpoint_owner_is_live(endpoint) {
        return false;
    }
    #[cfg(windows)]
    if let Some(socket) = &endpoint.local_socket {
        // A failure to ask is not an answer, and the process is alive.
        return crate::local_socket::is_listening(socket).unwrap_or(true);
    }
    endpoint_accepts_connections(&endpoint.url)
}

fn endpoint_accepts_connections(url: &str) -> bool {
    const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    let Ok(addresses) = url.socket_addrs(|| None) else {
        return false;
    };
    addresses
        .iter()
        .any(|address| std::net::TcpStream::connect_timeout(address, CONNECT_TIMEOUT).is_ok())
}

/// Starts `command` detached from the terminal, so the daemon outlives the
/// TUI and the terminal that started it.
///
/// Unix starts it in a session of its own, which ignores the terminal's
/// hangup. Windows gives it a console of its own without a window, so
/// closing the terminal or pressing Ctrl+C there does not reach it and the
/// programs it runs share its hidden console instead of each opening a
/// window. It also leaves the terminal's Job object, which some terminals
/// end when they close, when that job allows it.
pub fn spawn_detached(command: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        // SAFETY: the closure runs in the child between `fork` and `exec`,
        // where it may only call async-signal-safe functions. `setsid` is
        // one, and the closure allocates nothing and touches no shared state.
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid().map_err(std::io::Error::from)?;
                Ok(())
            });
        }
        command.spawn()
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const ERROR_ACCESS_DENIED: i32 = 5;

        // A child inherits every inheritable handle, not only the three it is
        // given. Without this the daemon would hold the launcher's own output
        // open, and whoever reads that output to its end would wait for as
        // long as the daemon runs.
        windows::keep_standard_handles_private();
        let flags = CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
        command.creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB);
        match command.spawn() {
            // The terminal's job does not let processes leave it.
            Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                command.creation_flags(flags);
                command.spawn()
            }
            result => result,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        command.spawn()
    }
}

/// Asks the process at `pid` to shut down gracefully, as `vanora daemon stop`
/// does after reading the discovery file.
#[cfg(unix)]
pub fn terminate_process(pid: u32) -> Result<()> {
    let raw = i32::try_from(pid).with_context(|| format!("invalid Vanora daemon PID {pid}"))?;
    let pid = rustix::process::Pid::from_raw(raw)
        .with_context(|| format!("invalid Vanora daemon PID {raw}"))?;
    rustix::process::kill_process(pid, rustix::process::Signal::TERM)
        .with_context(|| format!("send SIGTERM to the Vanora daemon (pid {raw})"))
}

/// Asks the server at `pid` to shut down gracefully, through the event it
/// waits on ([`stop_requested`]). Windows has no signal that reaches a
/// process on another console.
#[cfg(windows)]
pub fn terminate_process(pid: u32) -> Result<()> {
    windows::request_stop(pid)
}

/// Stopping a daemon by PID needs platform signal support.
#[cfg(not(any(unix, windows)))]
pub fn terminate_process(pid: u32) -> Result<()> {
    anyhow::bail!("stopping the Vanora daemon is not supported on this platform (pid {pid})")
}

/// Returns the current effective user ID on Unix, used to target user-session
/// service managers such as `launchd`'s `gui/<uid>` domain.
pub fn current_effective_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` is always safe to call and has no failure modes.
        Some(unsafe { libc::geteuid() })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Redirects this process's standard output and standard error to `file`.
///
/// Used by `vanora daemon run --log-file` so user services write to a `0600`
/// log file created by Vanora rather than relying on supervisor-created logs.
pub fn redirect_standard_output(file: &std::fs::File) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;

        let fd = file.as_raw_fd();
        for target in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            if fd == target {
                continue;
            }
            // SAFETY: `fd` is owned by the open `file` and `target` is a valid
            // standard stream descriptor.
            if unsafe { libc::dup2(fd, target) } < 0 {
                return Err(std::io::Error::last_os_error())
                    .context("redirect daemon standard output");
            }
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        windows::redirect_standard_output(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok(())
    }
}

/// Completes when `vanora daemon stop` asks this process to shut down
/// ([`terminate_process`]). The server waits on it next to Ctrl+C.
#[cfg(windows)]
pub fn stop_requested() -> std::io::Result<impl std::future::Future<Output = ()> + Send + 'static> {
    windows::stop_requested()
}

#[cfg(windows)]
mod windows {
    use std::{
        io,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        path::Path,
        ptr,
    };

    use anyhow::{Context, Result, bail};
    use windows_sys::Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
            WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        System::{
            Console::{
                GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
            },
            Threading::{
                CreateEventW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, OpenProcess,
                PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                QueryFullProcessImageNameW, SetEvent, WaitForSingleObject,
            },
        },
    };

    pub(super) fn redirect_standard_output(file: &std::fs::File) -> Result<()> {
        let handle = file.as_raw_handle();
        for target in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: `handle` is owned by the open `file` and `target` is a
            // valid standard stream identifier.
            if unsafe { SetStdHandle(target, handle) } == 0 {
                return Err(io::Error::last_os_error()).context("redirect daemon standard output");
            }
        }
        Ok(())
    }

    /// Stop child processes from inheriting this process's own standard
    /// handles by accident. `Command` passes on duplicates of the ones a child
    /// is meant to share, so those keep working.
    pub(super) fn keep_standard_handles_private() {
        for name in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: plain calls; a missing handle is skipped, and changing
            // the flag of a live handle does not affect its use here.
            unsafe {
                let handle = GetStdHandle(name);
                if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                    SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
    }

    /// The event that asks the server with `pid` to stop, as a NUL-terminated
    /// wide string. `Local\` keeps it in the user's logon session.
    fn stop_event_name(pid: u32) -> Vec<u16> {
        format!("Local\\VanoraServerStop-{pid}")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }

    pub(super) fn runs_this_program(pid: u32) -> bool {
        let process = match open_process(pid) {
            Ok(process) => process,
            // A process of another user exists but cannot be opened.
            Err(error) => return error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32),
        };
        if !process_is_live(&process) {
            // It has exited; something still holds its handle.
            return false;
        }
        let (Some(image), Ok(current)) = (image_path(&process), std::env::current_exe()) else {
            return true;
        };
        match (Path::new(&image).file_name(), current.file_name()) {
            (Some(image), Some(current)) => image.eq_ignore_ascii_case(current),
            _ => true,
        }
    }

    fn open_process(pid: u32) -> io::Result<OwnedHandle> {
        // SAFETY: plain call; a null result is checked below.
        let process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `process` is a new handle that nothing else owns.
        Ok(unsafe { OwnedHandle::from_raw_handle(process) })
    }

    fn process_is_live(process: &OwnedHandle) -> bool {
        // SAFETY: the handle is open and has PROCESS_SYNCHRONIZE.
        (unsafe { WaitForSingleObject(process.as_raw_handle(), 0) }) == WAIT_TIMEOUT
    }

    /// The path of the program `process` runs.
    fn image_path(process: &OwnedHandle) -> Option<std::ffi::OsString> {
        use std::os::windows::ffi::OsStringExt;

        let mut buffer = vec![0_u16; 32 * 1024];
        let mut length = buffer.len() as u32;
        // SAFETY: `buffer` holds `length` wide characters, and the handle is
        // open with PROCESS_QUERY_LIMITED_INFORMATION.
        let ok = unsafe {
            QueryFullProcessImageNameW(
                process.as_raw_handle(),
                PROCESS_NAME_WIN32,
                buffer.as_mut_ptr(),
                &mut length,
            )
        };
        (ok != 0).then(|| std::ffi::OsString::from_wide(&buffer[..length as usize]))
    }

    pub(super) fn request_stop(pid: u32) -> Result<()> {
        let name = stop_event_name(pid);
        // SAFETY: `name` is NUL-terminated; a null result is checked below.
        let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if event.is_null() {
            bail!(
                "the Vanora daemon (pid {pid}) does not accept stop requests ({}); it may be older than this Vanora, so stop it with: taskkill /PID {pid}",
                io::Error::last_os_error()
            );
        }
        // SAFETY: `event` is a new handle that nothing else owns.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        // SAFETY: the handle is open with EVENT_MODIFY_STATE.
        if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("ask the Vanora daemon (pid {pid}) to stop"));
        }
        Ok(())
    }

    pub(super) fn stop_requested()
    -> io::Result<impl std::future::Future<Output = ()> + Send + 'static> {
        let name = stop_event_name(std::process::id());
        // SAFETY: `name` is NUL-terminated; a manual-reset event that starts
        // unset. A null result is checked below.
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, name.as_ptr()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `event` is a new handle that nothing else owns.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        let (sender, receiver) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("vanora-stop-request".to_owned())
            .spawn(move || {
                // SAFETY: the handle is open with SYNCHRONIZE.
                if unsafe { WaitForSingleObject(event.as_raw_handle(), INFINITE) } == WAIT_OBJECT_0
                {
                    let _ = sender.send(());
                }
            })?;
        Ok(async move {
            if receiver.await.is_err() {
                // The wait failed, so no request can arrive.
                std::future::pending::<()>().await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> DaemonEndpoint {
        DaemonEndpoint {
            url: "http://127.0.0.1:41234".to_owned(),
            additional_lan_addresses: Vec::new(),
            token: "owner-token-with-at-least-32-visible-ascii-chars".to_owned(),
            pid: std::process::id(),
            pid_start_ticks: process_start_ticks(std::process::id()),
            core_identity: Some(core_identity()),
            local_socket: None,
        }
    }

    #[test]
    fn endpoint_round_trips_through_the_discovery_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");

        assert_eq!(read_daemon_endpoint(&path).unwrap(), None);

        let written = endpoint();
        write_daemon_endpoint(&path, &written).unwrap();
        assert_eq!(read_daemon_endpoint(&path).unwrap(), Some(written.clone()));

        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored["url"], serde_json::json!(written.url));
        assert_eq!(stored["token"], serde_json::json!(written.token));
        assert_eq!(stored["pid"], serde_json::json!(written.pid));
    }

    #[test]
    fn writing_replaces_a_previous_endpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        write_daemon_endpoint(&path, &endpoint()).unwrap();
        let replacement = DaemonEndpoint {
            url: "http://127.0.0.1:41235".to_owned(),
            ..endpoint()
        };

        write_daemon_endpoint(&path, &replacement).unwrap();

        assert_eq!(
            read_daemon_endpoint(&path).unwrap(),
            Some(replacement.clone())
        );
        let names: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            [std::ffi::OsString::from("daemon.json")],
            "no staging file is left behind"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_discovery_file_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        write_daemon_endpoint(&path, &endpoint()).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }

    #[test]
    fn removing_a_missing_discovery_file_succeeds() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        remove_daemon_endpoint(&path).unwrap();

        write_daemon_endpoint(&path, &endpoint()).unwrap();
        remove_daemon_endpoint(&path).unwrap();
        assert_eq!(read_daemon_endpoint(&path).unwrap(), None);
    }

    #[test]
    fn a_recycled_pid_fails_the_recorded_start_time_check() {
        let Some(start_ticks) = process_start_ticks(std::process::id()) else {
            // Platforms without a readable start time keep the pid-only check.
            return;
        };
        let mut endpoint = endpoint();
        assert!(
            endpoint_owner_is_live(&endpoint),
            "the recorded owner is live"
        );
        endpoint.pid_start_ticks = Some(start_ticks.wrapping_add(1));
        assert!(
            !endpoint_owner_is_live(&endpoint),
            "a pid that started at another moment is not the recorded daemon"
        );
        endpoint.pid_start_ticks = None;
        assert!(
            endpoint_owner_is_live(&endpoint),
            "endpoints written before the field existed keep the old check"
        );
    }

    #[test]
    fn a_live_pid_is_reported_as_live_and_a_reaped_pid_as_stale() {
        assert!(endpoint_is_live(std::process::id()));

        let child = std::process::Command::new("true").spawn();
        let Ok(mut child) = child else {
            // `true` is unavailable; the reaped-PID case is Unix-only below.
            return;
        };
        let pid = child.id();
        child.wait().unwrap();
        assert!(!endpoint_is_live(pid), "pid {pid} was reaped");
    }

    /// Windows reuses process IDs, so a running process of another program
    /// does not count as the daemon.
    #[cfg(windows)]
    #[test]
    fn windows_rejects_a_live_pid_running_another_program() {
        let mut child = std::process::Command::new(r"C:\Windows\System32\ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let live = endpoint_is_live(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert!(!live, "ping.exe counted as the daemon");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_stop_request_reaches_the_server() {
        let stop = stop_requested().unwrap();
        terminate_process(std::process::id()).unwrap();
        stop.await;
        // A process that does not wait for requests is reported, not hung.
        let mut child = std::process::Command::new(r"C:\Windows\System32\ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        terminate_process(child.id()).expect_err("a non-waiting process must be reported");
        let _ = child.kill();
        let _ = child.wait();
    }
    #[test]
    fn old_discovery_files_without_local_endpoints_remain_readable() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        let old = serde_json::json!({
            "url": "http://127.0.0.1:41234",
            "token": "old-owner-token-with-at-least-32-visible-ascii-chars",
            "pid": std::process::id(),
            "coreIdentity": "0.1.0+core.1"
        });
        std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();

        let endpoint = read_daemon_endpoint(&path).unwrap().expect("endpoint");
        assert_eq!(endpoint.url, "http://127.0.0.1:41234");
        let discovery = read_daemon_discovery(&path).unwrap().expect("discovery");
        assert_eq!(discovery.endpoint, endpoint);
        assert!(discovery.local_endpoints.is_empty());
    }

    #[test]
    fn discovery_files_append_typed_local_endpoints_without_changing_old_fields() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        let endpoint = endpoint();
        let socket_path = directory.path().join("daemon-1000.sock");
        write_daemon_endpoint_with_local_endpoints(
            &path,
            &endpoint,
            vec![LocalEndpoint::unix(socket_path.clone())],
        )
        .unwrap();

        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored["url"], serde_json::json!(endpoint.url));
        assert_eq!(stored["token"], serde_json::json!(endpoint.token));
        assert_eq!(stored["pid"], serde_json::json!(endpoint.pid));
        assert_eq!(
            stored["localEndpoints"],
            serde_json::json!([{
                "kind": "unix",
                "path": socket_path.to_string_lossy(),
            }])
        );
        assert_eq!(LocalEndpoint::unix(socket_path.clone()).kind(), "unix");
        assert_eq!(LocalEndpoint::unix(socket_path.clone()).path(), socket_path);

        let discovery = read_daemon_discovery(&path).unwrap().unwrap();
        assert_eq!(discovery.endpoint, endpoint);
        assert_eq!(
            discovery.local_endpoints,
            vec![LocalEndpoint::unix(socket_path)]
        );

        // An old client deserializing the same document keeps its fields and
        // ignores the newer list.
        let old_client: DaemonEndpoint =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(old_client, endpoint);
        let endpoint_only = read_daemon_endpoint(&path).unwrap().unwrap();
        assert_eq!(endpoint_only, endpoint);
    }

    /// Vanora Desktop for Windows accepts nothing but the pipe in the list, so
    /// the local socket has to stay out of it.
    #[test]
    fn discovery_files_publish_windows_pipe_local_endpoint_kind() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.json");
        let socket_path = std::path::PathBuf::from(r"C:\Users\me\.vanora\run\daemon.ipc\core.sock");
        let endpoint = DaemonEndpoint {
            local_socket: Some(socket_path.clone()),
            ..endpoint()
        };
        let pipe_path = std::path::PathBuf::from(r"\\.\pipe\Vanora.Core-v1.test");
        write_daemon_endpoint_with_local_endpoints(
            &path,
            &endpoint,
            vec![LocalEndpoint::windows_pipe(pipe_path.clone())],
        )
        .unwrap();

        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            stored["localEndpoints"],
            serde_json::json!([{
                "kind": "windowsPipe",
                "path": pipe_path.to_string_lossy(),
            }])
        );
        assert_eq!(
            stored["localSocket"],
            serde_json::json!(socket_path.to_string_lossy())
        );
        let discovery = read_daemon_discovery(&path).unwrap().unwrap();
        assert_eq!(discovery.endpoint, endpoint);
        assert_eq!(
            discovery.local_endpoints,
            vec![LocalEndpoint::windows_pipe(pipe_path.clone())]
        );
        assert_eq!(
            LocalEndpoint::windows_pipe(pipe_path.clone()).kind(),
            "windowsPipe"
        );
        assert_eq!(
            LocalEndpoint::windows_pipe(pipe_path.clone()).path(),
            pipe_path
        );
    }

    #[cfg(unix)]
    #[test]
    fn discovery_directory_and_file_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let run_dir = directory.path().join("run");
        let path = run_dir.join("daemon.json");
        write_daemon_endpoint(&path, &endpoint()).unwrap();

        let directory_mode = std::fs::metadata(&run_dir).unwrap().permissions().mode();
        assert_eq!(directory_mode & 0o777, 0o700, "{directory_mode:o}");
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(file_mode & 0o777, 0o600, "{file_mode:o}");
    }
}
