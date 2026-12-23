//! Bounded, single-command Firefox WebDriver BiDi transport.

use std::{collections::HashMap, time::Duration};

use crate::protocol::browser_use::{ErrorCode, Failure};
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    net::TcpStream,
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use url::Url;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_COMMAND_BYTES: usize = 256 * 1024;
const MAX_MESSAGE_BYTES: usize = 24 * 1024 * 1024;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) struct Bidi {
    socket: Option<Socket>,
    next_id: u64,
    /// While a page loads, the time by which its commands need a reply.
    pub(super) deadline: Option<Instant>,
    epochs: HashMap<String, u64>,
}

impl Bidi {
    pub(super) async fn connect(url: &Url) -> Result<Self, Failure> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        let (socket, _) = timeout(
            CONNECT_TIMEOUT,
            connect_async_with_config(url.as_str(), Some(config), true),
        )
        .await
        .map_err(|_| Failure::new(ErrorCode::LaunchFailed, "Firefox BiDi connection timed out"))?
        .map_err(|err| {
            Failure::new(
                ErrorCode::LaunchFailed,
                format!("connect to owned Firefox BiDi session: {err}"),
            )
        })?;
        let mut connection = Self {
            socket: Some(socket),
            next_id: 0,
            deadline: None,
            epochs: HashMap::new(),
        };
        connection
            .command(
                "session.subscribe",
                json!({
                    "events": [
                        "browsingContext.navigationStarted",
                        "browsingContext.fragmentNavigated",
                        "browsingContext.historyUpdated",
                        "browsingContext.contextDestroyed",
                    ],
                }),
            )
            .await?;
        Ok(connection)
    }

    pub(super) fn is_connected(&self) -> bool {
        self.socket.is_some()
    }

    pub(super) async fn close(&mut self) {
        if let Some(mut socket) = self.socket.take() {
            let _ = timeout(Duration::from_secs(1), socket.close(None)).await;
        }
    }

    pub(super) fn poll_connected(&mut self) -> bool {
        // The idle socket can close while the driver's HTTP process is still
        // alive. With exclusive access, the only outstanding replies are those
        // to commands that timed out.
        for _ in 0..32 {
            let Some(socket) = self.socket.as_mut() else {
                return false;
            };
            match socket.next().now_or_never() {
                None => break,
                Some(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
                Some(Some(Ok(Message::Text(text)))) => {
                    match serde_json::from_str::<Value>(text.as_str()) {
                        Ok(event) if event["type"] == "event" => self.observe(&event),
                        Ok(reply) if reply["id"].as_u64().is_some_and(|id| id <= self.next_id) => {}
                        _ => self.socket = None,
                    }
                }
                Some(Some(Ok(Message::Close(_)))) => {
                    // Tungstenite queues its acknowledgement when it reads Close.
                    let _ = socket.flush().now_or_never();
                    self.socket = None;
                }
                Some(_) => self.socket = None,
            }
        }
        self.is_connected()
    }

    pub(super) fn watch(&mut self, context: &str) {
        self.epochs.entry(context.to_owned()).or_insert(0);
    }

    pub(super) fn epoch(&self, context: &str) -> Option<u64> {
        self.epochs.get(context).copied()
    }

    pub(super) async fn command(&mut self, method: &str, params: Value) -> Result<Value, Failure> {
        self.next_id += 1;
        let id = self.next_id;
        let text = json!({"id": id, "method": method, "params": params}).to_string();
        if text.len() > MAX_COMMAND_BYTES {
            return Err(Failure::new(
                ErrorCode::InvalidRequest,
                "Firefox BiDi command exceeded the size limit",
            ));
        }
        // A dropped command future may leave a late acknowledgement on the socket.
        // Only a matching, complete reply makes it safe to send another command,
        // or a command that went out completely and timed out.
        let mut socket = self.socket.take().ok_or_else(|| {
            Failure::new(ErrorCode::Disconnected, "Firefox BiDi connection is closed")
        })?;
        timeout(COMMAND_TIMEOUT, socket.send(Message::Text(text.into())))
            .await
            .map_err(|_| disconnected("Firefox does not read its BiDi connection"))?
            .map_err(|err| disconnected(err.to_string()))?;
        let limit = self.deadline.map_or(COMMAND_TIMEOUT, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        });
        let reply = match timeout(limit, self.receive(&mut socket, id)).await {
            Ok(reply) => reply?,
            Err(_) => Err(Failure::unknown(
                ErrorCode::TimedOut,
                format!("Firefox did not answer {method} before the deadline"),
            )),
        };
        self.socket = Some(socket);
        reply
    }

    /// Read the reply to command `id`. The outer failure is one of the
    /// connection, which cannot be used any more then.
    async fn receive(
        &mut self,
        socket: &mut Socket,
        id: u64,
    ) -> Result<Result<Value, Failure>, Failure> {
        loop {
            let text = match socket.next().await {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Close(_))) | None => {
                    return Err(disconnected("Firefox closed its BiDi connection"));
                }
                Some(Err(err)) => return Err(disconnected(err.to_string())),
                Some(Ok(_)) => return Err(invalid("Firefox sent a non-text BiDi response")),
            };
            let mut message: Value = serde_json::from_str(text.as_str())
                .map_err(|_| invalid("Firefox sent invalid BiDi JSON"))?;
            if message["type"] == "event" {
                self.observe(&message);
                continue;
            }
            if message["id"].as_u64().is_some_and(|reply| reply < id) {
                // An earlier command timed out before this.
                continue;
            }
            if message["id"].as_u64() != Some(id) {
                return Err(invalid("Firefox returned an unmatched BiDi response"));
            }
            return match message["type"].as_str() {
                Some("success") if message["result"].is_object() => {
                    Ok(Ok(message["result"].take()))
                }
                Some("error") => Ok(Err(remote_failure(&message))),
                _ => Err(invalid("Firefox returned a malformed BiDi response")),
            };
        }
    }

    fn observe(&mut self, event: &Value) {
        let Some(context) = event["params"]["context"].as_str() else {
            return;
        };
        match event["method"].as_str() {
            Some("browsingContext.contextDestroyed") => {
                self.epochs.remove(context);
            }
            Some(
                "browsingContext.navigationStarted"
                | "browsingContext.fragmentNavigated"
                | "browsingContext.historyUpdated",
            ) => {
                if let Some(epoch) = self.epochs.get_mut(context) {
                    *epoch = epoch.saturating_add(1);
                }
            }
            _ => {}
        }
    }
}

