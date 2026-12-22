//! HTTP requests to the Core on this machine over a Windows local socket.
//!
//! `reqwest` sends over Unix domain sockets only on Unix. The rest of the
//! client builds `reqwest` requests and reads `reqwest` responses, so this
//! module takes one, sends it with `hyper` over the local socket, and returns
//! the other. Every request opens a connection of its own: that costs next to
//! nothing on a local socket, and no pooled connection can outlive a restarted
//! Core.

use std::{
    io,
    path::Path,
    pin::Pin,
    task::{Context as TaskContext, Poll, ready},
};

use anyhow::{Context, Result};
use hyper::{
    Response as HttpResponse, Uri,
    body::{Body, Bytes, Frame, Incoming, SizeHint},
    client::conn::http1,
    header::{self, HeaderValue},
};
use hyper_util::rt::TokioIo;
use reqwest::ResponseBuilderExt as _;
use tokio::{
    task::JoinHandle,
    time::{Instant, Sleep, sleep_until, timeout, timeout_at},
};

use super::{CONNECT_TIMEOUT, HTTP_READ_TIMEOUT};
use crate::local_socket::LocalStream;

pub(super) async fn connect(path: &Path) -> Result<LocalStream> {
    timeout(CONNECT_TIMEOUT, LocalStream::connect(path))
        .await
        .context("timed out connecting to the local Vanora Core")?
}

/// Send one request and return its response once the headers arrived. The body
/// streams from the socket. The time limits match the `reqwest` client's: each
/// wait for data has one, and a limit set on the request covers all of it.
pub(super) async fn execute(path: &Path, request: reqwest::Request) -> Result<reqwest::Response> {
    let url = request.url().clone();
    let deadline = request.timeout().map(|limit| Instant::now() + *limit);
    let mut request = hyper::Request::<reqwest::Body>::try_from(request)
        .context("build Vanora server request")?;
    // A request on a connection of its own names only the path; the host goes
    // in the header, as HTTP/1.1 requires.
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", |target| target.as_str());
    *request.uri_mut() = target
        .parse::<Uri>()
        .context("build Vanora server request target")?;
    request
        .headers_mut()
        .entry(header::HOST)
        .or_insert(HeaderValue::from_static("localhost"));

    let stream = connect(path).await?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
        .await
        .context("open an HTTP connection to the local Vanora Core")?;
    let connection = ConnectionTask(tokio::spawn(async move {
        // The request or the body reports a failed connection to the caller.
        let _ = connection.await;
    }));
    let response = timeout_at(limit_from_now(deadline), sender.send_request(request))
        .await
        .context("timed out waiting for the local Vanora Core")?
        .context("send a request to the local Vanora Core")?;

    let (parts, body) = response.into_parts();
    let mut builder = HttpResponse::builder()
        .status(parts.status)
        .version(parts.version)
        .url(url);
    if let Some(headers) = builder.headers_mut() {
        *headers = parts.headers;
    }
    let body = reqwest::Body::wrap(ResponseBody {
        body,
        wait: None,
        deadline,
        _connection: connection,
    });
    Ok(builder
        .body(body)
        .context("read the local Vanora Core response")?
        .into())
}

fn limit_from_now(deadline: Option<Instant>) -> Instant {
    let read = Instant::now() + HTTP_READ_TIMEOUT;
    deadline.map_or(read, |deadline| deadline.min(read))
}

/// Drives one connection. Dropping the response closes it, even when the Core
/// is still sending.
struct ConnectionTask(JoinHandle<()>);

impl Drop for ConnectionTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct ResponseBody {
    body: Incoming,
    /// Runs only while a reader waits for data.
    wait: Option<Pin<Box<Sleep>>>,
    deadline: Option<Instant>,
    _connection: ConnectionTask,
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let this = self.get_mut();
        if let Poll::Ready(frame) = Pin::new(&mut this.body).poll_frame(context) {
            this.wait = None;
            return Poll::Ready(frame.map(|frame| frame.map_err(io::Error::other)));
        }
        let deadline = this.deadline;
        let wait = this
            .wait
            .get_or_insert_with(|| Box::pin(sleep_until(limit_from_now(deadline))));
        ready!(wait.as_mut().poll(context));
        Poll::Ready(Some(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out reading from the local Vanora Core",
        ))))
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
