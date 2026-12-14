//! WebSocket transport shared by the two OpenAI Responses adapters.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use super::{
    PreferredTransport, ProviderCallContext, ProviderRequestOptions, ProviderResponse,
    callbacks::{StreamEventCallback, TextCallback},
    openai::{ResponseAssistantInputItemsParams, response_assistant_input_items},
    responses_stream::ResponseStream,
};
use crate::runtime::{AssistantStreamEvent, model::Completion};
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Url, header::HeaderMap};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{net::TcpStream, sync::Notify, time::Instant};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

const CONNECT_TIMEOUT_MS: u64 = 15_000;
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
// Retire connections before the service's one-hour limit can interrupt a turn.
const MAX_AGE: Duration = Duration::from_secs(45 * 60);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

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

    async fn receive<T>(&self, id: Option<&str>, read: impl Future<Output = T>) -> Option<T> {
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

/// Gateways sometimes report an unsupported continuation only in the error
/// message, with a generic code and no structured parameter name.
fn rejects_continuation(error: &Value) -> bool {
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
    request_body: Value,
    response_id: String,
    response_items: Vec<Value>,
}

impl Continuation {
    fn incremental_body(&self, full: &Value) -> Option<Value> {
        let prior = self.request_body.as_object()?;
        let current = full.as_object()?;
        // The output budget applies only to the next generation. It may shrink
        // or disappear as context grows without changing the stored prefix.
        if prior.keys().chain(current.keys()).any(|key| {
            !matches!(key.as_str(), "input" | "max_output_tokens")
                && prior.get(key) != current.get(key)
        }) {
            return None;
        }
        let input = full["input"].as_array()?;
        let delta = input
            .as_slice()
            .strip_prefix(prior.get("input")?.as_array()?.as_slice())?
            .strip_prefix(self.response_items.as_slice())?;
        // Avoid cloning the entire transcript just to replace it with the suffix.
        let mut body = Value::Object(
            current
                .iter()
                .filter(|(key, _)| *key != "input")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        body["input"] = Value::Array(delta.to_vec());
        body["previous_response_id"] = json!(self.response_id);
        Some(body)
    }
}

pub(super) fn start_once<'a>(
    emit: &'a mut StreamEventCallback<'_>,
) -> impl FnMut(AssistantStreamEvent) -> Result<()> + 'a {
    // Reconnecting or falling back to HTTP before the first event must
    // not start a second assistant message.
    let mut started = false;
    move |event| {
        if matches!(event, AssistantStreamEvent::Start) {
            if started {
                return Ok(());
            }
            started = true;
        }
        emit(event)
    }
}

// The adapter owns the cache, so a provider change or a dropped client cannot
// accidentally reuse another account's socket or its HTTP fallback decision.
#[derive(Default)]
pub(super) struct WebSocketPool {
    sessions: Arc<Mutex<HashMap<CacheKey, Slot>>>,
}

type CacheKey = [u8; 32];

enum Slot {
    Busy,
    Idle(Box<Connection>),
    Http,
}

struct Connection {
    socket: Socket,
    connected: Instant,
    last_used: Instant,
    continuation: Option<Continuation>,
}

pub(super) struct Reservation<'a> {
    pool: &'a WebSocketPool,
    key: Option<CacheKey>,
    cached: Option<Box<Connection>>,
}

impl WebSocketPool {
    pub fn reserve(
        &self,
        endpoint: &str,
        headers: &HeaderMap,
        session_id: Option<&str>,
    ) -> Option<Reservation<'_>> {
        let mut reservation = Reservation {
            pool: self,
            key: None,
            cached: None,
        };
        let Some(session) = session_id.filter(|id| !id.is_empty()) else {
            return Some(reservation);
        };
        // Hash effective handshake headers, including any per-request auth or
        // tenant overrides. Only the digest remains after the request ends.
        let mut digest = Sha256::new();
        let mut add = |value: &[u8]| {
            digest.update(value.len().to_be_bytes());
            digest.update(value);
        };
        add(endpoint.as_bytes());
        add(session.as_bytes());
        let ordered: BTreeMap<_, _> = headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_bytes()))
            .collect();
        for (name, value) in ordered {
            add(name.as_bytes());
            add(value);
        }
        let key = digest.finalize().into();
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        match sessions.get(&key) {
            Some(Slot::Http) => return None,
            // A concurrent call gets a private connection and cannot take
            // ownership of the main conversation's continuation.
            Some(Slot::Busy) => return Some(reservation),
            _ => {}
        }
        reservation.key = Some(key);
        if let Some(Slot::Idle(previous)) = sessions.insert(key, Slot::Busy)
            && previous.last_used.elapsed() < IDLE_TIMEOUT
            && previous.connected.elapsed() < MAX_AGE
        {
            reservation.cached = Some(previous);
        }
        Some(reservation)
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        // A dropped future can leave unread events on its socket. Only a
        // successfully settled response explicitly returns it to the pool.
        if let Some(key) = self.key {
            self.pool
                .sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&key);
        }
    }
}

