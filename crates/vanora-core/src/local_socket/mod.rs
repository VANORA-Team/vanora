//! Native Windows local sockets: `AF_UNIX` addresses carrying `SOCK_STREAM`.
//!
//! The shared Core listens on one and terminals connect to it, so neither end
//! needs a loopback port or TLS. The standard library and Tokio offer Unix
//! domain sockets only on Unix, so this module creates them with `socket2` and
//! lets Tokio wait for them (see [`LocalStream`]).
//!
//! Windows has no `SO_PEERCRED`. Two things stand in for it: a socket is a file
//! that a client must be allowed to write, and it lives in a folder only the
//! current user can open ([`security::ensure_private_directory`]); and each end
//! checks the user the other end's process runs as before it exchanges data.

pub(crate) mod security;

use std::{
    io,
    os::windows::io::AsRawSocket,
    path::Path,
    pin::Pin,
    ptr,
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use socket2::{Domain, SockAddr, SockRef, Socket, Type};
use tokio::{
    io::{AsyncRead, AsyncWrite, Interest, ReadBuf},
    net::TcpStream,
};
use windows_sys::Win32::Networking::WinSock::{
    SIO_AF_UNIX_GETPEERPID, SOCKET, WSAEAFNOSUPPORT, WSAECONNREFUSED, WSAENETDOWN, WSAENOBUFS,
    WSAEPROTONOSUPPORT, WSAESOCKTNOSUPPORT, WSAIoctl,
};

/// The longest socket path in UTF-8 bytes: `sun_path` holds 108 including the
/// terminating NUL.
pub(crate) const MAX_SOCKET_PATH_BYTES: usize = 107;

/// How often and how long a client waits for a listener whose queue is full.
const BUSY_ATTEMPTS: u32 = 20;
const BUSY_DELAY: Duration = Duration::from_millis(25);

fn new_socket() -> io::Result<Socket> {
    Socket::new(Domain::UNIX, Type::STREAM, None)
}

/// Says what to do when Windows itself cannot create the socket. The address
/// family arrived with the `afunix` driver in Windows 10 build 17063, so the
/// first releases that have it are Windows 10 version 1803 and Windows Server
/// 2019.
fn explain(error: io::Error, action: &str, path: &Path) -> anyhow::Error {
    let unsupported = matches!(
        error.raw_os_error(),
        Some(WSAEAFNOSUPPORT | WSAEPROTONOSUPPORT | WSAESOCKTNOSUPPORT | WSAENETDOWN)
    );
    let refused = error.raw_os_error() == Some(WSAECONNREFUSED);
    let error = anyhow::Error::new(error);
    if unsupported {
        error.context(
            "this Windows does not provide local (AF_UNIX) sockets; Vanora needs Windows 10 version 1803, Windows Server 2019 or later with the afunix driver running (check `sc query afunix`)",
        )
    } else if refused {
        error.context(format!(
            "no Vanora Core is listening on the local socket {}",
            path.display()
        ))
    } else {
        error.context(format!("{action} the local socket {}", path.display()))
    }
}

/// A bound, listening socket that no async runtime knows about yet.
///
/// The caller prepares the folder first: the new socket file inherits its
/// access control, so it is private from the moment it exists.
pub(crate) fn listen(path: &Path) -> Result<Socket> {
    let open = || -> io::Result<Socket> {
        let socket = new_socket()?;
        socket.bind(&SockAddr::unix(path)?)?;
        // Winsock clamps the backlog. A client that finds the queue full gets
        // WSAENOBUFS, not WSAECONNREFUSED, so a busy Core never looks stale.
        socket.listen(i32::MAX)?;
        socket.set_nonblocking(true)?;
        Ok(socket)
    };
    open().map_err(|error| {
        if error.kind() == io::ErrorKind::AddrInUse {
            anyhow::anyhow!(
                "local IPC endpoint {} already exists; another Core may be running",
                path.display()
            )
        } else {
            explain(
                error,
                "bind (its folder must be on a local NTFS volume)",
                path,
            )
        }
    })
}

/// Whether a listener owns the socket at `path`.
///
/// A missing file and a file whose listener is gone are both refused. Any
/// other failure is an error, never "nobody is there".
pub(crate) fn is_listening(path: &Path) -> io::Result<bool> {
    match new_socket()?.connect(&SockAddr::unix(path)?) {
        Ok(()) => Ok(true),
        Err(error) => match error.raw_os_error() {
            Some(WSAECONNREFUSED) => Ok(false),
            Some(WSAENOBUFS) => Ok(true),
            _ => Err(error),
        },
    }
}

/// A connected local socket.
///
/// The inner type is Tokio's TCP stream because that is the only stream Tokio
/// registers with the Windows I/O driver. Reading, writing, half-closing and
/// readiness work on any stream socket; everything that is about TCP (peer
/// addresses, `TCP_NODELAY`) does not, so the inner stream stays private.
#[derive(Debug)]
pub(crate) struct LocalStream(TcpStream);

impl LocalStream {
    fn register(socket: Socket) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        TcpStream::from_std(socket.into()).map(Self)
    }

    /// Connect to the Core listening at `path` and check that it runs as the
    /// current user, before the caller sends it a credential.
    pub(crate) async fn connect(path: &Path) -> Result<Self> {
        security::ensure_owned_directory(path.parent().context("local socket has no folder")?)?;
        let mut attempt = 0;
        let socket = loop {
            let target = path.to_owned();
            // Connecting a local socket completes at once, but Winsock may
            // still touch the file system.
            let connected = tokio::task::spawn_blocking(move || {
                let socket = new_socket()?;
                socket.connect(&SockAddr::unix(&target)?)?;
                Ok::<_, io::Error>(socket)
            })
            .await
            .context("join the local socket connection")?;
            match connected {
                Ok(socket) => break socket,
                Err(error)
                    if error.raw_os_error() == Some(WSAENOBUFS) && attempt < BUSY_ATTEMPTS =>
                {
                    attempt += 1;
                    tokio::time::sleep(BUSY_DELAY).await;
                }
                Err(error) => return Err(explain(error, "connect to", path)),
            }
        };
        let stream = Self::register(socket)
            .with_context(|| format!("register the local socket {}", path.display()))?;
        match stream.check_peer(&security::current_user_sid()?)? {
            PeerCheck::SameUser => Ok(stream),
            PeerCheck::Gone => bail!(
                "the Vanora Core on the local socket {} has exited",
                path.display()
            ),
        }
    }

    /// Check that the process at the other end runs as the user with the SID
    /// `expected`.
    pub(crate) fn check_peer(&self, expected: &str) -> Result<PeerCheck> {
        let mut process_id = 0_u32;
        let mut returned = 0_u32;
        // SAFETY: the socket is open for the whole call, and the output buffer
        // is a live u32 whose size is passed next to it.
        let result = unsafe {
            WSAIoctl(
                self.0.as_raw_socket() as SOCKET,
                SIO_AF_UNIX_GETPEERPID,
                ptr::null(),
                0,
                (&raw mut process_id).cast(),
                size_of::<u32>() as u32,
                &mut returned,
                ptr::null_mut(),
                None,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error())
                .context("identify the process at the other end of the local socket");
        }
        security::check_process_user(process_id, expected)
    }
}

/// What a peer check found. A process of another user is an error instead.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PeerCheck {
    SameUser,
    /// The process exited, so there is nobody to talk to.
    Gone,
}

impl AsyncRead for LocalStream {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(context, buffer)
    }
}

impl AsyncWrite for LocalStream {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(context, bytes)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
        buffers: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write_vectored(context, buffers)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(context)
    }
}

/// A listening local socket registered with Tokio.
///
/// `TcpStream` only reports when the socket is ready to accept. The accept
/// itself goes through `socket2`, because `std` rejects a connection whose
/// address is not an IP address.
pub(crate) struct LocalListener(TcpStream);

impl LocalListener {
    pub(crate) fn register(socket: Socket) -> io::Result<Self> {
        TcpStream::from_std(socket.into()).map(Self)
    }

    /// Wait for the next connection. Cancelling the wait loses none.
    pub(crate) async fn accept(&self) -> io::Result<LocalStream> {
        loop {
            self.0.readable().await?;
            match self
                .0
                .try_io(Interest::READABLE, || SockRef::from(&self.0).accept())
            {
                Ok((socket, _)) => return LocalStream::register(socket),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
    }
}
