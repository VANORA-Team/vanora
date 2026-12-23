//! The WebSocket that carries any number of attached sessions.
//!
//! Each subscription is an attachment of its own: it opens, admits commands
//! and ends in its own task, so the socket reader never waits for a session.
//! One writer takes a record from each subscription in turn and stops taking
//! output from those whose client has not confirmed what it already received.
//! The frames are described in [`crate::protocol::connection`].

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use tokio::{
    sync::{Notify, mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
    time::{Instant, MissedTickBehavior, interval_at},
};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

use crate::protocol::connection::{
    ClientFrame, MAX_CONNECTION_MESSAGE_BYTES, SUBSCRIPTION_WINDOW_BYTES, ServerFrame,
    SubscriptionError, SubscriptionOptions,
};
use crate::remote::fragments::text_messages;
use crate::server::access::{AuthenticatedPrincipal, host_access_active};
use crate::server::http::SESSION_ERROR_CODE_HEADER;
use crate::server::pairing::remote::{SocketAccess, revoked};
use crate::server::remote::{
    CLOSE_GRACE, SOCKET_CONTROL_CAPACITY, SocketControl, authenticate_upgrade, open_attachment,
    wait_for_websocket_idle,
};
use crate::server::sync::mutex_lock;
use crate::server::websocket::{ServerSocket, SocketUpgrade};
use crate::server::{ServerState, SessionHttpError};
use crate::service::connection::{
    ConnectionEnd, ConnectionOutbound, ConnectionOutput, INBOUND_CAPACITY, InputFlow, NextOutput,
    output_queue, refuse_text,
};

/// More subscriptions than a terminal has tabs or a phone has open chats.
const MAX_SUBSCRIPTIONS: usize = 256;
const MAX_WAITING_NOTICES: usize = 1024;
/// The same allowance above one maximum-size message as the single-session
/// socket has.
const MAX_WRITE_BUFFER_BYTES: usize = MAX_CONNECTION_MESSAGE_BYTES + 256 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const DEVICE_RECHECK: Duration = Duration::from_secs(1);

pub(crate) async fn connection_websocket(
    State(state): State<ServerState>,
    headers: HeaderMap,
    access: Option<axum::Extension<SocketAccess>>,
    websocket: SocketUpgrade,
) -> Result<Response, StatusCode> {
    let principal = authenticate_upgrade(&headers, &state)?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_CONNECTION_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_CONNECTION_MESSAGE_BYTES))
        .max_write_buffer_size(MAX_WRITE_BUFFER_BYTES);
    Ok(websocket.on_upgrade(config, move |socket, last_arrival| {
        connection(socket, last_arrival, state, principal, access)
    }))
}

/// One session attached to the connection.
struct Subscription {
    id: String,
    /// Records on their way to the task that admits them.
    records: mpsc::Sender<String>,
    outbound: ConnectionOutbound,
    /// Only the socket writer takes records out.
    output: Mutex<ConnectionOutput>,
    /// Flow-controlled bytes sent that the client has not confirmed yet.
    unconfirmed: AtomicUsize,
}

impl Subscription {
    fn has_credit(&self) -> bool {
        self.unconfirmed.load(Ordering::Acquire) < SUBSCRIPTION_WINDOW_BYTES
    }

    fn confirm(&self, bytes: u64) {
        let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
        let _ = self
            .unconfirmed
            .try_update(Ordering::AcqRel, Ordering::Acquire, |unconfirmed| {
                Some(unconfirmed.saturating_sub(bytes))
            });
    }
}

struct Route {
    subscription: Arc<Subscription>,
    task: AbortHandle,
}

#[derive(Default)]
struct Routes {
    open: HashMap<String, Route>,
    /// Frames about subscriptions rather than from them, in order.
    notices: VecDeque<String>,
}

/// What the reader, the writer and the subscription tasks share.
#[derive(Default)]
struct Multiplexer {
    routes: Mutex<Routes>,
    /// Wakes the writer.
    ready: Arc<Notify>,
}

impl Routes {
    fn is_open(&self, subscription: &Arc<Subscription>) -> bool {
        self.open
            .get(&subscription.id)
            .is_some_and(|route| Arc::ptr_eq(&route.subscription, subscription))
    }
}

impl Multiplexer {
    fn report_error(&self, message: String) {
        let frame = ServerFrame::Error {
            message: message.into(),
        };
        mutex_lock(&self.routes).notices.push_back(frame.to_json());
        self.ready.notify_one();
    }

    /// Whether the client leaves so many notices unread that it cannot be
    /// following them.
    fn is_backlogged(&self) -> bool {
        mutex_lock(&self.routes).notices.len() > MAX_WAITING_NOTICES
    }

