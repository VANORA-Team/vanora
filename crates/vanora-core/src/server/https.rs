//! The HTTPS listeners of a Core and what their connections may hold on to.
//!
//! Anybody on the network can connect, and the Core admits requests rather
//! than connections. A connection that sends none therefore has to end here:
//! the ones that phones leave behind, or that a device opens on purpose, would
//! otherwise use up the file descriptors every other client needs.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr, TcpListener},
    pin::Pin,
    sync::{LazyLock, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use axum_server::{
    Server,
    accept::Accept,
    tls_rustls::{RustlsAcceptor, RustlsConfig},
};
use futures_util::future::BoxFuture;
use hyper_util::rt::TokioTimer;
use socket2::{SockRef, TcpKeepalive};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::{Sleep, sleep},
};

use crate::server::sync::mutex_lock;

/// How long a connection may wait for its next request, or for the first one.
/// Vanora's own clients let go of an idle connection after 90 seconds at the
/// latest, so none of them has a request on its way when the Core closes it.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Asks a silent peer whether it is still there. One that left the network is
/// otherwise only noticed when the Core has something to send to it.
const KEEPALIVE: TcpKeepalive = TcpKeepalive::new()
    .with_time(Duration::from_secs(30))
    .with_interval(Duration::from_secs(10));
/// Connections that other computers may have open at once. Some systems give a
/// process only 256 file descriptors, which this computer's clients need too.
const MAX_CONNECTIONS: usize = 128;
/// Of those, the ones a single address may have, so that one device cannot
/// keep all others out.
const MAX_CONNECTIONS_PER_ADDRESS: usize = 64;

/// Serves HTTPS on `listener` and closes connections that nobody uses.
///
/// `for_devices` also limits how many connections other computers may have.
/// Only a user's own devices reach such a listener. Another one can have a
/// proxy in front of it that opens the connections of all its clients.
pub(crate) fn server(
    listener: TcpListener,
    tls: RustlsConfig,
    for_devices: bool,
) -> io::Result<Server<SocketAddr, Acceptor>> {
    let mut server = axum_server::from_tcp(listener)?.acceptor(Acceptor {
        tls: RustlsAcceptor::new(tls),
        for_devices,
    });
    // This limits the wait for a request's headers, which starts again when
    // the previous reply is complete. It cuts neither a slow request or reply
    // nor a WebSocket, which has left HTTP behind.
    server
        .http_builder()
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(IDLE_TIMEOUT);
    Ok(server)
}

/// Accepts the TLS connections of a [`server`].
#[derive(Clone)]
pub(crate) struct Acceptor {
    tls: RustlsAcceptor,
    for_devices: bool,
}

impl<S: Send + 'static> Accept<TcpStream, S> for Acceptor {
    type Stream = Connection<<RustlsAcceptor as Accept<TcpStream, S>>::Stream>;
    type Service = S;
    type Future = BoxFuture<'static, io::Result<(Self::Stream, S)>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let _ = SockRef::from(&stream).set_tcp_keepalive(&KEEPALIVE);
        let place = if self.for_devices {
            Place::take(&stream)
        } else {
            Ok(None)
        };
        let handshake = self.tls.accept(stream, service);
        Box::pin(async move {
            let place = place?;
            let (stream, service) = handshake.await?;
            Ok((Connection::new(stream, place), service))
        })
    }
}

/// A TLS connection that fails when nothing arrives on it at first.
///
/// The HTTP server only starts its own timer with the first byte, because it
/// has to see which version of HTTP the client speaks.
pub(crate) struct Connection<T> {
    stream: T,
    first_byte: Option<Pin<Box<Sleep>>>,
    /// Kept as long as the connection, which a WebSocket takes over.
    _place: Option<Place>,
}