fn disconnected(message: impl Into<String>) -> Failure {
    Failure::unknown(ErrorCode::Disconnected, message)
}

fn invalid(message: &str) -> Failure {
    Failure::unknown(ErrorCode::ProtocolError, message)
}

fn remote_failure(message: &Value) -> Failure {
    let code = match message["error"].as_str() {
        Some("no such frame" | "no such node" | "stale element reference") => {
            ErrorCode::TargetChanged
        }
        Some("unsupported operation" | "unknown command") => ErrorCode::UnsupportedAction,
        Some("invalid argument") => ErrorCode::InvalidRequest,
        Some("timeout") => ErrorCode::TimedOut,
        Some("unable to capture screen") => ErrorCode::CaptureFailed,
        _ => ErrorCode::ProtocolError,
    };
    let text: String = message["message"]
        .as_str()
        .unwrap_or("Firefox rejected the BiDi command")
        .chars()
        .take(512)
        .collect();
    Failure::new(code, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn dropping_an_inflight_command_retires_the_connection() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = Url::parse(&format!("ws://{}", listener.local_addr().unwrap())).unwrap();
        let (received, in_flight) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let subscribe = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let id = serde_json::from_str::<Value>(&subscribe).unwrap()["id"].clone();
            let reply = json!({"type": "success", "id": id, "result": {}});
            socket
                .send(Message::Text(reply.to_string().into()))
                .await
                .unwrap();
            socket.next().await.unwrap().unwrap();
            received.send(()).unwrap();
            // Keep the socket open without acknowledging the command.
            socket.next().await
        });
        let mut connection = Bidi::connect(&url).await.unwrap();
        tokio::select! {
            result = connection.command("browsingContext.getTree", json!({})) =>
                panic!("command returned before its acknowledgement: {result:?}"),
            result = in_flight => result.unwrap(),
        }
        assert!(!connection.poll_connected());
        let failure = connection
            .command("browsingContext.create", json!({}))
            .await
            .unwrap_err();
        assert_eq!(failure.code, ErrorCode::Disconnected);
        drop(connection);
        assert!(!matches!(peer.await.unwrap(), Some(Ok(Message::Text(_)))));
    }

    /// A slow page delays the reply to its navigation. The connection carries
    /// further commands, and the late reply is not taken for one of theirs.
    #[tokio::test]
    async fn a_command_that_times_out_leaves_the_connection_usable() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = Url::parse(&format!("ws://{}", listener.local_addr().unwrap())).unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut ids = Vec::new();
            for answered in [vec![0], vec![], vec![1, 2]] {
                let command = socket.next().await.unwrap().unwrap().into_text().unwrap();
                ids.push(serde_json::from_str::<Value>(&command).unwrap()["id"].clone());
                for command in answered {
                    let reply = json!({
                        "type": "success", "id": ids[command], "result": {"command": command},
                    });
                    socket
                        .send(Message::Text(reply.to_string().into()))
                        .await
                        .unwrap();
                }
            }
            socket.next().await
        });
        let mut connection = Bidi::connect(&url).await.unwrap();
        connection.deadline = Some(Instant::now());
        let slow = connection
            .command("browsingContext.navigate", json!({}))
            .await
            .unwrap_err();
        assert_eq!(slow.code, ErrorCode::TimedOut);
        assert!(connection.poll_connected());
        connection.deadline = None;
        let reply = connection
            .command("browsingContext.getTree", json!({}))
            .await
            .unwrap();
        assert_eq!(reply["command"], 2);
        drop(connection);
        let _ = peer.await.unwrap();
    }
}