impl Reservation<'_> {
    fn fallback(mut self) {
        if let Some(key) = self.key.take() {
            self.pool
                .sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key, Slot::Http);
        }
    }

    pub fn keep(mut self, socket: Socket, connected: Instant, continuation: Option<Continuation>) {
        let Some(key) = self.key.take() else { return };
        let last_used = Instant::now();
        self.pool
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                key,
                Slot::Idle(Box::new(Connection {
                    socket,
                    connected,
                    last_used,
                    continuation,
                })),
            );
        let sessions = Arc::downgrade(&self.pool.sessions);
        tokio::spawn(async move {
            tokio::time::sleep(IDLE_TIMEOUT).await;
            if let Some(sessions) = sessions.upgrade() {
                let mut sessions = sessions.lock().unwrap_or_else(PoisonError::into_inner);
                if matches!(sessions.get(&key), Some(Slot::Idle(c)) if c.last_used == last_used) {
                    sessions.remove(&key);
                }
            }
        });
    }
}

pub(super) struct WebSocketRequest<'a> {
    pub endpoint: &'a str,
    pub headers: HeaderMap,
    pub body: &'a Value,
    pub session_id: Option<&'a str>,
    pub allow_continuation: bool,
    pub options: &'a ProviderRequestOptions,
    pub context: &'a ProviderCallContext,
    pub interrupt: &'a ResponseInterrupt,
    pub grammar: &'a BTreeMap<String, String>,
    pub message_index: usize,
    pub prepare_frame: Option<fn(&mut Value)>,
    pub send_interrupt: bool,
    pub io_timeout_ms: Option<u64>,
}

