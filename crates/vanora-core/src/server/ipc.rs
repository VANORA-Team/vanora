//! Local inter-process transport for the shared Core.
//!
//! On Unix the shared Core also listens on a Unix domain socket inside the
//! user's private run directory. The socket serves the exact same axum router
//! and [`crate::server::ServerState`] as the HTTP/WebSocket listeners; only the
//! transport and the peer-credential check differ.
//!
//! Other platforms do not have a local endpoint yet. Windows named pipes are
//! intentionally left unimplemented and report an explicit error instead of
//! pretending to publish a working endpoint.

/// How the server proves a request arrived over a trusted local channel.
///
/// This marker is inserted into request extensions by the Unix listener's
/// service only after the connection's peer credentials were verified. It is
/// never derived from a client-supplied header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalChannel {
    /// A verified same-user Unix domain socket connection.
    TrustedUnix,
}

impl LocalChannel {
    pub fn is_trusted(self) -> bool {
        matches!(self, Self::TrustedUnix)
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
        sync::Mutex,
        time::Duration,
    };

    use anyhow::{Context, Result, bail};
    use axum::Router;
    use tokio::{
        net::{UnixListener, UnixStream},
        sync::oneshot,
        task::JoinHandle,
    };

    use super::{CleanupOutcome, LocalChannel};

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

    enum HandoffState {
        Prepared {
            daemon_file: PathBuf,
            endpoint: PreparedUnixEndpoint,
        },
        Unavailable {
            daemon_file: PathBuf,
        },
    }

    static HANDOFF: Mutex<Option<HandoffState>> = Mutex::new(None);

    fn handoff_lock() -> std::sync::MutexGuard<'static, Option<HandoffState>> {
        HANDOFF
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Binds the endpoint for `daemon_file` and hands it to the in-process
    /// server that will publish the discovery file.
    pub fn prepare_and_register_for_daemon_file(daemon_file: &Path) -> Result<PathBuf> {
        let endpoint = prepare_endpoint_for_daemon_file(daemon_file)?;
        let path = endpoint.path().to_path_buf();
        let previous = handoff_lock().replace(HandoffState::Prepared {
            daemon_file: daemon_file.to_path_buf(),
            endpoint,
        });
        drop(previous);
        Ok(path)
    }

    /// Records that the discovery publisher could not create a local endpoint,
    /// so the in-process server must not silently bind a different one.
    pub fn mark_local_endpoint_unavailable(daemon_file: &Path) {
        let previous = handoff_lock().replace(HandoffState::Unavailable {
            daemon_file: daemon_file.to_path_buf(),
        });
        drop(previous);
    }

    /// Drops a prepared endpoint that was never handed to the server, for
    /// example when publishing the discovery file failed.
    pub fn discard_prepared_local_endpoint_for(daemon_file: &Path) {
        let mut handoff = handoff_lock();
        let matches_file = match handoff.as_ref() {
            Some(HandoffState::Prepared {
                daemon_file: stored,
                ..
            })
            | Some(HandoffState::Unavailable {
                daemon_file: stored,
            }) => stored == daemon_file,
            None => false,
        };
        if !matches_file {
            return;
        }
        let previous = handoff.take();
        drop(handoff);
        drop(previous);
    }

    enum TakeHandoff {
        Prepared(PreparedUnixEndpoint),
        Unavailable,
        None,
    }

