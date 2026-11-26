//! Bounded, single-command Firefox WebDriver BiDi transport.

use std::{collections::HashMap, time::Duration};

use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use url::Url;
use vanora_protocol::browser::{ErrorCode, Failure};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_COMMAND_BYTES: usize = 256 * 1024;
const MAX_MESSAGE_BYTES: usize = 24 * 1024 * 1024;

pub(super) struct Bidi {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    closed: bool,
    epochs: HashMap<String, u64>,
}

impl Bidi {
    pub(super) async fn connect(url: &Url) -> Result<Self, Failure> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        let (socket, _) = tokio::time::timeout(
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
            socket,
            next_id: 0,
            closed: false,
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
        !self.closed
    }

    pub(super) fn poll_connected(&mut self) -> bool {
        // The idle socket can close while the driver's HTTP process is still
        // alive. With exclusive access, there is no outstanding command reply.
        if !self.closed {
            for _ in 0..32 {
                match self.socket.next().now_or_never() {
                    None => break,
                    Some(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
                    Some(Some(Ok(Message::Text(text)))) => {
                        let event = serde_json::from_str::<Value>(text.as_str());
                        match event {
                            Ok(event) if event["type"] == "event" => self.observe(&event),
                            _ => {
                                self.closed = true;
                                break;
                            }
                        }
                    }
                    Some(_) => {
                        self.closed = true;
                        break;
                    }
                }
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
        if self.closed {
            return Err(Failure::new(
                ErrorCode::Disconnected,
                "Firefox BiDi connection is closed",
            ));
        }
        self.next_id += 1;
        let id = self.next_id;
        let text = json!({"id": id, "method": method, "params": params}).to_string();
        if text.len() > MAX_COMMAND_BYTES {
            return Err(Failure::new(
                ErrorCode::InvalidRequest,
                "Firefox BiDi command exceeded the size limit",
            ));
        }
        let response = tokio::time::timeout(COMMAND_TIMEOUT, self.exchange(id, text)).await;
        match response {
            Ok(reply) => reply,
            Err(_) => {
                self.closed = true;
                Err(Failure::unknown(
                    ErrorCode::TimedOut,
                    format!("Firefox did not answer {method} before the deadline"),
                ))
            }
        }
    }

    async fn exchange(&mut self, id: u64, text: String) -> Result<Value, Failure> {
        if let Err(err) = self.socket.send(Message::Text(text.into())).await {
            self.closed = true;
            return Err(disconnected(err.to_string()));
        }
        loop {
            let text = match self.socket.next().await {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Close(_))) | None => {
                    self.closed = true;
                    return Err(disconnected("Firefox closed its BiDi connection"));
                }
                Some(Err(err)) => {
                    self.closed = true;
                    return Err(disconnected(err.to_string()));
                }
                Some(Ok(_)) => return Err(self.invalid("Firefox sent a non-text BiDi response")),
            };
            let mut message: Value = serde_json::from_str(text.as_str())
                .map_err(|_| self.invalid("Firefox sent invalid BiDi JSON"))?;
            if message["type"] == "event" {
                self.observe(&message);
                continue;
            }
            if message["id"].as_u64() != Some(id) {
                return Err(self.invalid("Firefox returned an unmatched BiDi response"));
            }
            return match message["type"].as_str() {
                Some("success") if message["result"].is_object() => Ok(message["result"].take()),
                Some("error") => Err(remote_failure(&message)),
                _ => Err(self.invalid("Firefox returned a malformed BiDi response")),
            };
        }
    }

    fn invalid(&mut self, message: &str) -> Failure {
        self.closed = true;
        Failure::unknown(ErrorCode::ProtocolError, message)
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
