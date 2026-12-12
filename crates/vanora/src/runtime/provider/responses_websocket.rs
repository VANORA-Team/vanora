//! Interrupt a single in-flight Responses stream and validate its continuation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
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

pub(super) async fn next_text(socket: &mut Socket) -> Result<String> {
    loop {
        match socket
            .next()
            .await
            .context("Responses WebSocket closed")??
        {
            Message::Text(text) => return Ok(text.to_string()),
            Message::Binary(bytes) => return Ok(String::from_utf8(bytes.to_vec())?),
            Message::Close(_) => bail!("Responses WebSocket closed before the terminal event"),
            Message::Ping(_) => socket.flush().await?,
            Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

/// Acknowledgement alone does not retire a response. Read through its matching
/// terminal frame before sending another create on this socket. Late output
/// never reaches the transcript or the tool executor.
pub(super) async fn interrupt(socket: &mut Socket, id: &str) -> Option<Value> {
    // A gateway may accept WebSockets but ignore interrupt frames. Bound the
    // entire exchange, including writes, even if it keeps streaming deltas.
    tokio::time::timeout(Duration::from_secs(1), async {
        let frame =
            json!({"type":"response.interrupt","response_id":id,"mode":"discard_partial_items"});
        socket.send(Message::text(frame.to_string())).await.ok()?;
        let mut accepted = false;
        loop {
            let event: Value = serde_json::from_str(&next_text(socket).await.ok()?).ok()?;
            if event.get("response_id").is_some_and(|value| value != id) {
                return None;
            }
            match event["type"].as_str()? {
                "response.interrupt.accepted" if event["response_id"] == id => accepted = true,
                "response.incomplete" => {
                    let response = &event["response"];
                    return (accepted
                        && response["id"] == id
                        && response["status"] == "incomplete"
                        && response["incomplete_details"]["reason"] == "interrupted"
                        && response
                            .get("output")
                            .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty)))
                    .then(|| response.clone());
                }
                // Completed output is absent from the steered transcript. Its
                // server-side context cannot safely be used as our prefix.
                "response.output_item.done"
                | "response.interrupt.failed"
                | "response.failed"
                | "response.completed"
                | "response.done"
                | "response.cancelled"
                | "error"
                | "response.created"
                | "response.interrupt.accepted" => return None,
                _ => {}
            }
        }
    })
    .await
    .ok()
    .flatten()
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