    /// Tell the client that `subscription` is attached. Returns false if it
    /// ended while the session opened.
    fn opened(&self, subscription: &Arc<Subscription>, session_id: &str) -> bool {
        let mut routes = mutex_lock(&self.routes);
        if !routes.is_open(subscription) {
            return false;
        }
        let frame = ServerFrame::Subscribed {
            subscription: subscription.id.as_str().into(),
            session_id: session_id.into(),
        };
        routes.notices.push_back(frame.to_json());
        drop(routes);
        self.ready.notify_one();
        true
    }

    fn subscription(&self, id: &str) -> Option<Arc<Subscription>> {
        mutex_lock(&self.routes)
            .open
            .get(id)
            .map(|route| Arc::clone(&route.subscription))
    }

    /// End `subscription` and tell the client, unless it already ended. The
    /// ID may meanwhile name a newer subscription, which is left alone.
    fn end(&self, subscription: &Arc<Subscription>, error: Option<SubscriptionError>) {
        let mut routes = mutex_lock(&self.routes);
        if !routes.is_open(subscription) {
            return;
        }
        if let Some(route) = routes.open.remove(&subscription.id) {
            route.task.abort();
        }
        let frame = ServerFrame::Unsubscribed {
            subscription: subscription.id.as_str().into(),
            error,
        };
        routes.notices.push_back(frame.to_json());
        drop(routes);
        self.ready.notify_one();
    }

    /// The next record of `subscription` as a frame, if one may be sent.
    fn next_record(&self, subscription: &Arc<Subscription>) -> Option<String> {
        let next = mutex_lock(&subscription.output).try_next(subscription.has_credit());
        match next {
            NextOutput::Record {
                json,
                flow_controlled,
            } => {
                if flow_controlled {
                    subscription
                        .unconfirmed
                        .fetch_add(json.len(), Ordering::AcqRel);
                }
                let frame = ServerFrame::Record {
                    subscription: subscription.id.as_str().into(),
                    record: &json,
                };
                Some(frame.to_json())
            }
            NextOutput::Empty => None,
            NextOutput::Unencodable => {
                self.end(
                    subscription,
                    Some(ended(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "a session record exceeds the message size limit",
                    )),
                );
                None
            }
        }
    }

    /// The notices that go out before a record just taken from
    /// `subscription`, and whether that record may still follow: nothing does
    /// after the notice that ended it.
    fn take_notices(&self, subscription: &Arc<Subscription>) -> (VecDeque<String>, bool) {
        let mut routes = mutex_lock(&self.routes);
        let open = routes.is_open(subscription);
        (std::mem::take(&mut routes.notices), open)
    }
}

async fn connection(
    socket: ServerSocket,
    last_arrival: watch::Receiver<Instant>,
    state: ServerState,
    principal: Arc<AuthenticatedPrincipal>,
    access: Option<axum::Extension<SocketAccess>>,
) {
    let _open = state.ws_queues.open_connection();
    let mux = Arc::new(Multiplexer::default());
    let (sender, mut receiver) = socket.split();
    let (control, controls) = mpsc::channel(SOCKET_CONTROL_CAPACITY);
    let (close, closing) = oneshot::channel();
    let mut writer = tokio::spawn(
        Writer {
            mux: Arc::clone(&mux),
            sender,
            controls,
            closing,
        }
        .run(),
    );

    // Dropping the set ends every attachment of this connection.
    let mut tasks = JoinSet::new();
    let (received_frame, frame_activity) = watch::channel(Instant::now());
    let read_socket = async {
        loop {
            let message = tokio::select! {
                message = receiver.next() => message,
                _ = &mut writer => return,
            };
            let Some(Ok(message)) = message else {
                return;
            };
            received_frame.send_replace(Instant::now());
            match message {
                Message::Text(text) => {
                    receive_frame(&mux, &state, &principal, &mut tasks, text.as_str()).await;
                }
                Message::Binary(_) => mux.report_error(
                    "binary WebSocket messages are not accepted; send a JSON text frame".to_owned(),
                ),
                Message::Ping(_) => {
                    if control.send(SocketControl::Flush).await.is_err() {
                        return;
                    }
                }
                Message::Pong(_) | Message::Frame(_) => {}
                Message::Close(_) => return,
            }
            if mux.is_backlogged() {
                return;
            }
        }
    };
    let ended_by_core = tokio::select! {
        biased;
        () = revoked(access) => true,
        () = device_revoked(&state, &principal) => true,
        () = state.sessions.supervisor.stopped() => true,
        () = read_socket => false,
        // This deadline also cancels reads stalled behind the socket writer.
        () = wait_for_websocket_idle(frame_activity, last_arrival, &control) => false,
    };

    drop(tasks);
    if ended_by_core {
        let _ = close.send(());
        let _ = tokio::time::timeout(CLOSE_GRACE, &mut writer).await;
    }
    writer.abort();
}