impl<T> Connection<T> {
    fn new(stream: T, place: Option<Place>) -> Self {
        Self {
            stream,
            first_byte: Some(Box::pin(sleep(IDLE_TIMEOUT))),
            _place: place,
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Connection<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let read = Pin::new(&mut this.stream).poll_read(context, buffer);
        if let Some(deadline) = &mut this.first_byte {
            if read.is_pending() {
                return deadline
                    .as_mut()
                    .poll(context)
                    .map(|()| Err(io::ErrorKind::TimedOut.into()));
            }
            this.first_byte = None;
        }
        read
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Connection<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(context, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        slices: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(context, slices)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

/// How many connections each other computer has open. The process shares its
/// file descriptors among all listeners, so they share this count too.
static OPEN: LazyLock<Mutex<HashMap<IpAddr, usize>>> = LazyLock::new(Mutex::default);

/// One of the [`MAX_CONNECTIONS`], given back when dropped.
struct Place(IpAddr);

impl Place {
    /// A place for the peer of `stream`, or an error if none is left. A
    /// connection from this computer needs none, so that others cannot lock
    /// its own clients out.
    fn take(stream: &TcpStream) -> io::Result<Option<Self>> {
        let peer = stream.peer_addr()?.ip();
        if peer.is_loopback() || peer == stream.local_addr()?.ip() {
            return Ok(None);
        }
        let mut open = mutex_lock(&OPEN);
        if open.values().sum::<usize>() >= MAX_CONNECTIONS
            || open
                .get(&peer)
                .is_some_and(|held| *held >= MAX_CONNECTIONS_PER_ADDRESS)
        {
            return Err(io::Error::other("too many connections"));
        }
        *open.entry(peer).or_default() += 1;
        Ok(Some(Self(peer)))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut open = mutex_lock(&OPEN);
        if let Some(held) = open.get_mut(&self.0) {
            *held -= 1;
            if *held == 0 {
                open.remove(&self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use anyhow::Result;
    use axum::{Router, routing::get};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Notify,
        time::timeout,
    };

    use super::*;

    #[tokio::test]
    async fn a_connection_ends_between_requests_but_not_during_one() -> Result<()> {
        let keys = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        let certificate = keys.cert.pem();
        let tls = RustlsConfig::from_pem(
            certificate.clone().into_bytes(),
            keys.signing_key.serialize_pem().into_bytes(),
        )
        .await?;
        let (started, finish) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let app = Router::new().route("/", get(|| async { "quick" })).route(
            "/slow",
            get({
                let (started, finish) = (Arc::clone(&started), Arc::clone(&finish));
                move || async move {
                    started.notify_one();
                    finish.notified().await;
                    "slow"
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let url = format!("https://{}", listener.local_addr()?);
        let handle = axum_server::Handle::new();
        let serving = tokio::spawn(
            server(listener, tls, true)?
                .handle(handle.clone())
                .serve(app.into_make_service()),
        );
        let client = || -> Result<reqwest::Client> {
            Ok(reqwest::Client::builder()
                .no_proxy()
                .http1_only()
                .pool_idle_timeout(None)
                .add_root_certificate(reqwest::Certificate::from_pem(certificate.as_bytes())?)
                .build()?)
        };

        let slow = tokio::spawn(client()?.get(format!("{url}/slow")).send());
        started.notified().await;
        let idle = client()?;
        idle.get(&url).send().await?.text().await?;
        assert_eq!(handle.connection_count(), 2);

        tokio::time::pause();
        sleep(IDLE_TIMEOUT * 2).await;
        tokio::time::resume();
        assert_eq!(handle.connection_count(), 1);
        finish.notify_one();
        assert_eq!(slow.await??.text().await?, "slow");

        drop(idle);
        serving.abort();
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_connection_without_a_first_byte_times_out() -> Result<()> {
        let mut byte = [0];
        let (mut client, server) = tokio::io::duplex(1);
        let mut used = Connection::new(server, None);
        client.write_all(b"G").await?;
        used.read_exact(&mut byte).await?;
        assert!(
            timeout(IDLE_TIMEOUT * 2, used.read(&mut byte))
                .await
                .is_err()
        );

        let (_client, server) = tokio::io::duplex(1);
        let error = Connection::new(server, None)
            .read(&mut byte)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        Ok(())
    }
}
