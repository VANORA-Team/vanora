//! Local inter-process transport for the shared Core.
//!
//! The shared Core also listens on a Unix domain socket that only its user can
//! open: inside the private run directory on Unix, and in a private folder of
//! its own on Windows, where the socket is native `AF_UNIX`. On Windows it
//! additionally serves a per-user, per-configuration named pipe, a
//! compatibility endpoint for Vanora Desktop. Every transport serves the exact
//! same axum router and [`crate::server::ServerState`] as the HTTP/WebSocket
//! listeners; only the transport and the peer-credential check differ.
//!
//! Other platforms do not have a local endpoint yet and report an explicit
//! error instead of pretending to publish a working endpoint.

/// How the server proves a request arrived over a trusted local channel.
///
/// This marker is inserted into request extensions by a local listener's
/// service only after the connection's peer credentials were verified. It is
/// never derived from a client-supplied header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalChannel {
    /// A verified same-user Unix domain socket connection, on any platform.
    TrustedUnix,
    /// A verified same-user Windows named pipe connection.
    TrustedWindowsPipe,
}

impl LocalChannel {
    pub fn is_trusted(self) -> bool {
        matches!(self, Self::TrustedUnix | Self::TrustedWindowsPipe)
    }
}

/// Reads the trusted local-channel marker from request extensions.
pub fn trusted_local_channel(extensions: &axum::http::Extensions) -> Option<LocalChannel> {
    extensions.get::<LocalChannel>().copied()
}

/// What happened when the daemon lifecycle tried to clean a stale endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CleanupOutcome {
    /// No endpoint existed at the path.
    Absent,
    /// A dead endpoint belonging to this configuration was removed.
    Removed,
    /// A live listener answered at the path and was left alone.
    Live,
    /// Local IPC endpoints are not implemented on this platform.
    Unsupported,
}

/// What a Core publishes in its discovery file about its local endpoints.
#[derive(Debug, Default)]
pub struct RegisteredEndpoints {
    /// See [`crate::runtime::daemon::DaemonEndpoint::local_socket`].
    pub local_socket: Option<std::path::PathBuf>,
    /// See [`crate::runtime::daemon::DaemonDiscovery::local_endpoints`].
    pub local_endpoints: Vec<crate::runtime::daemon::LocalEndpoint>,
}