/// Resolves once a paired device lost its access. A grant covers a single
/// session, so its revocation ends that subscription instead.
async fn device_revoked(state: &ServerState, principal: &AuthenticatedPrincipal) {
    if !matches!(principal, AuthenticatedPrincipal::Paired(_)) {
        return std::future::pending().await;
    }
    let mut recheck = interval_at(Instant::now() + DEVICE_RECHECK, DEVICE_RECHECK);
    recheck.set_missed_tick_behavior(MissedTickBehavior::Delay);
    while host_access_active(&state.grants, principal) {
        recheck.tick().await;
    }
}

async fn receive_frame(
    mux: &Arc<Multiplexer>,
    state: &ServerState,
    principal: &Arc<AuthenticatedPrincipal>,
    tasks: &mut JoinSet<()>,
    text: &str,
) {
    let frame = match ClientFrame::parse(text) {
        Ok(frame) => frame,
        Err(error) => return mux.report_error(error.to_string()),
    };
    // A frame can cross the notice that ended its subscription, so one that
    // names no open subscription is not an error.
    match frame {
        ClientFrame::Subscribe {
            subscription,
            session_id,
            options,
        } => {
            while tasks.try_join_next().is_some() {}
            subscribe(
                mux,
                state,
                principal,
                tasks,
                subscription.into_owned(),
                session_id.into_owned(),
                options,
            );
        }
        ClientFrame::Record {
            subscription,
            record,
        } => {
            let Some(subscription) = mux.subscription(&subscription) else {
                return;
            };
            if let Err(mpsc::error::TrySendError::Full(record)) =
                subscription.records.try_send(record.to_owned())
            {
                // The refusal waits only for the socket writer, which sends
                // replies whether or not the client confirmed other output.
                let refusal = refuse_text(
                    &record,
                    "too many commands are waiting on this subscription; it was not run",
                );
                subscription.outbound.respond(*refusal).await;
            }
        }
        ClientFrame::Credit {
            subscription,
            bytes,
        } => {
            if let Some(subscription) = mux.subscription(&subscription) {
                subscription.confirm(bytes);
                mux.ready.notify_one();
            }
        }
        ClientFrame::Unsubscribe { subscription } => {
            if let Some(subscription) = mux.subscription(&subscription) {
                mux.end(&subscription, None);
            }
        }
    }
}

fn subscribe(
    mux: &Arc<Multiplexer>,
    state: &ServerState,
    principal: &Arc<AuthenticatedPrincipal>,
    tasks: &mut JoinSet<()>,
    id: String,
    session_id: String,
    options: SubscriptionOptions,
) {
    let mut routes = mutex_lock(&mux.routes);
    let refusal = if routes.open.contains_key(&id) {
        Some(ServerFrame::Error {
            message: format!("subscription {id:?} is already open").into(),
        })
    } else if routes.open.len() >= MAX_SUBSCRIPTIONS {
        Some(ServerFrame::Unsubscribed {
            subscription: id.as_str().into(),
            error: Some(ended(
                StatusCode::TOO_MANY_REQUESTS,
                "this connection has too many subscriptions",
            )),
        })
    } else {
        None
    };
    if let Some(refusal) = refusal {
        routes.notices.push_back(refusal.to_json());
        drop(routes);
        return mux.ready.notify_one();
    }
    let (records, received) = mpsc::channel(INBOUND_CAPACITY);
    let (outbound, output) = output_queue(Arc::clone(&mux.ready), Arc::clone(&state.ws_queues));
    let subscription = Arc::new(Subscription {
        id: id.clone(),
        records,
        outbound,
        output: Mutex::new(output),
        unconfirmed: AtomicUsize::new(0),
    });
    let task = tasks.spawn(run_subscription(
        Arc::clone(mux),
        state.clone(),
        Arc::clone(principal),
        Arc::clone(&subscription),
        session_id,
        options,
        received,
    ));
    // The lock is held until the route exists, so a subscription that ends at
    // once still finds itself here.
    routes.open.insert(id, Route { subscription, task });
}

