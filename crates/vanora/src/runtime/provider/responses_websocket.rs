//! Interrupt a single in-flight Responses stream and validate its continuation.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use futures_util::SinkExt;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

pub(super) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The agent may drop a request immediately unless a WebSocket is currently
/// waiting for events with a known response ID. Each request owns its signal.
#[derive(Default)]
pub(crate) struct ResponseInterrupt {
    listening: AtomicBool,
    requested: Notify,
}

impl ResponseInterrupt {
    pub(crate) fn request(&self) -> bool {
        if !self.listening.load(Ordering::Acquire) {
            return false;
        }
        self.requested.notify_one();
        true
    }

    pub(super) async fn receive<T>(
        &self,
        id: Option<&str>,
        read: impl Future<Output = T>,
    ) -> Option<T> {
        if id.is_none_or(str::is_empty) {
            return Some(read.await);
        }
        self.listening.store(true, Ordering::Release);
        let result = tokio::select! {
            biased;
            () = self.requested.notified() => None,
            event = read => Some(event),
        };
        self.listening.store(false, Ordering::Release);
        result
    }
}

pub(super) async fn send_interrupt(socket: &mut Socket, id: &str) -> Result<()> {
    let frame =
        json!({"type":"response.interrupt","response_id":id,"mode":"discard_partial_items"});
    socket.send(Message::text(frame.to_string())).await?;
    Ok(())
}

/// Gateways sometimes report an unsupported continuation only in the error
/// message, with a generic code and no structured parameter name.
pub(super) fn rejects_continuation(error: &Value) -> bool {
    matches!(
        error["code"].as_str(),
        Some("previous_response_not_found" | "previous_response_id_not_found")
    ) || error["param"] == "previous_response_id"
        || error["message"]
            .as_str()
            .is_some_and(|message| message.contains("previous_response_id"))
}

/// The next request may omit only a prefix the service and client agree on.
pub(super) struct Continuation {
    pub request_body: Value,
    pub response_id: String,
    pub response_items: Vec<Value>,
}

impl Continuation {
    pub fn incremental_body(&self, full: &Value) -> Option<Value> {
        let prior = self.request_body.as_object()?;
        if full.as_object()?.len() != prior.len()
            || prior
                .iter()
                .any(|(key, value)| key != "input" && full.get(key) != Some(value))
        {
            return None;
        }
        let input = full["input"].as_array()?;
        let delta = input
            .as_slice()
            .strip_prefix(prior.get("input")?.as_array()?.as_slice())?
            .strip_prefix(self.response_items.as_slice())?;
        let mut body = full.clone();
        body["input"] = json!(delta);
        body["previous_response_id"] = json!(self.response_id);
        Some(body)
    }
}
