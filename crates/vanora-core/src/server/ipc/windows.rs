//! The local endpoints of a Core on Windows.
//!
//! Vanora's own clients use a native `AF_UNIX` stream socket. Vanora Desktop
//! connects to a named pipe, so the Core serves one as well; it carries the
//! same API and exists only for that client. Either endpoint works without
//! the other.

use std::{
    fs::File,
    io,
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use axum::Router;
use sha2::{Digest, Sha256};
use socket2::Socket;
use tokio::{sync::oneshot, task::JoinHandle, time::Instant};
use windows::Win32::{
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_Profile, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
};
use windows_sys::Win32::{
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
        FILE_DISPOSITION_INFO, FILE_READ_ATTRIBUTES, FileAttributeTagInfo, FileDispositionInfo,
        GetFileInformationByHandle, GetFileInformationByHandleEx, SetFileInformationByHandle,
    },
    System::SystemServices::IO_REPARSE_TAG_AF_UNIX,
};

use super::{
    CleanupOutcome, LocalChannel, RegisteredEndpoints,
    windows_pipe::{PreparedPipe, TrustedWindowsPipeListener, pipe_is_live, prepare_pipe},
};
use crate::{
    local_socket::{
        self, LocalListener, LocalStream, MAX_SOCKET_PATH_BYTES, PeerCheck,
        security::{self, open_no_follow},
    },
    runtime::daemon::LocalEndpoint,
};

const LOCAL_SERVER_SHUTDOWN_GRACE: Duration = Duration::from_secs(30);
const SOCKET_FILE_NAME: &str = "core.sock";

/// Names an endpoint after its user and discovery file, so each configuration
/// of each user has its own.
pub(super) fn endpoint_hash(daemon_file: &Path) -> Result<String> {
    let owner_sid = security::current_user_sid()?;
    let absolute = std::path::absolute(daemon_file)
        .with_context(|| format!("resolve Vanora daemon file {}", daemon_file.display()))?;
    let mut normalized = absolute.to_string_lossy().replace('/', "\\");
    normalized.make_ascii_lowercase();
    let mut digest = Sha256::new();
    digest.update(owner_sid.as_bytes());
    digest.update(b"\0");
    digest.update(normalized.as_bytes());
    Ok(data_encoding::HEXLOWER.encode(&digest.finalize()[..16]))
}

/// The user's profile folder.
///
/// Local application data would be the usual place for a socket, but Windows
/// redirects new folders there for programs that run inside a packaged app,
/// such as a terminal from the Store, and cannot open a socket through the
/// redirection.
fn profile_folder() -> Result<PathBuf> {
    // The known folder is the same for every process of the user, whatever its
    // environment says.
    // SAFETY: the folder ID is a valid constant, and the returned string is
    // read before CoTaskMemFree releases it.
    unsafe {
        let folder = SHGetKnownFolderPath(&FOLDERID_Profile, KF_FLAG_DEFAULT, None)
            .context("locate the user's profile folder")?;
        let path = folder.to_string();
        CoTaskMemFree(Some(folder.as_ptr().cast()));
        Ok(PathBuf::from(
            path.context("decode the user's profile folder")?,
        ))
    }
}

/// Whether Windows can hold a socket at `path`: the address is limited in
/// length, and network shares have no local sockets.
fn fits_socket_address(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|path| path.len() <= MAX_SOCKET_PATH_BYTES && !path.starts_with(r"\\"))
}

/// The local socket for `daemon_file`, in a folder of its own next to that
/// file, or below `.vanora` in the user's profile when that path cannot be a
/// socket address.
pub fn local_endpoint_path_for_daemon_file(daemon_file: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(daemon_file)
        .with_context(|| format!("resolve Vanora daemon file {}", daemon_file.display()))?;
    let absolute = dunce::simplified(&absolute);
    let parent = absolute
        .parent()
        .context("Vanora daemon file has no parent directory")?;
    let stem = absolute
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("daemon");
    let preferred = parent.join(format!("{stem}.ipc")).join(SOCKET_FILE_NAME);
    if fits_socket_address(&preferred) {
        return Ok(preferred);
    }
    let fallback = profile_folder()?
        .join(".vanora")
        .join("ipc")
        .join(endpoint_hash(daemon_file)?)
        .join(SOCKET_FILE_NAME);
    if fits_socket_address(&fallback) {
        return Ok(fallback);
    }
    bail!(
        "no usable path for the local socket: {} and {} are too long for a Windows socket address (maximum {MAX_SOCKET_PATH_BYTES} UTF-8 bytes) or on a network share; set VANORA_DAEMON_FILE to a file in a shorter local folder",
        preferred.display(),
        fallback.display()
    )
}

/// A socket file, opened without following links and known to be a socket.
///
/// Checking and deleting go through this one handle, so another entry that
/// takes over the name meanwhile is never touched.
struct SocketFile(File);

#[derive(Clone, Copy, Eq, PartialEq)]
struct FileIdentity {
    volume: u32,
    index: (u32, u32),
}