    fn take_handoff() -> TakeHandoff {
        match handoff_lock().take() {
            Some(HandoffState::Prepared { endpoint, .. }) => TakeHandoff::Prepared(endpoint),
            Some(HandoffState::Unavailable { .. }) => TakeHandoff::Unavailable,
            None => TakeHandoff::None,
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
            if let Some(mut task) = self.task.take() {
                if tokio::time::timeout(LOCAL_SERVER_SHUTDOWN_GRACE, &mut task)
                    .await
                    .is_err()
                {
                    task.abort();
                    let _ = task.await;
                }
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

    /// Takes a listener prepared by the daemon publisher, or creates one for a
    /// loopback Core started directly (tests, embedded Core, foreground serve).
    pub(crate) fn local_server_for_serve(
        grants_database: &Path,
        loopback: bool,
        app: Router,
    ) -> Option<LocalServer> {
        let endpoint = match take_handoff() {
            TakeHandoff::Prepared(endpoint) => endpoint,
            TakeHandoff::Unavailable => return None,
            TakeHandoff::None => {
                if !loopback {
                    return None;
                }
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
                let daemon_file = crate::runtime::daemon::default_daemon_path(config_dir);
                match prepare_endpoint_for_daemon_file(&daemon_file) {
                    Ok(endpoint) => endpoint,
                    Err(error) => {
                        eprintln!("vanora: local IPC endpoint unavailable: {error:#}");
                        return None;
                    }
                }
            }
        };
        LocalServer::spawn(endpoint, app)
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
    PreparedUnixEndpoint, cleanup_stale_local_endpoint_for_daemon_file,
    discard_prepared_local_endpoint_for, local_endpoint_path_for_daemon_file,
    mark_local_endpoint_unavailable, prepare_and_register_for_daemon_file,
    prepare_endpoint_for_daemon_file,
};

#[cfg(not(unix))]
mod unsupported {
    use std::path::{Path, PathBuf};

    use anyhow::{Result, bail};
    use axum::Router;

    use super::CleanupOutcome;

    pub fn local_endpoint_path_for_daemon_file(_daemon_file: &Path) -> Result<PathBuf> {
        bail!(
            "local IPC endpoints are not implemented on this platform yet (Windows named pipes are pending)"
        )
    }

    pub fn prepare_and_register_for_daemon_file(_daemon_file: &Path) -> Result<PathBuf> {
        bail!(
            "local IPC endpoints are not implemented on this platform yet (Windows named pipes are pending)"
        )
    }

    pub fn mark_local_endpoint_unavailable(_daemon_file: &Path) {}

    pub fn discard_prepared_local_endpoint_for(_daemon_file: &Path) {}

    pub fn cleanup_stale_local_endpoint_for_daemon_file(
        _daemon_file: &Path,
    ) -> Result<CleanupOutcome> {
        bail!(
            "local IPC endpoints are not implemented on this platform yet (Windows named pipes are pending)"
        )
    }

    pub(crate) struct LocalServer;

    impl LocalServer {
        pub(crate) fn request_shutdown(&mut self) {}
        pub(crate) async fn shutdown(self) {}
    }

    pub(crate) fn local_server_for_serve(
        _grants_database: &Path,
        _loopback: bool,
        _app: Router,
    ) -> Option<LocalServer> {
        None
    }
}

#[cfg(not(unix))]
pub(crate) use unsupported::local_server_for_serve;
#[cfg(not(unix))]
pub use unsupported::{
    cleanup_stale_local_endpoint_for_daemon_file, discard_prepared_local_endpoint_for,
    local_endpoint_path_for_daemon_file, mark_local_endpoint_unavailable,
    prepare_and_register_for_daemon_file,
};

#[cfg(all(test, unix))]
mod tests {
    use std::{
        fs,
        os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
        os::unix::net::UnixListener as StdUnixListener,
        path::Path,
        time::Duration,
    };

    use anyhow::Result;
    use axum::{Router, routing::get};
    use futures_util::StreamExt;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, UnixStream},
        sync::oneshot,
        task::JoinHandle,
    };
    use tokio_tungstenite::tungstenite::Message;

    use super::unix::{TestLocalServer, TrustedUnixListener, test_current_euid};
    use super::{
        CleanupOutcome, LocalChannel, cleanup_stale_local_endpoint_for_daemon_file,
        local_endpoint_path_for_daemon_file, prepare_endpoint_for_daemon_file,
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
        let grants = directory.path().join("state.sqlite");
        let endpoint_path = local_endpoint_path_for_daemon_file(&daemon_file(directory.path()))
            .expect("endpoint path");
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let token = OWNER_TOKEN.to_owned();
        let server = tokio::spawn(serve_inner(
            listener,
            sessions,
            None,
            token.clone(),
            grants,
            ServeOptions {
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
        (directory, token, endpoint_path, stop_tx, server)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unix_socket_serves_shared_http_and_websocket_routes() {
        let (directory, token, endpoint_path, stop_tx, server) = start_test_server().await;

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
    fn endpoint_preparation_rejects_symlinks_non_sockets_and_long_paths() {
        let directory = tempfile::tempdir().expect("test directory");
        let daemon_file = daemon_file(directory.path());
        let run_dir = directory.path().join("run");
        fs::create_dir_all(&run_dir).expect("create run dir");
        fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)).expect("restrict run dir");
        let path = local_endpoint_path_for_daemon_file(&daemon_file).expect("endpoint path");
        let target = directory.path().join("target.txt");
        fs::write(&target, "keep").expect("write target");
        std::os::unix::fs::symlink(&target, &path).expect("create symlink");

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
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
        fs::remove_file(&path).unwrap();

        fs::write(&path, "not a socket").expect("write regular file");
        let error = prepare_endpoint_for_daemon_file(&daemon_file)
            .err()
            .expect("non-socket must be rejected");
        assert!(error.to_string().contains("non-socket"), "{error:#}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "not a socket");
        fs::remove_file(&path).unwrap();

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

        let stale = StdUnixListener::bind(&path).expect("bind stale socket");
        drop(stale);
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
        fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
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
        fs::remove_file(&path).unwrap();
    }
}