#[cfg(unix)]
mod unix {
    use std::{
        fs::{self, DirBuilder, Metadata, Permissions},
        io,
        os::unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
            net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream},
        },
        path::{Path, PathBuf},
        time::Duration,
    };

    use anyhow::{Context, Result, bail};
    use axum::Router;
    use tokio::{
        net::{UnixListener, UnixStream},
        sync::oneshot,
        task::JoinHandle,
    };

    use super::{CleanupOutcome, LocalChannel, RegisteredEndpoints};
    use crate::runtime::daemon::LocalEndpoint;

    /// `sun_path` is 108 bytes including the trailing NUL on Linux/Android and
    /// 104 bytes on the BSDs and macOS.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const MAX_UNIX_SOCKET_PATH_BYTES: usize = 107;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const MAX_UNIX_SOCKET_PATH_BYTES: usize = 103;

    const LOCAL_SERVER_SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

    fn current_euid() -> u32 {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    /// The per-configuration Unix endpoint path derived from the daemon
    /// discovery file. Keeping it next to the discovery file means the daemon
    /// lifecycle lock for that file also protects this endpoint, and the user
    /// id in the name isolates endpoints even when a configuration directory
    /// is shared.
    pub fn local_endpoint_path_for_daemon_file(daemon_file: &Path) -> Result<PathBuf> {
        let parent = daemon_file
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .context("Vanora daemon file has no parent directory")?;
        let stem = daemon_file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .unwrap_or("daemon");
        Ok(parent.join(format!("{stem}-{}.sock", current_euid())))
    }

    fn validate_endpoint_path(path: &Path) -> Result<()> {
        let bytes = path.as_os_str().as_bytes();
        if bytes.is_empty() {
            bail!("local IPC endpoint path is empty");
        }
        if bytes.contains(&0) {
            bail!("local IPC endpoint path contains a NUL byte");
        }
        if bytes.len() > MAX_UNIX_SOCKET_PATH_BYTES {
            bail!(
                "local IPC endpoint path is too long for a Unix socket ({} bytes, maximum {}): {}",
                bytes.len(),
                MAX_UNIX_SOCKET_PATH_BYTES,
                path.display()
            );
        }
        Ok(())
    }

    #[derive(Clone, Copy)]
    struct DirectoryIdentity {
        dev: u64,
        ino: u64,
    }

    fn validate_directory_owner_and_type(run_dir: &Path, metadata: &Metadata) -> Result<()> {
        if metadata.file_type().is_symlink() {
            bail!(
                "refusing to use symlinked local IPC run directory {}",
                run_dir.display()
            );
        }
        if !metadata.is_dir() {
            bail!(
                "local IPC run directory is not a directory: {}",
                run_dir.display()
            );
        }
        let euid = current_euid();
        if metadata.uid() != euid {
            bail!(
                "local IPC run directory {} is owned by uid {}, expected {}",
                run_dir.display(),
                metadata.uid(),
                euid
            );
        }
        Ok(())
    }

    fn validate_private_run_dir(run_dir: &Path, metadata: &Metadata) -> Result<()> {
        validate_directory_owner_and_type(run_dir, metadata)?;
        let mode = metadata.mode() & 0o777;
        if mode != 0o700 {
            bail!(
                "local IPC run directory {} must have mode 0700, found {:o}",
                run_dir.display(),
                mode
            );
        }
        Ok(())
    }

    fn ensure_private_run_dir(run_dir: &Path) -> Result<DirectoryIdentity> {
        if let Some(parent) = run_dir
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "create parent of local IPC run directory {}",
                    run_dir.display()
                )
            })?;
        }
        match fs::symlink_metadata(run_dir) {
            Ok(metadata) => validate_directory_owner_and_type(run_dir, &metadata)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut builder = DirBuilder::new();
                builder.mode(0o700);
                match builder.create(run_dir) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("create local IPC run directory {}", run_dir.display())
                        });
                    }
                }
                let metadata = fs::symlink_metadata(run_dir).with_context(|| {
                    format!("inspect local IPC run directory {}", run_dir.display())
                })?;
                validate_directory_owner_and_type(run_dir, &metadata)?;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("inspect local IPC run directory {}", run_dir.display())
                });
            }
        }
        let metadata = fs::symlink_metadata(run_dir)
            .with_context(|| format!("inspect local IPC run directory {}", run_dir.display()))?;
        validate_directory_owner_and_type(run_dir, &metadata)?;
        if metadata.mode() & 0o777 != 0o700 {
            fs::set_permissions(run_dir, Permissions::from_mode(0o700)).with_context(|| {
                format!("restrict local IPC run directory {}", run_dir.display())
            })?;
        }
        let metadata = fs::symlink_metadata(run_dir)
            .with_context(|| format!("inspect local IPC run directory {}", run_dir.display()))?;
        validate_private_run_dir(run_dir, &metadata)?;
        Ok(DirectoryIdentity {
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }

    fn ensure_socket_path_available(path: &Path) -> Result<()> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    bail!(
                        "refusing to use symlinked local IPC endpoint {}",
                        path.display()
                    );
                }
                if metadata.file_type().is_socket() {
                    bail!(
                        "local IPC endpoint {} already exists; another Core may be running",
                        path.display()
                    );
                }
                bail!(
                    "refusing to replace non-socket local IPC endpoint {}",
                    path.display()
                );
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                Err(error).with_context(|| format!("inspect local IPC endpoint {}", path.display()))
            }
        }
    }

    fn verify_bound_socket(
        path: &Path,
        run_dir: &Path,
        expected_run: DirectoryIdentity,
        euid: u32,
    ) -> Result<(u64, u64)> {
        let run_metadata = fs::symlink_metadata(run_dir)
            .with_context(|| format!("inspect local IPC run directory {}", run_dir.display()))?;
        validate_private_run_dir(run_dir, &run_metadata)?;
        if run_metadata.dev() != expected_run.dev || run_metadata.ino() != expected_run.ino {
            bail!(
                "local IPC run directory {} changed while binding {}",
                run_dir.display(),
                path.display()
            );
        }
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("inspect bound local IPC endpoint {}", path.display()))?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_socket() {
            bail!(
                "local IPC endpoint {} is not a Unix socket after binding",
                path.display()
            );
        }
        if metadata.uid() != euid {
            bail!(
                "local IPC endpoint {} is owned by uid {}, expected {}",
                path.display(),
                metadata.uid(),
                euid
            );
        }
        if metadata.mode() & 0o777 != 0o600 {
            fs::set_permissions(path, Permissions::from_mode(0o600)).with_context(|| {
                format!("set permissions on local IPC endpoint {}", path.display())
            })?;
        }
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("inspect bound local IPC endpoint {}", path.display()))?;
        if metadata.file_type().is_symlink()
            || !metadata.file_type().is_socket()
            || metadata.uid() != euid
            || metadata.mode() & 0o777 != 0o600
        {
            bail!(
                "local IPC endpoint {} does not have private ownership and mode 0600",
                path.display()
            );
        }
        Ok((metadata.dev(), metadata.ino()))
    }

    struct SocketGuard {
        path: PathBuf,
        dev: u64,
        ino: u64,
    }

    impl Drop for SocketGuard {
        fn drop(&mut self) {
            let Ok(metadata) = fs::symlink_metadata(&self.path) else {
                return;
            };
            if metadata.file_type().is_socket()
                && metadata.dev() == self.dev
                && metadata.ino() == self.ino
            {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    /// A bound and permission-checked Unix endpoint waiting to be served.
    pub struct PreparedUnixEndpoint {
        path: PathBuf,
        listener: StdUnixListener,
        guard: SocketGuard,
        owner_uid: u32,
    }

    impl PreparedUnixEndpoint {
        pub fn path(&self) -> &Path {
            &self.path
        }
    }

    /// Binds a fresh Unix endpoint for `daemon_file`.
    ///
    /// This never removes an existing path: stale cleanup is performed by the
    /// daemon lifecycle while holding its lock. An existing live endpoint or a
    /// symlink/non-socket file is reported as an error.
    pub fn prepare_endpoint_for_daemon_file(daemon_file: &Path) -> Result<PreparedUnixEndpoint> {
        let path = local_endpoint_path_for_daemon_file(daemon_file)?;
        validate_endpoint_path(&path)?;
        let run_dir = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .context("local IPC endpoint has no parent directory")?;
        let euid = current_euid();
        let run_identity = ensure_private_run_dir(run_dir)?;
        ensure_socket_path_available(&path)?;
        let std_listener = StdUnixListener::bind(&path)
            .with_context(|| format!("bind local IPC endpoint {}", path.display()))?;
        let bound = (|| -> Result<(u64, u64)> {
            fs::set_permissions(&path, Permissions::from_mode(0o600)).with_context(|| {
                format!("set permissions on local IPC endpoint {}", path.display())
            })?;
            let identity = verify_bound_socket(&path, run_dir, run_identity, euid)?;
            std_listener
                .set_nonblocking(true)
                .context("make local IPC listener nonblocking")?;
            Ok(identity)
        })();
        let identity = match bound {
            Ok(identity) => identity,
            Err(error) => {
                if let Ok(metadata) = fs::symlink_metadata(&path)
                    && metadata.file_type().is_socket()
                    && metadata.uid() == euid
                {
                    let _ = fs::remove_file(&path);
                }
                return Err(error);
            }
        };
        Ok(PreparedUnixEndpoint {
            path: path.clone(),
            listener: std_listener,
            guard: SocketGuard {
                path,
                dev: identity.0,
                ino: identity.1,
            },
            owner_uid: euid,
        })
    }

    /// Cleans a stale endpoint for `daemon_file`. Callers must hold the daemon
    /// lifecycle lock for that file.
    ///
    /// A live listener, a symlink, a non-socket file, or a path owned by
    /// another user is never removed.
    pub fn cleanup_stale_local_endpoint_for_daemon_file(
        daemon_file: &Path,
    ) -> Result<CleanupOutcome> {
        let path = local_endpoint_path_for_daemon_file(daemon_file)?;
        validate_endpoint_path(&path)?;
        let run_dir = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .context("local IPC endpoint has no parent directory")?;
        let euid = current_euid();
        match fs::symlink_metadata(run_dir) {
            Ok(metadata) => {
                validate_directory_owner_and_type(run_dir, &metadata)?;
                if metadata.mode() & 0o777 != 0o700 {
                    fs::set_permissions(run_dir, Permissions::from_mode(0o700)).with_context(
                        || format!("restrict local IPC run directory {}", run_dir.display()),
                    )?;
                }
                let metadata = fs::symlink_metadata(run_dir).with_context(|| {
                    format!("inspect local IPC run directory {}", run_dir.display())
                })?;
                validate_private_run_dir(run_dir, &metadata)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(CleanupOutcome::Absent);
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("inspect local IPC run directory {}", run_dir.display())
                });
            }
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(CleanupOutcome::Absent);
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect local IPC endpoint {}", path.display()));
            }
        };
        if metadata.file_type().is_symlink() {
            bail!(
                "refusing to clean symlinked local IPC endpoint {}",
                path.display()
            );
        }
        if !metadata.file_type().is_socket() {
            bail!(
                "refusing to remove non-socket local IPC endpoint {}",
                path.display()
            );
        }
        if metadata.uid() != euid {
            bail!(
                "refusing to remove local IPC endpoint {} owned by uid {}, expected {}",
                path.display(),
                metadata.uid(),
                euid
            );
        }
        let dev = metadata.dev();
        let ino = metadata.ino();
        match StdUnixStream::connect(&path) {
            Ok(_stream) => Ok(CleanupOutcome::Live),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                ) =>
            {
                let current = match fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Ok(CleanupOutcome::Absent);
                    }
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("inspect local IPC endpoint {}", path.display())
                        });
                    }
                };
                if !current.file_type().is_socket()
                    || current.dev() != dev
                    || current.ino() != ino
                    || current.uid() != euid
                {
                    bail!(
                        "local IPC endpoint {} changed while checking whether it is stale",
                        path.display()
                    );
                }
                match fs::remove_file(&path) {
                    Ok(()) => Ok(CleanupOutcome::Removed),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        Ok(CleanupOutcome::Absent)
                    }
                    Err(error) => Err(error).with_context(|| {
                        format!("remove stale local IPC endpoint {}", path.display())
                    }),
                }
            }
            Err(error) => {
                Err(error).with_context(|| format!("probe local IPC endpoint {}", path.display()))
            }
        }
    }

    /// Everything a Core listens on locally. Dropping it removes the socket.
    #[derive(Default)]
    pub struct PreparedEndpoints {
        socket: Option<PreparedUnixEndpoint>,
    }

    impl PreparedEndpoints {
        /// Binds the endpoint for `daemon_file`. A failure is reported and
        /// leaves the endpoint out.
        pub fn prepare(daemon_file: &Path) -> Self {
            let socket = prepare_endpoint_for_daemon_file(daemon_file)
                .inspect_err(|error| eprintln!("vanora: local IPC endpoint unavailable: {error:#}"))
                .ok();
            Self { socket }
        }

        /// What the discovery file says about these endpoints.
        pub fn registered(&self) -> RegisteredEndpoints {
            RegisteredEndpoints {
                local_socket: None,
                local_endpoints: self
                    .socket
                    .iter()
                    .map(|socket| LocalEndpoint::unix(socket.path()))
                    .collect(),
            }
        }
    }

    pub(crate) struct TrustedUnixListener {
        listener: UnixListener,
        owner_uid: u32,
    }

    impl TrustedUnixListener {
        pub(crate) fn new(listener: UnixListener, owner_uid: u32) -> Self {
            Self {
                listener,
                owner_uid,
            }
        }
    }

    impl axum::serve::Listener for TrustedUnixListener {
        type Io = UnixStream;
        type Addr = tokio::net::unix::SocketAddr;

        async fn accept(&mut self) -> (Self::Io, Self::Addr) {
            loop {
                match self.listener.accept().await {
                    Ok((stream, address)) => match stream.peer_cred() {
                        Ok(credentials) if credentials.uid() == self.owner_uid => {
                            return (stream, address);
                        }
                        Ok(credentials) => {
                            eprintln!(
                                "vanora: rejecting local IPC connection from uid {} (expected {})",
                                credentials.uid(),
                                self.owner_uid
                            );
                        }
                        Err(error) => {
                            eprintln!("vanora: cannot read local IPC peer credentials: {error}");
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
            self.listener.local_addr()
        }
    }

    /// A running Unix listener task and the guard that removes its socket.
    pub struct LocalServer {
        shutdown: Option<oneshot::Sender<()>>,
        task: Option<JoinHandle<()>>,
        _guard: SocketGuard,
    }

    impl LocalServer {
        pub(crate) fn spawn(endpoint: PreparedUnixEndpoint, app: Router) -> Option<Self> {
            let PreparedUnixEndpoint {
                path: _,
                listener,
                guard,
                owner_uid,
            } = endpoint;
            let listener = match UnixListener::from_std(listener) {
                Ok(listener) => listener,
                Err(error) => {
                    eprintln!(
                        "vanora: local IPC endpoint unavailable: cannot register listener with tokio: {error}"
                    );
                    return None;
                }
            };
            let unix_app = app.layer(axum::Extension(LocalChannel::TrustedUnix));
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            let task = tokio::spawn(async move {
                let listener = TrustedUnixListener::new(listener, owner_uid);
                let result = axum::serve(listener, unix_app)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await;
                if let Err(error) = result {
                    eprintln!("vanora: local IPC server stopped: {error}");
                }
            });
            Some(Self {
                shutdown: Some(shutdown_tx),
                task: Some(task),
                _guard: guard,
            })
        }

        pub(crate) fn request_shutdown(&mut self) {
            if let Some(shutdown) = self.shutdown.take() {
                let _ = shutdown.send(());
            }
        }

        pub(crate) async fn shutdown(mut self) {
            self.request_shutdown();
            if let Some(mut task) = self.task.take()
                && tokio::time::timeout(LOCAL_SERVER_SHUTDOWN_GRACE, &mut task)
                    .await
                    .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }

    impl Drop for LocalServer {
        fn drop(&mut self) {
            self.request_shutdown();
            if let Some(task) = self.task.take() {
                task.abort();
            }
        }
    }

    /// Serves the endpoints the daemon publisher prepared, or creates one for a
    /// loopback Core started directly (tests, embedded Core, foreground serve).
    pub(crate) fn local_server_for_serve(
        prepared: Option<PreparedEndpoints>,
        grants_database: &Path,
        loopback: bool,
        app: Router,
    ) -> Option<LocalServer> {
        let endpoints = match prepared {
            Some(endpoints) => endpoints,
            None if !loopback => return None,
            None => {
                let Some(config_dir) = grants_database
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                else {
                    eprintln!(
                        "vanora: local IPC endpoint disabled: {} has no configuration directory",
                        grants_database.display()
                    );
                    return None;
                };
                PreparedEndpoints::prepare(&crate::runtime::daemon::default_daemon_path(config_dir))
            }
        };
        LocalServer::spawn(endpoints.socket?, app)
    }

    #[cfg(test)]
    pub(crate) fn test_current_euid() -> u32 {
        current_euid()
    }
    #[cfg(test)]
    pub(crate) use LocalServer as TestLocalServer;
}

#[cfg(unix)]
pub(crate) use unix::local_server_for_serve;
#[cfg(unix)]
pub use unix::{
    PreparedEndpoints, PreparedUnixEndpoint, cleanup_stale_local_endpoint_for_daemon_file,
    local_endpoint_path_for_daemon_file, prepare_endpoint_for_daemon_file,
};

#[cfg(windows)]
mod windows;

/// The named pipe that Vanora Desktop connects to on Windows.
///
/// Released Desktops know no other local endpoint there, and refuse a
/// discovery file that lists one, so the pipe stays until they do. Vanora's
/// own clients use the local socket in [`windows`].
#[cfg(windows)]
mod windows_pipe {
    use std::{
        io,
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle},
        },
        path::{Path, PathBuf},
        ptr,
        time::Duration,
    };

    use anyhow::{Context, Result, bail};
    use tokio::net::windows::named_pipe::NamedPipeServer;
    use windows_sys::Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, INVALID_HANDLE_VALUE,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
            FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
        },
        System::Pipes::{
            CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
            PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
        },
    };

    use super::windows::endpoint_hash;
    use crate::local_socket::{
        PeerCheck,
        security::{SecurityDescriptor, check_process_user, current_user_sid},
    };

    /// Client access rights granted by the local Core pipe DACL: read/write
    /// the byte stream, query attributes/security, and synchronize. It excludes
    /// DELETE, WRITE_DAC, and WRITE_OWNER. Windows maps GENERIC_READ and
    /// GENERIC_WRITE to these specific rights, so tokio's default named-pipe
    /// client opens with this mask.
    ///
    /// The mask includes FILE_APPEND_DATA, which shares the
    /// FILE_CREATE_PIPE_INSTANCE bit for named pipes. The same user SID is
    /// needed to create subsequent server instances, so a same-user client
    /// cannot be denied that bit without also denying the server's own
    /// listener replenishment. The DACL still restricts every client to the
    /// current user SID, and PIPE_REJECT_REMOTE_CLIENTS rejects SMB clients.
    pub const WINDOWS_LOCAL_PIPE_CLIENT_ACCESS: u32 = FILE_GENERIC_READ | FILE_GENERIC_WRITE;

    const PIPE_BUFFER_SIZE: u32 = 64 * 1024;
    const PIPE_PREFIX: &str = r"\\.\pipe\";

    fn validate_pipe_path(path: &Path) -> Result<()> {
        let text = path
            .to_str()
            .context("local IPC pipe path is not valid UTF-8")?;
        if text.contains('\0') {
            bail!("local IPC pipe path contains a NUL byte");
        }
        let Some(name) = text.strip_prefix(PIPE_PREFIX) else {
            bail!(
                "local IPC pipe path must start with {}: {}",
                PIPE_PREFIX,
                path.display()
            );
        };
        if name.is_empty() {
            bail!("local IPC pipe name is empty");
        }
        if text.len() > 255 {
            bail!(
                "local IPC pipe path is too long ({} bytes, maximum 255): {}",
                text.len(),
                path.display()
            );
        }
        Ok(())
    }

    fn wide_path(path: &Path) -> Result<Vec<u16>> {
        validate_pipe_path(path)?;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            bail!("local IPC pipe path contains a NUL byte");
        }
        wide.push(0);
        Ok(wide)
    }

    /// The per-configuration, per-user Windows named pipe path derived from
    /// the daemon discovery file.
    fn pipe_path_for_daemon_file(daemon_file: &Path) -> Result<PathBuf> {
        let hash = endpoint_hash(daemon_file)?;
        Ok(PathBuf::from(format!(r"\\.\pipe\Vanora.Core-v1.{hash}")))
    }

    fn create_pipe_handle(path: &Path, owner_sid: &str, first: bool) -> Result<OwnedHandle> {
        let descriptor = SecurityDescriptor::from_sddl(&format!(
            "O:{owner_sid}D:P(A;;0x{WINDOWS_LOCAL_PIPE_CLIENT_ACCESS:08x};;;{owner_sid})"
        ))?;
        let attributes = descriptor.attributes();
        let wide_name = wide_path(path)?;
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let pipe_mode =
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        // SAFETY: wide_name is NUL-terminated, attributes points to a live
        // security descriptor for the duration of the call, and the returned
        // handle is adopted by OwnedHandle below.
        let handle = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                open_mode,
                pipe_mode,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_BUFFER_SIZE,
                PIPE_BUFFER_SIZE,
                0,
                &attributes,
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            let error = io::Error::last_os_error();
            let code = error.raw_os_error().map(|code| code as u32);
            if first && matches!(code, Some(ERROR_ACCESS_DENIED) | Some(ERROR_PIPE_BUSY)) {
                bail!(
                    "local IPC endpoint {} already exists; another Core may be running",
                    path.display()
                );
            }
            return Err(error)
                .with_context(|| format!("create local IPC pipe endpoint {}", path.display()));
        }
        // SAFETY: CreateNamedPipeW returned a fresh owned handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    fn create_tokio_pipe(path: &Path, owner_sid: &str, first: bool) -> Result<NamedPipeServer> {
        let handle = create_pipe_handle(path, owner_sid, first)?;
        let raw = handle.into_raw_handle();
        // SAFETY: the handle is an overlapped named pipe server handle that
        // nothing else owns; Tokio takes ownership even when registration fails.
        unsafe { NamedPipeServer::from_raw_handle(raw) }
            .with_context(|| format!("register local IPC pipe {} with tokio", path.display()))
    }

    fn verify_pipe_client(pipe: &NamedPipeServer, expected_sid: &str) -> Result<PeerCheck> {
        let mut process_id = 0u32;
        // SAFETY: pipe is a connected server handle and process_id is valid.
        if unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut process_id) } == 0 {
            return Err(io::Error::last_os_error())
                .context("identify the local IPC pipe client process");
        }
        check_process_user(process_id, expected_sid)
    }

    /// A bound and DACL-checked Windows named pipe waiting to be served.
    pub(crate) struct PreparedPipe {
        path: PathBuf,
        listener: OwnedHandle,
        owner_sid: String,
    }

    impl PreparedPipe {
        pub(super) fn path(&self) -> &Path {
            &self.path
        }
    }

    /// Binds a fresh Windows named pipe endpoint for `daemon_file`.
    ///
    /// The first instance uses FILE_FLAG_FIRST_PIPE_INSTANCE so an existing
    /// live endpoint is never replaced. The pipe DACL is protected and grants
    /// access only to the current user SID, and PIPE_REJECT_REMOTE_CLIENTS
    /// rejects SMB clients.
    pub(super) fn prepare_pipe(daemon_file: &Path) -> Result<PreparedPipe> {
        let path = pipe_path_for_daemon_file(daemon_file)?;
        let owner_sid = current_user_sid()?;
        let listener = create_pipe_handle(&path, &owner_sid, true)?;
        Ok(PreparedPipe {
            path,
            listener,
            owner_sid,
        })
    }

    /// Whether a Core serves the pipe for `daemon_file`. Named pipes are kernel
    /// objects that disappear with their last handle, so there is never a
    /// stale one to remove.
    pub(super) fn pipe_is_live(daemon_file: &Path) -> Result<bool> {
        let wide_name = wide_path(&pipe_path_for_daemon_file(daemon_file)?)?;
        // SAFETY: wide_name is NUL-terminated and the remaining arguments are
        // valid for a local pipe existence probe.
        let handle = unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                FILE_READ_ATTRIBUTES,
                0,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE && !handle.is_null() {
            // SAFETY: CreateFileW returned a fresh owned handle; dropping it
            // closes the probe connection immediately.
            let _handle = unsafe { OwnedHandle::from_raw_handle(handle) };
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        let code = error.raw_os_error().map(|code| code as u32);
        match code {
            Some(ERROR_FILE_NOT_FOUND) => Ok(false),
            Some(ERROR_PIPE_BUSY) | Some(ERROR_ACCESS_DENIED) => Ok(true),
            _ => Err(error).context("probe local IPC pipe endpoint"),
        }
    }

    pub(super) struct TrustedWindowsPipeListener {
        current: Option<NamedPipeServer>,
        path: PathBuf,
        owner_sid: String,
    }

    impl TrustedWindowsPipeListener {
        /// Hand the prepared pipe to the current Tokio runtime.
        pub(super) fn register(pipe: PreparedPipe) -> io::Result<Self> {
            let raw = pipe.listener.into_raw_handle();
            // SAFETY: the handle is an overlapped named pipe server handle that
            // nothing else owns; Tokio takes ownership even on registration failure.
            let first = unsafe { NamedPipeServer::from_raw_handle(raw) }?;
            Ok(Self {
                current: Some(first),
                path: pipe.path,
                owner_sid: pipe.owner_sid,
            })
        }
    }

    impl axum::serve::Listener for TrustedWindowsPipeListener {
        type Io = NamedPipeServer;
        type Addr = PathBuf;

        async fn accept(&mut self) -> (Self::Io, Self::Addr) {
            loop {
                let pipe = match self.current.take() {
                    Some(pipe) => pipe,
                    None => match create_tokio_pipe(&self.path, &self.owner_sid, false) {
                        Ok(pipe) => pipe,
                        Err(error) => {
                            eprintln!(
                                "vanora: local IPC pipe accept error: cannot create pipe instance: {error:#}"
                            );
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    },
                };
                match pipe.connect().await {
                    Ok(()) => {
                        // Keep one listening instance available before handing
                        // the connected pipe to axum.
                        match create_tokio_pipe(&self.path, &self.owner_sid, false) {
                            Ok(next) => self.current = Some(next),
                            Err(error) => eprintln!(
                                "vanora: cannot prepare next local IPC pipe instance: {error:#}"
                            ),
                        }
                        match verify_pipe_client(&pipe, &self.owner_sid) {
                            Ok(PeerCheck::SameUser) => return (pipe, self.path.clone()),
                            Ok(PeerCheck::Gone) => {
                                let _ = pipe.disconnect();
                            }
                            Err(error) => {
                                eprintln!("vanora: rejecting local IPC pipe connection: {error:#}");
                                let _ = pipe.disconnect();
                            }
                        }
                    }
                    Err(error) => {
                        if matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionRefused
                                | io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::ConnectionReset
                        ) {
                            continue;
                        }
                        eprintln!("vanora: local IPC pipe accept error: {error}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }

        fn local_addr(&self) -> io::Result<Self::Addr> {
            Ok(self.path.clone())
        }
    }
}

#[cfg(windows)]
pub(crate) use windows::local_server_for_serve;
#[cfg(windows)]
pub use windows::{
    PreparedEndpoints, PreparedWindowsEndpoint, cleanup_stale_local_endpoint_for_daemon_file,
    local_endpoint_path_for_daemon_file, prepare_endpoint_for_daemon_file,
};
#[cfg(windows)]
pub use windows_pipe::WINDOWS_LOCAL_PIPE_CLIENT_ACCESS;

#[cfg(not(any(unix, windows)))]
mod unsupported {
    use std::path::{Path, PathBuf};

    use anyhow::{Result, bail};
    use axum::Router;

    use super::{CleanupOutcome, RegisteredEndpoints};

    pub fn local_endpoint_path_for_daemon_file(_daemon_file: &Path) -> Result<PathBuf> {
        bail!("local IPC endpoints are not implemented on this platform yet")
    }

    /// Everything a Core listens on locally: nothing on this platform.
    #[derive(Default)]
    pub struct PreparedEndpoints;

    impl PreparedEndpoints {
        pub fn prepare(_daemon_file: &Path) -> Self {
            eprintln!(
                "vanora: local IPC endpoint unavailable: not implemented on this platform yet"
            );
            Self
        }

        pub fn registered(&self) -> RegisteredEndpoints {
            RegisteredEndpoints::default()
        }
    }

    pub fn cleanup_stale_local_endpoint_for_daemon_file(
        _daemon_file: &Path,
    ) -> Result<CleanupOutcome> {
        bail!("local IPC endpoints are not implemented on this platform yet")
    }

    pub(crate) struct LocalServer;

    impl LocalServer {
        pub(crate) fn request_shutdown(&mut self) {}
        pub(crate) async fn shutdown(self) {}
    }

    pub(crate) fn local_server_for_serve(
        _prepared: Option<PreparedEndpoints>,
        _grants_database: &Path,
        _loopback: bool,
        _app: Router,
    ) -> Option<LocalServer> {
        None
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) use unsupported::local_server_for_serve;
#[cfg(not(any(unix, windows)))]
pub use unsupported::{
    PreparedEndpoints, cleanup_stale_local_endpoint_for_daemon_file,
    local_endpoint_path_for_daemon_file,
};

#[cfg(all(test, any(unix, windows)))]
mod tests {
    #[cfg(unix)]
    use std::os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::UnixListener as StdUnixListener,
    };
    use std::{fs, path::Path, time::Duration};

    use anyhow::Result;
    use axum::{Router, routing::get};
    use futures_util::StreamExt;
    #[cfg(unix)]
    use tokio::net::UnixStream;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
        task::JoinHandle,
    };
    use tokio_tungstenite::tungstenite::Message;

    #[cfg(unix)]
    use super::unix::{TestLocalServer, TrustedUnixListener, test_current_euid};
    #[cfg(windows)]
    use super::windows::LocalServer as TestLocalServer;
    #[cfg(windows)]
    use crate::local_socket::{LocalStream as UnixStream, MAX_SOCKET_PATH_BYTES, security};

    /// Creates the folder a socket goes in, as a Core does before it binds.
    fn create_socket_folder(path: &Path) {
        let folder = path.parent().expect("socket folder");
        #[cfg(unix)]
        {
            fs::create_dir_all(folder).expect("create run dir");
            fs::set_permissions(folder, fs::Permissions::from_mode(0o700))
                .expect("restrict run dir");
        }
        #[cfg(windows)]
        security::ensure_private_directory(folder).expect("create socket folder");
    }

    /// Leaves a socket file behind that nobody listens on, as a crash does.
    fn leave_stale_socket(path: &Path) {
        create_socket_folder(path);
        #[cfg(unix)]
        drop(StdUnixListener::bind(path).expect("bind stale socket"));
        #[cfg(windows)]
        drop(crate::local_socket::listen(path).expect("bind stale socket"));
    }

    /// Puts a link at `path`. Windows lets every user create a junction, but
    /// not a symbolic link.
    fn link(target: &Path, path: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, path).expect("create symlink");
        #[cfg(windows)]
        {
            let created = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(path)
                .arg(target)
                .output()
                .expect("run mklink");
            assert!(created.status.success(), "{created:?}");
        }
    }

    fn unlink(path: &Path) {
        #[cfg(unix)]
        fs::remove_file(path).expect("remove symlink");
        #[cfg(windows)]
        fs::remove_dir(path).expect("remove junction");
    }

    use super::{
        CleanupOutcome, LocalChannel, PreparedEndpoints,
        cleanup_stale_local_endpoint_for_daemon_file, local_endpoint_path_for_daemon_file,
        prepare_endpoint_for_daemon_file,
    };
    use crate::runtime::{SessionStore, ThinkingSelection};
    use crate::server::sessions::test_config::test_config;
    use crate::server::{ServeOptions, SessionManager, serve_inner};

    const OWNER_TOKEN: &str = "unix-socket-integration-test-owner-token";
    const WAIT: Duration = Duration::from_secs(10);

    fn daemon_file(directory: &Path) -> std::path::PathBuf {
        directory.join("run").join("daemon.json")
    }

    async fn unix_http(path: &Path, request: &str) -> String {
        let mut stream = UnixStream::connect(path)
            .await
            .expect("connect unix socket");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write HTTP request");
        let mut response = Vec::new();
        tokio::time::timeout(WAIT, stream.read_to_end(&mut response))
            .await
            .expect("HTTP response timeout")
            .expect("read HTTP response");
        String::from_utf8_lossy(&response).into_owned()
    }

    async fn tcp_http(address: std::net::SocketAddr, request: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect tcp socket");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write HTTP request");
        let mut response = Vec::new();
        tokio::time::timeout(WAIT, stream.read_to_end(&mut response))
            .await
            .expect("HTTP response timeout")
            .expect("read HTTP response");
        String::from_utf8_lossy(&response).into_owned()
    }

    async fn unix_websocket(
        path: &Path,
        token: &str,
    ) -> tokio_tungstenite::WebSocketStream<UnixStream> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = "ws://localhost/v2/sessions/events"
            .into_client_request()
            .expect("websocket request");
        request.headers_mut().insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        request.headers_mut().insert(
            axum::http::header::SEC_WEBSOCKET_PROTOCOL,
            "vanora.sessions.v1".parse().unwrap(),
        );
        let stream = UnixStream::connect(path)
            .await
            .expect("connect unix socket");
        let (websocket, response) = tokio_tungstenite::client_async(request, stream)
            .await
            .expect("websocket handshake over Unix socket");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SWITCHING_PROTOCOLS
        );
        websocket
    }

    async fn start_test_server() -> (
        tempfile::TempDir,
        String,
        std::path::PathBuf,
        std::net::SocketAddr,
        oneshot::Sender<()>,
        JoinHandle<Result<()>>,
    ) {
        let directory = tempfile::tempdir().expect("test directory");
        let sessions = SessionManager::new(
            SessionStore::project(directory.path()),
            test_config(
                directory.path(),
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
        );
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("loopback address");
        let grants = directory.path().join("state.sqlite");
        let daemon_file = daemon_file(directory.path());
        let endpoint_path =
            local_endpoint_path_for_daemon_file(&daemon_file).expect("endpoint path");
        // A Core on Unix makes this endpoint itself when nobody prepared one.
        let local_endpoints = cfg!(windows).then(|| PreparedEndpoints::prepare(&daemon_file));
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let token = OWNER_TOKEN.to_owned();
        let server = tokio::spawn(serve_inner(
            listener,
            sessions,
            None,
            token.clone(),
            grants,
            ServeOptions {
                local_endpoints,
                shutdown: Some(Box::pin(async move {
                    let _ = stop_rx.await;
                })),
                ..ServeOptions::default()
            },
        ));
        let deadline = tokio::time::Instant::now() + WAIT;
        while !endpoint_path.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "local IPC endpoint was not created at {}",
                endpoint_path.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (directory, token, endpoint_path, address, stop_tx, server)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unix_socket_serves_shared_http_and_websocket_routes() {
        let (directory, token, endpoint_path, _address, stop_tx, server) =
            start_test_server().await;

        let health = unix_http(
            &endpoint_path,
            "GET /v2/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(health.starts_with("HTTP/1.1 200"), "{health}");
        assert!(health.contains("\"status\":\"ok\""), "{health}");

        let unauthorized = unix_http(
            &endpoint_path,
            "GET /v2/access HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(unauthorized.starts_with("HTTP/1.1 401"), "{unauthorized}");

        let authorized = unix_http(
            &endpoint_path,
            &format!(
                "GET /v2/access HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(authorized.starts_with("HTTP/1.1 200"), "{authorized}");
        assert!(authorized.contains("\"kind\":\"owner\""), "{authorized}");

        let mut websocket = unix_websocket(&endpoint_path, &token).await;
        let message = tokio::time::timeout(WAIT, websocket.next())
            .await
            .expect("websocket frame timeout")
            .expect("websocket closed")
            .expect("websocket frame");
        match message {
            Message::Text(text) => {
                let event: crate::protocol::SessionListEvent =
                    serde_json::from_str(&text).expect("session list event");
                assert!(matches!(
                    event,
                    crate::protocol::SessionListEvent::SessionsChanged { .. }
                ));
            }
            other => panic!("unexpected websocket frame: {other:?}"),
        }
        let _ = websocket.close(None).await;
        drop(websocket);

        let _ = stop_tx.send(());
        tokio::time::timeout(WAIT, server)
            .await
            .expect("server shutdown timeout")
            .expect("join server")
            .expect("server result");
        assert!(
            !endpoint_path.exists(),
            "the local IPC socket is removed when the server stops"
        );
        drop(directory);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loopback_and_unix_serve_same_owner_identity_and_session_routes() {
        let (directory, token, endpoint_path, address, stop_tx, server) = start_test_server().await;
        let request = format!(
            "GET /v2/access HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        );
        let unix_response = unix_http(&endpoint_path, &request).await;
        let tcp_response = tcp_http(address, &request).await;
        assert!(unix_response.starts_with("HTTP/1.1 200"), "{unix_response}");
        assert!(tcp_response.starts_with("HTTP/1.1 200"), "{tcp_response}");
        assert!(
            unix_response.contains("\"kind\":\"owner\""),
            "{unix_response}"
        );
        assert!(
            tcp_response.contains("\"kind\":\"owner\""),
            "{tcp_response}"
        );

        let _ = stop_tx.send(());
        tokio::time::timeout(WAIT, server)
            .await
            .expect("server shutdown timeout")
            .expect("join server")
            .expect("server result");
        drop(directory);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loopback_and_unix_clients_share_owner_identity_concurrently() {
        let (directory, token, endpoint_path, address, stop_tx, server) = start_test_server().await;
        let request = format!(
            "GET /v2/access HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        );
        let (unix_response, tcp_response) = tokio::join!(
            unix_http(&endpoint_path, &request),
            tcp_http(address, &request),
        );
        for response in [&unix_response, &tcp_response] {
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert!(response.contains("\"kind\":\"owner\""), "{response}");
        }
        let _ = stop_tx.send(());
        tokio::time::timeout(WAIT, server)
            .await
            .expect("server shutdown timeout")
            .expect("join server")
            .expect("server result");
        drop(directory);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_peer_local_unix_serves_http_and_session_websocket() {
        let (directory, token, endpoint_path, _address, stop_tx, server) =
            start_test_server().await;
        let peer = crate::remote::RemotePeer::local_unix(&endpoint_path, &token)
            .expect("build local Unix peer");
        let health = peer.health().await.expect("health over Unix socket");
        assert_eq!(health.protocol_version, crate::protocol::PROTOCOL_VERSION);
        let access = peer.access().await.expect("access over Unix socket");
        assert!(access.is_owner());
        let session_id = peer
            .create_session()
            .await
            .expect("create session over Unix socket");
        let connection = peer
            .connect_session(&session_id)
            .await
            .expect("connect session WebSocket over Unix socket");
        assert_eq!(connection.session_id(), session_id);
        // A Core's refusal reaches the caller with its status and error code.
        let missing = crate::runtime::SessionId::new().to_string();
        let error = peer
            .session_snapshot(&missing)
            .await
            .expect_err("an unknown session has no snapshot");
        assert_eq!(
            error
                .downcast_ref::<crate::remote::RemoteServerHttpError>()
                .expect("HTTP error")
                .status(),
            404
        );
        let _ = stop_tx.send(());
        tokio::time::timeout(WAIT, server)
            .await
            .expect("server shutdown timeout")
            .expect("join server")
            .expect("server result");
        drop(directory);
    }

    async fn local_channel_probe(channel: Option<axum::Extension<LocalChannel>>) -> &'static str {
        match channel {
            Some(axum::Extension(channel)) if channel.is_trusted() => "trusted-unix",
            _ => "none",
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unix_connections_are_marked_trusted_local_and_headers_cannot_spoof_it() {
        let directory = tempfile::tempdir().expect("test directory");
        let daemon_file = daemon_file(directory.path());
        let endpoint = prepare_endpoint_for_daemon_file(&daemon_file).expect("prepare endpoint");
        let endpoint_path = endpoint.path().to_path_buf();
        let app = Router::new().route("/probe", get(local_channel_probe));
        let local = TestLocalServer::spawn(endpoint, app.clone()).expect("spawn local server");

        let unix_response = unix_http(
            &endpoint_path,
            "GET /probe HTTP/1.1\r\nHost: localhost\r\nx-vanora-local-channel: unix\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(unix_response.contains("trusted-unix"), "{unix_response}");

        let tcp = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind tcp listener");
        let address = tcp.local_addr().expect("tcp address");
        let tcp_server = tokio::spawn(async move {
            let _ = axum::serve(tcp, app).await;
        });
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("connect tcp");
        stream
            .write_all(
                b"GET /probe HTTP/1.1\r\nHost: localhost\r\nx-vanora-local-channel: unix\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("write tcp request");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .await
            .expect("read tcp response");
        let response = String::from_utf8_lossy(&response);
        assert!(response.contains("none"), "{response}");
        assert!(!response.contains("trusted-unix"), "{response}");
        tcp_server.abort();
        let _ = tcp_server.await;
        local.shutdown().await;
        assert!(!endpoint_path.exists());
    }

    /// Desktop connects to the pipe while terminals use the socket, so a Core
    /// has to serve both.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn windows_core_serves_the_socket_and_the_desktop_pipe() {
        let directory = tempfile::tempdir().expect("test directory");
        let endpoints = PreparedEndpoints::prepare(&daemon_file(directory.path()));
        let registered = endpoints.registered();
        let socket = registered.local_socket.expect("local socket");
        let [pipe] = registered.local_endpoints.as_slice() else {
            panic!("expected only the pipe: {:?}", registered.local_endpoints);
        };
        assert_eq!(pipe.kind(), "windowsPipe");
        let app = Router::new().route("/probe", get(local_channel_probe));
        let local = TestLocalServer::spawn(endpoints, app).expect("serve both endpoints");

        let request = "GET /probe HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        assert!(unix_http(&socket, request).await.contains("trusted-unix"));
        let mut client = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(pipe.path())
            .expect("open the pipe");
        client
            .write_all(request.as_bytes())
            .await
            .expect("write HTTP request");
        let mut response = Vec::new();
        let _ = tokio::time::timeout(WAIT, client.read_to_end(&mut response))
            .await
            .expect("HTTP response timeout");
        let response = String::from_utf8_lossy(&response);
        assert!(response.contains("trusted-unix"), "{response}");
        drop(client);
        local.shutdown().await;
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn windows_listener_rejects_connections_from_another_user() {
        let directory = tempfile::tempdir().expect("test directory");
        let mut endpoint = prepare_endpoint_for_daemon_file(&daemon_file(directory.path()))
            .expect("prepare endpoint");
        // The local system account, which this test does not run as.
        endpoint.owner_sid = "S-1-5-18".to_owned();
        let path = endpoint.path().to_path_buf();
        let app = Router::new().route("/probe", get(|| async { "ok" }));
        let local = TestLocalServer::spawn(endpoint, app).expect("spawn local server");
        let mut stream = UnixStream::connect(&path).await.expect("connect");
        let _ = stream
            .write_all(b"GET /probe HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await;
        let mut buffer = [0_u8; 128];
        let read = tokio::time::timeout(WAIT, stream.read(&mut buffer))
            .await
            .expect("reject timeout");
        assert!(
            matches!(read, Ok(0) | Err(_)),
            "a process of another user received a response: {}",
            String::from_utf8_lossy(&buffer)
        );
        local.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unix_listener_rejects_connections_from_another_uid() {
        let directory = tempfile::tempdir().expect("test directory");
        let path = directory.path().join("reject.sock");
        let std_listener = StdUnixListener::bind(&path).expect("bind raw socket");
        std_listener.set_nonblocking(true).expect("nonblocking");
        let listener = tokio::net::UnixListener::from_std(std_listener).expect("tokio listener");
        let wrong_uid = test_current_euid().wrapping_add(1);
        let trusted = TrustedUnixListener::new(listener, wrong_uid);
        let app = Router::new().route("/probe", get(|| async { "ok" }));
        let server = tokio::spawn(async move {
            let _ = axum::serve(trusted, app).await;
        });
        let mut stream = UnixStream::connect(&path)
            .await
            .expect("connect to raw socket");
        let _ = stream
            .write_all(b"GET /probe HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await;
        let mut buffer = [0_u8; 128];
        let read = tokio::time::timeout(WAIT, stream.read(&mut buffer))
            .await
            .expect("reject timeout");
        match read {
            Ok(0) | Err(_) => {}
            Ok(length) => panic!(
                "a peer with the wrong uid received a response: {}",
                String::from_utf8_lossy(&buffer[..length])
            ),
        }
        server.abort();
        let _ = server.await;
    }

    /// The socket has no permissions of its own to set: it has to inherit them
    /// from a folder that lets nobody else in, whatever the parent allows.
    #[cfg(windows)]
    #[test]
    fn windows_endpoint_admits_only_its_user_and_cleans_its_socket_on_drop() {
        let directory = tempfile::tempdir().expect("test directory");
        let endpoint = prepare_endpoint_for_daemon_file(&daemon_file(directory.path()))
            .expect("prepare endpoint");
        let path = endpoint.path().to_path_buf();
        let only_this_user = [security::current_user_sid().expect("current user")];
        for entry in [path.parent().expect("socket folder"), path.as_path()] {
            assert_eq!(
                security::allowed_sids(entry).expect("read the DACL"),
                only_this_user,
                "{}",
                entry.display()
            );
        }
        drop(endpoint);
        assert!(!path.exists(), "socket file is removed when dropped");
    }

    /// Names outside ASCII are ordinary on Windows.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn windows_unicode_folders_get_a_working_socket() {
        let directory = tempfile::tempdir().expect("test directory");
        let daemon_file = directory.path().join("用户 目录").join("daemon.json");
        let endpoint = prepare_endpoint_for_daemon_file(&daemon_file).expect("prepare endpoint");
        let path = endpoint.path().to_path_buf();
        assert!(path.starts_with(daemon_file.parent().unwrap()));
        let app = Router::new().route("/probe", get(local_channel_probe));
        let local = TestLocalServer::spawn(endpoint, app).expect("spawn local server");
        let response = unix_http(
            &path,
            "GET /probe HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(response.contains("trusted-unix"), "{response}");
        local.shutdown().await;
    }

    /// The socket of a discovery file in a long folder goes to the profile of
    /// whoever runs this test, so only its path is checked.
    #[cfg(windows)]
    #[test]
    fn windows_long_folders_get_a_socket_path_of_their_own_that_fits() {
        let directory = tempfile::tempdir().expect("test directory");
        let long = directory.path().join("a".repeat(120));
        let paths = ["daemon.json", "other.json"].map(|name| {
            local_endpoint_path_for_daemon_file(&long.join(name)).expect("endpoint path")
        });
        for path in &paths {
            assert!(!path.starts_with(&long), "{}", path.display());
            assert!(path.to_str().unwrap().len() <= MAX_SOCKET_PATH_BYTES);
        }
        assert_ne!(paths[0], paths[1]);
    }

    #[cfg(unix)]
    #[test]
    fn endpoint_has_private_permissions_and_cleans_its_socket_on_drop() {
        let directory = tempfile::tempdir().expect("test directory");
        let daemon_file = daemon_file(directory.path());
        let endpoint = prepare_endpoint_for_daemon_file(&daemon_file).expect("prepare endpoint");
        let path = endpoint.path().to_path_buf();
        let run_dir = path.parent().expect("run dir");
        let euid = test_current_euid();

        let run_metadata = fs::symlink_metadata(run_dir).expect("run dir metadata");
        assert_eq!(run_metadata.mode() & 0o777, 0o700, "run dir must be 0700");
        assert_eq!(run_metadata.uid(), euid);

        let socket_metadata = fs::symlink_metadata(&path).expect("socket metadata");
        assert!(socket_metadata.file_type().is_socket());
        assert_eq!(socket_metadata.mode() & 0o777, 0o600);
        assert_eq!(socket_metadata.uid(), euid);

        drop(endpoint);
        assert!(!path.exists(), "socket file is removed when dropped");
    }

    #[test]
    fn endpoint_preparation_rejects_symlinks_and_non_sockets() {
        let directory = tempfile::tempdir().expect("test directory");
        let daemon_file = daemon_file(directory.path());
        let path = local_endpoint_path_for_daemon_file(&daemon_file).expect("endpoint path");
        create_socket_folder(&path);
        let target = directory.path().join("target");
        fs::create_dir(&target).expect("create target");
        fs::write(target.join("file"), "keep").expect("write target");
        link(&target, &path);

        let error = prepare_endpoint_for_daemon_file(&daemon_file)
            .err()
            .expect("symlink must be rejected");
        assert!(error.to_string().contains("symlink"), "{error:#}");
        assert!(
            fs::symlink_metadata(&path)
                .expect("symlink still exists")
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(target.join("file")).unwrap(), "keep");
        unlink(&path);

        fs::write(&path, "not a socket").expect("write regular file");
        let error = prepare_endpoint_for_daemon_file(&daemon_file)
            .err()
            .expect("non-socket must be rejected");
        assert!(error.to_string().contains("non-socket"), "{error:#}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "not a socket");
        fs::remove_file(&path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn endpoint_preparation_rejects_long_paths() {
        let directory = tempfile::tempdir().expect("test directory");
        let long_directory = directory.path().join("a".repeat(200));
        let long_daemon_file = long_directory.join("daemon.json");
        let error = prepare_endpoint_for_daemon_file(&long_daemon_file)
            .err()
            .expect("long path must be rejected");
        assert!(error.to_string().contains("too long"), "{error:#}");
        assert!(
            !long_directory.exists(),
            "validation happens before creating directories"
        );
    }

    #[test]
    fn duplicate_preparation_is_rejected_and_stale_cleanup_is_safe() {
        let directory = tempfile::tempdir().expect("test directory");
        let daemon_file = daemon_file(directory.path());
        let path = local_endpoint_path_for_daemon_file(&daemon_file).expect("endpoint path");

        let first = prepare_endpoint_for_daemon_file(&daemon_file).expect("first endpoint");
        let error = prepare_endpoint_for_daemon_file(&daemon_file)
            .err()
            .expect("duplicate endpoint must fail");
        assert!(error.to_string().contains("already exists"), "{error:#}");
        assert_eq!(
            cleanup_stale_local_endpoint_for_daemon_file(&daemon_file).expect("cleanup live"),
            CleanupOutcome::Live,
            "a live endpoint is not removed"
        );
        drop(first);
        assert!(!path.exists());

        leave_stale_socket(&path);
        assert!(path.exists());
        assert_eq!(
            cleanup_stale_local_endpoint_for_daemon_file(&daemon_file).expect("cleanup stale"),
            CleanupOutcome::Removed
        );
        assert!(!path.exists());
        assert_eq!(
            cleanup_stale_local_endpoint_for_daemon_file(&daemon_file).expect("cleanup absent"),
            CleanupOutcome::Absent
        );

        let target = directory.path().join("target");
        fs::create_dir(&target).unwrap();
        link(&target, &path);
        assert!(
            cleanup_stale_local_endpoint_for_daemon_file(&daemon_file).is_err(),
            "cleanup must not follow or remove symlinks"
        );
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        unlink(&path);
    }
}