impl SocketFile {
    fn open(path: &Path) -> Result<Option<Self>> {
        let file = match open_no_follow(path, DELETE | FILE_READ_ATTRIBUTES) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect local IPC endpoint {}", path.display()));
            }
        };
        let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: the handle is open and info is a live buffer of the size
        // passed with it.
        let read = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileAttributeTagInfo,
                (&raw mut info).cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("inspect local IPC endpoint {}", path.display()));
        }
        if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            bail!(
                "refusing to replace non-socket local IPC endpoint {}",
                path.display()
            );
        }
        if info.ReparseTag != IO_REPARSE_TAG_AF_UNIX {
            bail!(
                "refusing to use symlinked local IPC endpoint {}",
                path.display()
            );
        }
        Ok(Some(Self(file)))
    }

    fn identity(&self) -> io::Result<FileIdentity> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the handle is open and info is a valid out pointer.
        if unsafe { GetFileInformationByHandle(self.0.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(FileIdentity {
            volume: info.dwVolumeSerialNumber,
            index: (info.nFileIndexHigh, info.nFileIndexLow),
        })
    }

    fn delete(self) -> io::Result<()> {
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: the handle is open with DELETE access and info is a live
        // buffer of the size passed with it.
        let deleted = unsafe {
            SetFileInformationByHandle(
                self.0.as_raw_handle(),
                FileDispositionInfo,
                (&raw const info).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        if deleted == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Removes the socket this Core bound, and nothing a successor put there.
struct SocketGuard {
    path: PathBuf,
    identity: FileIdentity,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let Ok(Some(file)) = SocketFile::open(&self.path) else {
            return;
        };
        if file
            .identity()
            .is_ok_and(|current| current == self.identity)
            && file.delete().is_ok()
        {
            // The folder holds only the socket; it stays if it is not empty.
            if let Some(folder) = self.path.parent() {
                let _ = std::fs::remove_dir(folder);
            }
        }
    }
}

/// A listening local socket waiting to be served.
pub struct PreparedWindowsEndpoint {
    path: PathBuf,
    listener: Socket,
    guard: SocketGuard,
    /// The user whose processes may connect.
    pub(super) owner_sid: String,
}

impl PreparedWindowsEndpoint {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Binds the local socket for `daemon_file`.
///
/// This never removes an existing path: stale cleanup is performed by the
/// daemon lifecycle while holding its lock. An existing socket, a link or
/// another file is reported as an error.
pub fn prepare_endpoint_for_daemon_file(daemon_file: &Path) -> Result<PreparedWindowsEndpoint> {
    let path = local_endpoint_path_for_daemon_file(daemon_file)?;
    let folder = path.parent().context("local socket has no folder")?;
    security::ensure_private_directory(folder)?;
    if SocketFile::open(&path)?.is_some() {
        bail!(
            "local IPC endpoint {} already exists; another Core may be running",
            path.display()
        );
    }
    let listener = local_socket::listen(&path)?;
    let identity = SocketFile::open(&path)?
        .context("the local socket disappeared after binding")?
        .identity()
        .with_context(|| format!("identify the local socket {}", path.display()))?;
    Ok(PreparedWindowsEndpoint {
        path: path.clone(),
        listener,
        guard: SocketGuard { path, identity },
        owner_sid: security::current_user_sid()?,
    })
}

fn remove_stale_socket(path: &Path) -> Result<CleanupOutcome> {
    let Some(file) = SocketFile::open(path)? else {
        return Ok(CleanupOutcome::Absent);
    };
    let live = local_socket::is_listening(path)
        .with_context(|| format!("probe local IPC endpoint {}", path.display()))?;
    if live {
        return Ok(CleanupOutcome::Live);
    }
    file.delete()
        .with_context(|| format!("remove stale local IPC endpoint {}", path.display()))?;
    Ok(CleanupOutcome::Removed)
}

/// Removes the socket a Core that ended abruptly left for `daemon_file`.
/// Callers must hold the daemon lifecycle lock for that file.
///
/// Only a socket nobody listens on is removed; a live one, a link or another
/// file stays. A named pipe disappears with the Core, so it is only reported.
pub fn cleanup_stale_local_endpoint_for_daemon_file(daemon_file: &Path) -> Result<CleanupOutcome> {
    let outcome = remove_stale_socket(&local_endpoint_path_for_daemon_file(daemon_file)?)?;
    if pipe_is_live(daemon_file)? {
        return Ok(CleanupOutcome::Live);
    }
    Ok(outcome)
}

/// Everything a Core listens on locally. Dropping it removes the socket.
#[derive(Default)]
pub struct PreparedEndpoints {
    socket: Option<PreparedWindowsEndpoint>,
    pipe: Option<PreparedPipe>,
}

impl From<PreparedWindowsEndpoint> for PreparedEndpoints {
    fn from(socket: PreparedWindowsEndpoint) -> Self {
        Self {
            socket: Some(socket),
            pipe: None,
        }
    }
}

impl PreparedEndpoints {
    /// What the discovery file says about these endpoints.
    pub fn registered(&self) -> RegisteredEndpoints {
        RegisteredEndpoints {
            local_socket: self
                .socket
                .as_ref()
                .map(|socket| socket.path().to_path_buf()),
            local_endpoints: self
                .pipe
                .iter()
                .map(|pipe| LocalEndpoint::windows_pipe(pipe.path()))
                .collect(),
        }
    }

    /// Binds both endpoints. One that fails is reported and left out.
    pub fn prepare(daemon_file: &Path) -> Self {
        let socket = prepare_endpoint_for_daemon_file(daemon_file)
            .inspect_err(|error| eprintln!("vanora: local IPC endpoint unavailable: {error:#}"))
            .ok();
        let pipe = prepare_pipe(daemon_file)
            .inspect_err(|error| {
                eprintln!("vanora: local IPC pipe for Vanora Desktop unavailable: {error:#}");
            })
            .ok();
        Self { socket, pipe }
    }
}

/// Accepts connections whose process runs as the current user.
struct TrustedLocalSocketListener {
    listener: LocalListener,
    path: PathBuf,
    owner_sid: String,
}

impl axum::serve::Listener for TrustedLocalSocketListener {
    type Io = LocalStream;
    type Addr = PathBuf;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.listener.accept().await {
                Ok(stream) => match stream.check_peer(&self.owner_sid) {
                    Ok(PeerCheck::SameUser) => return (stream, self.path.clone()),
                    // A probe connects and exits; there is nothing to serve.
                    Ok(PeerCheck::Gone) => {}
                    Err(error) => {
                        eprintln!("vanora: rejecting local IPC connection: {error:#}");
                    }
                },
                Err(error) => {
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                    ) {
                        continue;
                    }
                    eprintln!("vanora: local IPC accept error: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.path.clone())
    }
}

struct ServerTask {
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl ServerTask {
    fn spawn<L>(listener: L, app: Router) -> Self
    where
        L: axum::serve::Listener,
        L::Addr: std::fmt::Debug,
    {
        let (shutdown, stop) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let result = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stop.await;
                })
                .await;
            if let Err(error) = result {
                eprintln!("vanora: local IPC server stopped: {error}");
            }
        });
        Self {
            shutdown: Some(shutdown),
            task,
        }
    }
}

/// The running listeners, and the guard that removes the socket.
pub struct LocalServer {
    servers: Vec<ServerTask>,
    _guard: Option<SocketGuard>,
}

impl LocalServer {
    pub(crate) fn spawn(endpoints: impl Into<PreparedEndpoints>, app: Router) -> Option<Self> {
        let PreparedEndpoints { socket, pipe } = endpoints.into();
        let mut servers = Vec::new();
        let mut guard = None;
        if let Some(PreparedWindowsEndpoint {
            path,
            listener,
            guard: socket_guard,
            owner_sid,
        }) = socket
        {
            match LocalListener::register(listener) {
                Ok(listener) => {
                    servers.push(ServerTask::spawn(
                        TrustedLocalSocketListener {
                            listener,
                            path,
                            owner_sid,
                        },
                        app.clone()
                            .layer(axum::Extension(LocalChannel::TrustedUnix)),
                    ));
                    guard = Some(socket_guard);
                }
                Err(error) => eprintln!(
                    "vanora: local IPC endpoint unavailable: cannot register listener with tokio: {error}"
                ),
            }
        }
        if let Some(pipe) = pipe {
            match TrustedWindowsPipeListener::register(pipe) {
                Ok(listener) => servers.push(ServerTask::spawn(
                    listener,
                    app.layer(axum::Extension(LocalChannel::TrustedWindowsPipe)),
                )),
                Err(error) => eprintln!(
                    "vanora: local IPC pipe for Vanora Desktop unavailable: cannot register listener with tokio: {error}"
                ),
            }
        }
        (!servers.is_empty()).then_some(Self {
            servers,
            _guard: guard,
        })
    }

    pub(crate) fn request_shutdown(&mut self) {
        for server in &mut self.servers {
            if let Some(shutdown) = server.shutdown.take() {
                let _ = shutdown.send(());
            }
        }
    }

    pub(crate) async fn shutdown(mut self) {
        self.request_shutdown();
        let deadline = Instant::now() + LOCAL_SERVER_SHUTDOWN_GRACE;
        for server in &mut self.servers {
            if tokio::time::timeout_at(deadline, &mut server.task)
                .await
                .is_err()
            {
                server.task.abort();
                let _ = (&mut server.task).await;
            }
        }
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        self.request_shutdown();
        for server in &self.servers {
            server.task.abort();
        }
    }
}

/// Serves the endpoints the daemon publisher prepared.
///
/// A Core that publishes no discovery file has none, such as the private Core
/// of a terminal or a headless run. No client could find its endpoints, and a
/// run that is killed would leave its socket behind.
pub(crate) fn local_server_for_serve(
    prepared: Option<PreparedEndpoints>,
    _grants_database: &Path,
    _loopback: bool,
    app: Router,
) -> Option<LocalServer> {
    LocalServer::spawn(prepared?, app)
}