impl WebSocketRequest<'_> {
    fn cancelled(&self) -> bool {
        self.options
            .signal
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
    }

    async fn wait<T>(
        &self,
        operation: impl Future<Output = Result<T>>,
        ms: Option<u64>,
    ) -> Result<T> {
        let timed = async {
            if let Some(ms) = ms.filter(|ms| *ms > 0) {
                tokio::time::timeout(Duration::from_millis(ms), operation)
                    .await
                    .with_context(|| format!("Responses WebSocket timed out after {ms}ms"))?
            } else {
                operation.await
            }
        };
        if let Some(signal) = &self.options.signal {
            tokio::select! {
                biased;
                _ = signal.cancelled() => bail!("Responses WebSocket request was aborted"),
                result = timed => result,
            }
        } else {
            timed.await
        }
    }

    async fn connect(&self) -> Result<(Socket, ProviderResponse)> {
        let mut url = Url::parse(self.endpoint)?;
        let scheme = match url.scheme() {
            "http" => "ws",
            "https" => "wss",
            other => bail!("unsupported Responses WebSocket URL scheme {other:?}"),
        };
        url.set_scheme(scheme)
            .map_err(|_| anyhow::anyhow!("invalid WebSocket URL"))?;
        let mut request = url.as_str().into_client_request()?;
        // Keep the upgrade headers and fresh key generated for each handshake.
        request.headers_mut().extend(self.headers.clone());
        // Keep the large handshake future out of the nested timeout and cancellation
        // futures. The agent already polls them deep on the worker's stack.
        let handshake = Box::pin(async { Ok(connect_async(request).await?) });
        let (socket, response) = self
            .wait(
                handshake,
                Some(
                    self.options
                        .websocket_connect_timeout_ms
                        .unwrap_or(CONNECT_TIMEOUT_MS),
                ),
            )
            .await?;
        let metadata = ProviderResponse {
            status: response.status().as_u16(),
            status_text: response.status().canonical_reason().map(str::to_owned),
            headers: response
                .headers()
                .iter()
                .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_owned())))
                .collect(),
        };
        Ok((socket, metadata))
    }

    async fn read(&self, socket: &mut Socket) -> Result<Message> {
        self.wait(
            async {
                socket
                    .next()
                    .await
                    .context("Responses WebSocket closed before completion")?
                    .context("read Responses WebSocket stream")
            },
            self.io_timeout_ms,
        )
        .await
    }

    async fn send(&self, socket: &mut Socket, frame: Message) -> Result<()> {
        self.wait(
            async {
                socket
                    .send(frame)
                    .await
                    .context("send Responses WebSocket frame")
            },
            self.io_timeout_ms,
        )
        .await
    }

    fn frame(&self, mut body: Value) -> Value {
        body["type"] = json!("response.create");
        if let Some(prepare) = self.prepare_frame {
            prepare(&mut body);
        }
        body
    }

    fn continuation(&self, completion: &Completion, item_count: usize) -> Option<Continuation> {
        let id = completion
            .response_id
            .as_deref()
            .filter(|s| !s.is_empty())?;
        if completion.responses_compaction.is_some()
            || self.body.get("previous_response_id").is_some()
        {
            return None;
        }
        let ProviderCallContext {
            provider,
            api,
            model,
        } = self.context;
        let replay = completion.to_pi_assistant_message(
            provider,
            api,
            model,
            None,
            &completion.text,
            0,
            None,
        );
        let mut response_items =
            response_assistant_input_items(ResponseAssistantInputItemsParams {
                provider,
                api,
                model,
                message_index: self.message_index,
                text: &completion.text,
                tool_calls: &completion.tool_calls,
                replay: Some(&replay),
                grammar_tool_input_properties: self.grammar,
            })
            .ok()?;
        if self.body["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|t| t["type"] == "tool_search"))
        {
            for item in &mut response_items {
                super::responses_tools::native_search_call(item);
            }
        }
        // Never elide a prefix when a server item has no transcript representation.
        (item_count == response_items.len()).then(|| Continuation {
            request_body: self.body.clone(),
            response_id: id.to_owned(),
            response_items,
        })
    }

    /// Return None to fall back to HTTP before generation. A partially
    /// consumed response belongs to the agent's normal retry policy.
    pub async fn complete(
        &self,
        pool: &WebSocketPool,
        on_text: &mut TextCallback<'_>,
        on_event: &mut StreamEventCallback<'_>,
    ) -> Result<Option<Completion>> {
        let Some(mut reservation) = pool.reserve(self.endpoint, &self.headers, self.session_id)
        else {
            return Ok(None);
        };
        let cached_context = self.allow_continuation
            && self.options.disable_continuation != Some(true)
            && reservation.key.is_some()
            && self.options.transport != Some(PreferredTransport::Websocket);
        let mut retried_limit = false;
        'attempt: loop {
            let (mut socket, connected, continuation) = match reservation.cached.take() {
                Some(prior) => (prior.socket, prior.connected, prior.continuation),
                None => {
                    let (socket, metadata) = match self.connect().await {
                        Ok(result) => result,
                        Err(error) if self.cancelled() => return Err(error),
                        Err(_) => {
                            reservation.fallback();
                            return Ok(None);
                        }
                    };
                    if let Some(hook) = &self.options.on_response {
                        self.wait(hook(&metadata, self.context), None)
                            .await
                            .context("Responses WebSocket handshake hook")?;
                    }
                    (socket, Instant::now(), None)
                }
            };
            let incremental = continuation
                .filter(|_| cached_context)
                .and_then(|previous| previous.incremental_body(self.body));
            if super::cache_trace::enabled() {
                log::info!(
                    "vanora cache websocket continuation={}",
                    incremental.is_some()
                );
            }
            let mut can_replay_delta = incremental.is_some();
            let frame = self.frame(incremental.unwrap_or_else(|| self.body.clone()));
            if let Err(error) = self
                .send(&mut socket, Message::text(frame.to_string()))
                .await
            {
                if self.cancelled() {
                    return Err(error);
                }
                reservation.fallback();
                return Ok(None);
            }
            on_event(AssistantStreamEvent::Start)?;
            let mut stream = ResponseStream::new(
                self.grammar,
                self.context,
                self.body["service_tier"].as_str(),
            );
            let mut saw_event = false;
            while !stream.terminal {
                let id = stream.response_id.as_deref().filter(|_| !stream.draining);
                let Some(next) = self.interrupt.receive(id, self.read(&mut socket)).await else {
                    let id = id.context("missing response ID for steering")?;
                    stream.draining = true;
                    // Only Codex Lite or a custom endpoint can receive the
                    // interrupt frame. Other official responses drain naturally.
                    if self.send_interrupt {
                        let interrupt = json!({
                            "type": "response.interrupt",
                            "response_id": id,
                            "mode": "discard_partial_items"
                        });
                        if let Err(error) = self
                            .send(&mut socket, Message::text(interrupt.to_string()))
                            .await
                        {
                            stream.record_stream_error(error, self.cancelled());
                        }
                    }
                    continue;
                };
                let event = match next {
                    Ok(Message::Text(text)) => serde_json::from_str::<Value>(&text)
                        .context("parse Responses WebSocket event"),
                    Ok(Message::Binary(bytes)) => serde_json::from_slice(&bytes)
                        .context("parse Responses WebSocket binary event"),
                    Ok(Message::Ping(payload)) => {
                        match self.send(&mut socket, Message::Pong(payload)).await {
                            Ok(()) => continue,
                            Err(error) => Err(error),
                        }
                    }
                    Ok(Message::Pong(_) | Message::Frame(_)) => continue,
                    Ok(Message::Close(frame)) => Err(anyhow::anyhow!(
                        "Responses WebSocket closed{}",
                        frame
                            .map(|frame| format!(" ({}: {})", u16::from(frame.code), frame.reason))
                            .unwrap_or_default()
                    )),
                    Err(error) => Err(error),
                };
                let payload = match event {
                    Ok(payload) => payload,
                    Err(error) => {
                        // A malformed event is a protocol error. Replaying it
                        // through HTTP could repeat generation on the server.
                        if !saw_event && !self.cancelled() && !error.is::<serde_json::Error>() {
                            reservation.fallback();
                            return Ok(None);
                        }
                        stream.record_stream_error(error, self.cancelled());
                        break;
                    }
                };
                if let Some(hook) = &self.options.on_provider_stream_event {
                    self.wait(hook(&payload, self.context), None)
                        .await
                        .context("Responses WebSocket stream event hook")?;
                }
                let kind = payload["type"].as_str();
                if !stream.draining && matches!(kind, Some("error" | "response.failed")) {
                    let error = payload
                        .get("error")
                        .or_else(|| payload.pointer("/response/error"))
                        .unwrap_or(&payload);
                    // Some gateways acknowledge creation before checking the
                    // previous ID. A new socket can only send the full history.
                    if can_replay_delta
                        && (rejects_continuation(error) || rejects_continuation(&payload))
                    {
                        continue 'attempt;
                    }
                    if !saw_event
                        && (error["code"] == "websocket_connection_limit_reached"
                            || payload["code"] == "websocket_connection_limit_reached")
                    {
                        if !retried_limit {
                            retried_limit = true;
                            continue 'attempt;
                        }
                        reservation.fallback();
                        return Ok(None);
                    }
                    if !saw_event
                        && self.body.get("context_management").is_some()
                        && (error["param"] == "context_management"
                            || error["message"]
                                .as_str()
                                .is_some_and(|s| s.contains("context_management")))
                    {
                        // The HTTP adapter knows how to retry without inline compaction.
                        return Ok(None);
                    }
                }
                saw_event |= kind.is_some();
                can_replay_delta &= matches!(
                    kind,
                    None | Some("response.created" | "response.queued" | "response.in_progress")
                );
                let result = if stream.draining {
                    stream.drain(payload)
                } else if payload["type"] == "response.cancelled" {
                    Err(anyhow::anyhow!(
                        "Responses WebSocket response was cancelled"
                    ))
                } else {
                    stream.consume(payload, on_text, on_event)
                };
                if let Err(error) = result {
                    stream.record_stream_error(error, self.cancelled());
                }
            }
            if self.cancelled() {
                stream.record_error("Responses WebSocket request was aborted".into(), true);
            }
            let result = stream.finish();
            let completion = result.completion;
            if !matches!(completion.stop_reason.as_deref(), Some("aborted" | "error")) {
                let continuation = if cached_context && !result.missing_output {
                    self.continuation(&completion, result.output_item_count)
                } else {
                    None
                };
                reservation.keep(socket, connected, continuation);
            }
            return Ok(Some(completion));
        }
    }
}