/// Attach one subscription and admit its records until it ends.
async fn run_subscription(
    mux: Arc<Multiplexer>,
    state: ServerState,
    principal: Arc<AuthenticatedPrincipal>,
    subscription: Arc<Subscription>,
    session_id: String,
    options: SubscriptionOptions,
    mut records: mpsc::Receiver<String>,
) {
    let attachment = match open_attachment(&state, principal, &session_id, options).await {
        Ok(attachment) => attachment,
        Err(error) => return mux.end(&subscription, Some(rejection(error).await)),
    };
    if !mux.opened(&subscription, &attachment.session.session_id().to_string()) {
        return;
    }
    let (input, mut guard) = attachment.start(subscription.outbound.clone());
    let admit_records = async {
        while let Some(record) = records.recv().await {
            match input.receive(&record).await {
                InputFlow::Continue => {}
                InputFlow::Closed => break,
                InputFlow::Revoked => return ConnectionEnd::Revoked,
            }
        }
        ConnectionEnd::WorkerStopped
    };
    let end = tokio::select! {
        biased;
        end = guard.ended() => end,
        end = admit_records => end,
    };
    let error = match end {
        ConnectionEnd::Revoked => ended(
            StatusCode::UNAUTHORIZED,
            "access to this session was revoked",
        ),
        ConnectionEnd::WorkerStopped => ended(
            StatusCode::SERVICE_UNAVAILABLE,
            "the session stopped; subscribe again to reopen it",
        ),
    };
    mux.end(&subscription, Some(error));
}

fn ended(status: StatusCode, message: &str) -> SubscriptionError {
    SubscriptionError {
        status: status.as_u16(),
        code: None,
        message: message.to_owned(),
        retry_after: None,
    }
}

/// What the single-session route would have answered instead of upgrading.
async fn rejection(error: SessionHttpError) -> SubscriptionError {
    let (parts, body) = error.into_response().into_parts();
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let message = axum::body::to_bytes(body, MAX_ERROR_BODY_BYTES)
        .await
        .ok()
        .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok())
        .and_then(|body| Some(body.pointer("/error/message")?.as_str()?.to_owned()))
        .unwrap_or_else(|| {
            parts
                .status
                .canonical_reason()
                .unwrap_or("the session could not be opened")
                .to_owned()
        });
    SubscriptionError {
        status: parts.status.as_u16(),
        code: header(SESSION_ERROR_CODE_HEADER),
        message,
        retry_after: header(header::RETRY_AFTER.as_str()).and_then(|value| value.parse().ok()),
    }
}

struct Writer {
    mux: Arc<Multiplexer>,
    sender: SplitSink<ServerSocket, Message>,
    controls: mpsc::Receiver<SocketControl>,
    closing: oneshot::Receiver<()>,
}

/// The socket no longer takes messages.
struct SocketClosed;

impl Writer {
    async fn run(mut self) {
        let _ = self.write_frames().await;
    }

    async fn write_frames(&mut self) -> Result<(), SocketClosed> {
        loop {
            // One record from each subscription per pass, so a busy session
            // delays the others by at most one record of its own.
            let open = mutex_lock(&self.mux.routes)
                .open
                .values()
                .map(|route| Arc::clone(&route.subscription))
                .collect::<Vec<_>>();
            let mut idle = true;
            for subscription in open {
                let Some(record) = self.mux.next_record(&subscription) else {
                    continue;
                };
                idle = false;
                let (notices, open) = self.mux.take_notices(&subscription);
                self.send_all(notices).await?;
                if open {
                    self.send_text(record).await?;
                }
            }
            let notices = std::mem::take(&mut mutex_lock(&self.mux.routes).notices);
            if !notices.is_empty() {
                idle = false;
                self.send_all(notices).await?;
            }
            if idle {
                tokio::select! {
                    biased;
                    _ = &mut self.closing => return self.close().await,
                    control = self.controls.recv() => self.send_control(control).await?,
                    () = self.mux.ready.notified() => {}
                }
            }
        }
    }

    async fn send_all(&mut self, frames: VecDeque<String>) -> Result<(), SocketClosed> {
        for frame in frames {
            self.send_text(frame).await?;
        }
        Ok(())
    }

    /// Send one frame of the protocol. Pings, pongs and a close pass between
    /// the parts of a long one.
    async fn send_text(&mut self, frame: String) -> Result<(), SocketClosed> {
        for message in text_messages(frame) {
            self.send(message).await?;
        }
        Ok(())
    }

    /// Send `message` after any ping, pong or close that waits.
    async fn send(&mut self, message: Message) -> Result<(), SocketClosed> {
        if !matches!(
            self.closing.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ) {
            return self.close().await;
        }
        while let Ok(control) = self.controls.try_recv() {
            self.send_control(Some(control)).await?;
        }
        self.sender.send(message).await.map_err(|_| SocketClosed)
    }

    async fn send_control(&mut self, control: Option<SocketControl>) -> Result<(), SocketClosed> {
        match control {
            Some(SocketControl::Ping) => self.sender.send(Message::Ping(Default::default())).await,
            Some(SocketControl::Flush) => self.sender.flush().await,
            None => return Err(SocketClosed),
        }
        .map_err(|_| SocketClosed)
    }

    async fn close(&mut self) -> Result<(), SocketClosed> {
        let _ = self.sender.send(Message::Close(None)).await;
        Err(SocketClosed)
    }
}
