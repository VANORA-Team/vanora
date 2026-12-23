//! The server's end of the WebSockets that carry session records.
//!
//! A record with images or a long conversation can take minutes over a slow
//! connection. [`axum::extract::ws`] neither tells that a part of a message
//! arrived nor sends a message in parts, so it only checks the request here,
//! and the socket comes from the library below it.

use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};

use axum::{
    extract::{FromRequestParts, ws::WebSocketUpgrade},
    http::{StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::watch,
    time::Instant,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        handshake::derive_accept_key,
        protocol::{Role, WebSocketConfig},
    },
};

use crate::server::remote::WEBSOCKET_SUBPROTOCOL;

pub(crate) type ServerSocket = WebSocketStream<Arrivals<TokioIo<Upgraded>>>;

/// A valid request for a WebSocket. The handler checks that the client asked
/// for [`WEBSOCKET_SUBPROTOCOL`], the only one these sockets speak.
pub(crate) struct SocketUpgrade {
    upgrade: OnUpgrade,
    accept_key: String,
}

impl<S: Send + Sync> FromRequestParts<S> for SocketUpgrade {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Response> {
        let upgrade = parts.extensions.get::<OnUpgrade>().cloned();
        let key = parts.headers.get(header::SEC_WEBSOCKET_KEY).cloned();
        let _checked = <WebSocketUpgrade as FromRequestParts<S>>::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let (Some(upgrade), Some(key)) = (upgrade, key) else {
            return Err(StatusCode::BAD_REQUEST.into_response());
        };
        Ok(Self {
            upgrade,
            accept_key: derive_accept_key(key.as_bytes()),
        })
    }
}

impl SocketUpgrade {
    /// Accept the request and run `serve` once the socket is open. It also gets
    /// the time at which bytes arrived last.
    pub(crate) fn on_upgrade<Served: Future<Output = ()> + Send + 'static>(
        self,
        config: WebSocketConfig,
        serve: impl FnOnce(ServerSocket, watch::Receiver<Instant>) -> Served + Send + 'static,
    ) -> Response {
        let Self {
            upgrade,
            accept_key,
        } = self;
        tokio::spawn(async move {
            // The client may be gone before the connection changes over.
            let Ok(upgraded) = upgrade.await else {
                return;
            };
            let (arrived, last_arrival) = watch::channel(Instant::now());
            let stream = Arrivals {
                stream: TokioIo::new(upgraded),
                arrived,
            };
            let socket = WebSocketStream::from_raw_socket(stream, Role::Server, Some(config)).await;
            serve(socket, last_arrival).await;
        });
        (
            StatusCode::SWITCHING_PROTOCOLS,
            [
                (header::CONNECTION, "upgrade"),
                (header::UPGRADE, "websocket"),
                (header::SEC_WEBSOCKET_ACCEPT, accept_key.as_str()),
                (header::SEC_WEBSOCKET_PROTOCOL, WEBSOCKET_SUBPROTOCOL),
            ],
        )
            .into_response()
    }
}

/// A stream that notes when bytes arrive on it.
pub(crate) struct Arrivals<T> {
    stream: T,
    arrived: watch::Sender<Instant>,
}

impl<T: AsyncRead + Unpin> AsyncRead for Arrivals<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let filled = buffer.filled().len();
        let read = Pin::new(&mut this.stream).poll_read(context, buffer);
        if buffer.filled().len() > filled {
            this.arrived.send_replace(Instant::now());
        }
        read
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Arrivals<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(context, buffer)
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(context)
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(context)
    }
}
