//! One WebSocket to a Core, shared by every session a client opens there.
//!
//! A client that shows several conversations attaches each one as a
//! subscription of one long-lived connection (`GET /v2/connection`) instead of
//! opening a socket per conversation. Subscriptions are independent: each has
//! its own options, event cursor, flow-control window and end, and dropping one
//! never disturbs the others. A Core that predates the route answers 404, and
//! the caller then opens one socket per session as before.
//!
//! The connection never replays a command. When it is lost, every subscription
//! ends, and its owner subscribes again after its own cursor; the first one to
//! do so opens the next connection for all of them.

use std::{
    collections::HashMap,
    fmt,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use reqwest::Url;
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{Instant, sleep_until, timeout},
};

use super::{
    CONNECT_TIMEOUT, Message, RemotePeer, RemoteServerHttpError, RemoteSessionFrame, SessionSocket,
    StatusCode, WEBSOCKET_SUBPROTOCOL, WEBSOCKET_WRITE_TIMEOUT, fragments::text_messages,
};
use crate::protocol::connection::{
    ClientFrame, MAX_CONNECTION_MESSAGE_BYTES, SUBSCRIPTION_WINDOW_BYTES, ServerFrame,
    SubscriptionOptions, is_flow_controlled,
};

/// The same liveness schedule the Core and single-session clients use.
const PING_AFTER: Duration = Duration::from_secs(15);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Return credit in batches: often enough that a client which keeps up never
/// exhausts its window, rarely enough that small events cost no extra frames.
const CREDIT_BATCH_BYTES: usize = SUBSCRIPTION_WINDOW_BYTES / 8;

/// The place clones of a [`RemotePeer`] look for their common connection.
///
/// One value belongs to one client and one Core. A peer that reaches the Core
/// at a new address, as after a restart, replaces the connection for
/// subscriptions opened from then on.
#[derive(Clone, Default)]
pub struct SharedConnection {
    slot: Arc<tokio::sync::Mutex<Slot>>,
    /// Counts connection attempts, so callers that waited for one that failed
    /// share its error instead of each running into the same timeout.
    attempts: Arc<AtomicU64>,
}

impl fmt::Debug for SharedConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The slot holds the bearer token of the peer that connected.
        formatter.debug_struct("SharedConnection").finish()
    }
}

#[derive(Default)]
struct Slot {
    link: Weak<Link>,
    /// Where the last attempt went, successful or not.
    target: Option<Target>,
    /// The Core that has no shared connections, once a single-session socket
    /// to it worked.
    legacy: Option<Target>,
    failure: Option<Failure>,
}

/// Why an attempt to connect failed, kept for the callers that waited for it.
struct Failure {
    attempt: u64,
    http: Option<RemoteServerHttpError>,
    message: String,
}

/// What must match for two peers to use one connection.
#[derive(Clone, Eq, PartialEq)]
struct Target {
    base_url: Url,
    local_socket: Option<PathBuf>,
    bearer_token: Option<String>,
    device: Option<String>,
}

impl RemotePeer {
    /// Attach sessions through `shared` where the Core supports it.
    pub fn with_shared_connection(mut self, shared: SharedConnection) -> Self {
        self.shared = Some(shared);
        self
    }

    /// The connection this peer's sessions share, if it uses one.
    pub fn shared_connection(&self) -> Option<&SharedConnection> {
        self.shared.as_ref()
    }

    fn shared_target(&self) -> Target {
        Target {
            base_url: self.base_url.clone(),
            local_socket: self.unix_socket.as_deref().cloned(),
            bearer_token: self.bearer_token.clone(),
            device: self.device.as_ref().map(|device| device.host_id.clone()),
        }
    }
}

impl SharedConnection {
    /// Subscribe to a session, opening the connection when there is none.
    /// `None` means this Core serves only one session per socket.
    pub(super) async fn subscribe(
        &self,
        peer: &RemotePeer,
        session_id: &str,
        options: SubscriptionOptions,
    ) -> Result<Option<(SubscriptionWriter, SubscriptionReader)>> {
        match self.link(peer).await? {
            Some(link) => link.subscribe(session_id, options).await.map(Some),
            None => Ok(None),
        }
    }

    /// Remember whether the single-session socket a caller fell back to worked,
    /// so a Core without shared connections is asked once, and one that was
    /// only starting up is asked again.
    pub(super) async fn single_session(&self, peer: &RemotePeer, connected: bool) {
        self.slot.lock().await.legacy = connected.then(|| peer.shared_target());
    }

    async fn link(&self, peer: &RemotePeer) -> Result<Option<Arc<Link>>> {
        let seen = self.attempts.load(Ordering::SeqCst);
        let target = peer.shared_target();
        let mut slot = self.slot.lock().await;
        if slot.legacy.as_ref() == Some(&target) {
            return Ok(None);
        }
        if slot.target.as_ref() == Some(&target)
            && let Some(link) = slot.link.upgrade()
            && link.routes.is_open()
        {
            return Ok(Some(link));
        }
        if let Some(failure) = &slot.failure
            && failure.attempt > seen
            && slot.target.as_ref() == Some(&target)
        {
            let error = anyhow!(failure.message.clone());
            return Err(match failure.http {
                Some(http) => error.context(http),
                None => error,
            });
        }
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        slot.target = Some(target);
        slot.link = Weak::new();
        slot.failure = None;
        let url = peer.endpoint(&["v2", "connection"])?;
        match peer
            .connect_websocket(url, WEBSOCKET_SUBPROTOCOL, MAX_CONNECTION_MESSAGE_BYTES)
            .await
        {
            Ok(socket) => {
                let link = Link::start(socket);
                slot.link = Arc::downgrade(&link);
                Ok(Some(link))
            }
            Err(error) => {
                let http = error.downcast_ref::<RemoteServerHttpError>().copied();
                if http.is_some_and(|http| http.status() == StatusCode::NOT_FOUND.as_u16()) {
                    return Ok(None);
                }
                slot.failure = Some(Failure {
                    attempt,
                    http,
                    message: format!("{error:#}"),
                });
                Err(error)
            }
        }
    }
}

/// The physical connection. It closes when its last subscription is dropped.
struct Link {
    /// Unbounded, yet never long: a sender waits until its record is written,
    /// and the other frames are a few bytes.
    outbound: mpsc::UnboundedSender<Outgoing>,
    routes: Arc<Routes>,
    next_id: AtomicU64,
}

struct Outgoing {
    /// One message of the connection, or all parts of a long one.
    messages: Vec<Message>,
    written: Option<oneshot::Sender<std::result::Result<(), String>>>,
}

/// Where received frames go, by subscription.
#[derive(Default)]
struct Routes(Mutex<RouteTable>);

#[derive(Default)]
struct RouteTable {
    open: HashMap<String, Route>,
    /// Why the connection ended, once it did.
    lost: Option<String>,
}

struct Route {
    records: mpsc::UnboundedSender<Inbound>,
    attached: Option<oneshot::Sender<Result<()>>>,
}

enum Inbound {
    Record(String),
    /// A sign of life without a record.
    Control,
    /// The Core ended this subscription.
    Ended,
    /// The connection was lost.
    Lost(String),
}

impl Routes {
    fn table(&self) -> MutexGuard<'_, RouteTable> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn is_open(&self) -> bool {
        self.table().lost.is_none()
    }

    fn insert(&self, id: String, route: Route) -> Result<()> {
        let mut table = self.table();
        if let Some(reason) = &table.lost {
            bail!("the connection to the Vanora Core was lost: {reason}");
        }
        table.open.insert(id, route);
        Ok(())
    }

    fn remove(&self, id: &str) -> Option<Route> {
        self.table().open.remove(id)
    }

    fn receive(&self, text: &str) -> Result<()> {
        match ServerFrame::parse(text).context("decode Vanora connection frame")? {
            ServerFrame::Subscribed { subscription, .. } => {
                if let Some(attached) = self
                    .table()
                    .open
                    .get_mut(&*subscription)
                    .and_then(|route| route.attached.take())
                {
                    let _ = attached.send(Ok(()));
                }
            }
            ServerFrame::Record {
                subscription,
                record,
            } => {
                // A closed subscription can still have records on their way.
                if let Some(route) = self.table().open.get(&*subscription) {
                    let _ = route.records.send(Inbound::Record(record.to_owned()));
                }
            }
            ServerFrame::Unsubscribed {
                subscription,
                error,
            } => {
                let Some(route) = self.remove(&subscription) else {
                    return Ok(());
                };
                match (route.attached, error) {
                    (Some(attached), Some(error)) => {
                        let http = RemoteServerHttpError::from_subscription(&error);
                        let _ = attached.send(Err(anyhow!(error.message).context(http)));
                    }
                    (Some(attached), None) => {
                        let _ = attached.send(Err(anyhow!(
                            "the Vanora Core ended the session while it was opening"
                        )));
                    }
                    (None, _) => {
                        let _ = route.records.send(Inbound::Ended);
                    }
                }
            }
            // This client sent something the Core cannot relate to a session, so
            // the two no longer agree on what the connection carries.
            ServerFrame::Error { message } => bail!("the Core rejected a frame: {message}"),
            ServerFrame::Unknown => {}
        }
        Ok(())
    }

    fn close(&self, reason: String) {
        let open = {
            let mut table = self.table();
            table.lost.get_or_insert_with(|| reason.clone());
            std::mem::take(&mut table.open)
        };
        for route in open.into_values() {
            if let Some(attached) = route.attached {
                let _ = attached.send(Err(anyhow!(
                    "the connection to the Vanora Core was lost: {reason}"
                )));
            }
            let _ = route.records.send(Inbound::Lost(reason.clone()));
        }
    }
}

impl Link {
    fn start(socket: SessionSocket) -> Arc<Self> {
        let (outbound, queued) = mpsc::unbounded_channel();
        let routes = Arc::new(Routes::default());
        tokio::spawn(run(socket, queued, Arc::clone(&routes)));
        Arc::new(Self {
            outbound,
            routes,
            next_id: AtomicU64::new(1),
        })
    }

    async fn subscribe(
        self: Arc<Self>,
        session_id: &str,
        options: SubscriptionOptions,
    ) -> Result<(SubscriptionWriter, SubscriptionReader)> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        let (records, inbound) = mpsc::unbounded_channel();
        let (attached, reply) = oneshot::channel();
        self.routes.insert(
            id.clone(),
            Route {
                records: records.clone(),
                attached: Some(attached),
            },
        )?;
        let subscription = Arc::new(Subscription { link: self, id });
        subscription
            .send(ClientFrame::Subscribe {
                subscription: subscription.id.as_str().into(),
                session_id: session_id.into(),
                options,
            })
            .await?;
        timeout(CONNECT_TIMEOUT, reply)
            .await
            .context("timed out opening a Vanora session on the shared connection")?
            .context("the Vanora connection stopped")??;
        Ok((
            SubscriptionWriter {
                subscription: Arc::clone(&subscription),
                local: records,
            },
            SubscriptionReader {
                subscription,
                inbound,
                consumed: 0,
                ended: false,
            },
        ))
    }
}

/// Unsubscribes once both halves of a subscription are gone.
struct Subscription {
    link: Arc<Link>,
    id: String,
}

impl Subscription {
    async fn send(&self, frame: ClientFrame<'_>) -> Result<()> {
        let (written, result) = oneshot::channel();
        self.link
            .outbound
            .send(Outgoing {
                messages: text_messages(frame.to_json()),
                written: Some(written),
            })
            .map_err(|_| anyhow!("the connection to the Vanora Core is closed"))?;
        result
            .await
            .context("the connection to the Vanora Core is closed")?
            .map_err(anyhow::Error::msg)
    }

    /// Queue a frame nobody waits for.
    fn post(&self, frame: ClientFrame<'_>) {
        let _ = self.link.outbound.send(Outgoing {
            messages: text_messages(frame.to_json()),
            written: None,
        });
    }

    fn end(&self) {
        if self.link.routes.remove(&self.id).is_some() {
            self.post(ClientFrame::Unsubscribe {
                subscription: self.id.as_str().into(),
            });
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.end();
    }
}

/// Sends one subscription's commands.
pub(super) struct SubscriptionWriter {
    subscription: Arc<Subscription>,
    local: mpsc::UnboundedSender<Inbound>,
}

impl SubscriptionWriter {
    pub(super) async fn send_text(&self, record: &str) -> Result<()> {
        self.subscription
            .send(ClientFrame::Record {
                subscription: self.subscription.id.as_str().into(),
                record,
            })
            .await
    }

    /// The connection keeps itself alive for all its subscriptions, so a
    /// caller's own probe only learns whether it still is.
    pub(super) fn ping(&self) -> Result<()> {
        if !self.subscription.link.routes.is_open() {
            bail!("the connection to the Vanora Core is closed");
        }
        let _ = self.local.send(Inbound::Control);
        Ok(())
    }

    pub(super) fn close(&self) {
        self.subscription.end();
        let _ = self.local.send(Inbound::Ended);
    }
}

/// Receives one subscription's records.
pub(super) struct SubscriptionReader {
    subscription: Arc<Subscription>,
    inbound: mpsc::UnboundedReceiver<Inbound>,
    consumed: usize,
    ended: bool,
}

impl SubscriptionReader {
    /// The next record, or `None` once the subscription ended. Cancelling the
    /// future loses nothing.
    pub(super) async fn receive(&mut self) -> Result<Option<RemoteSessionFrame>> {
        if self.ended {
            return Ok(None);
        }
        match self.inbound.recv().await {
            Some(Inbound::Record(json)) => {
                let record = serde_json::from_str(&json).context("decode Vanora session record")?;
                if is_flow_controlled(&record) {
                    self.consumed(json.len());
                }
                Ok(Some(RemoteSessionFrame::Record(Box::new(record))))
            }
            Some(Inbound::Control) => Ok(Some(RemoteSessionFrame::Control)),
            Some(Inbound::Ended) | None => {
                self.ended = true;
                Ok(None)
            }
            Some(Inbound::Lost(reason)) => {
                self.ended = true;
                bail!("the connection to the Vanora Core was lost: {reason}")
            }
        }
    }

    /// Return the credit of a flow-controlled record the client took.
    fn consumed(&mut self, bytes: usize) {
        self.consumed += bytes;
        if self.consumed >= CREDIT_BATCH_BYTES {
            let bytes = std::mem::take(&mut self.consumed) as u64;
            self.subscription.post(ClientFrame::Credit {
                subscription: self.subscription.id.as_str().into(),
                bytes,
            });
        }
    }
}

/// Drive the socket until it fails, stays silent, or has no subscription left.
async fn run(
    socket: SessionSocket,
    mut queued: mpsc::UnboundedReceiver<Outgoing>,
    routes: Arc<Routes>,
) {
    let (mut sink, mut stream) = socket.split();
    let (received, last_received) = watch::channel(Instant::now());
    let read = async {
        loop {
            let message = match stream.next().await {
                None | Some(Ok(Message::Close(_))) => break "the Core closed it".to_owned(),
                Some(Err(error)) => break error.to_string(),
                Some(Ok(message)) => message,
            };
            received.send_replace(Instant::now());
            match message {
                Message::Text(text) => {
                    if let Err(error) = routes.receive(text.as_str()) {
                        break format!("{error:#}");
                    }
                }
                Message::Binary(_) => break "the Core sent a binary message".to_owned(),
                _ => {}
            }
        }
    };
    let write = async {
        let mut seen = last_received.clone();
        let mut pinged = false;
        loop {
            let last = *seen.borrow_and_update();
            let outgoing = tokio::select! {
                biased;
                outgoing = queued.recv() => match outgoing {
                    Some(outgoing) => outgoing,
                    // The last subscription is gone.
                    None => {
                        let _ = timeout(WEBSOCKET_WRITE_TIMEOUT, sink.close()).await;
                        break "no session uses it".to_owned();
                    }
                },
                Ok(()) = seen.changed() => {
                    pinged = false;
                    continue;
                }
                () = sleep_until(last + PING_AFTER), if !pinged => {
                    pinged = true;
                    Outgoing {
                        messages: vec![Message::Ping(Default::default())],
                        written: None,
                    }
                }
            };
            let mut result = Ok(());
            for message in outgoing.messages {
                // The limit is for each part of a long record, so a slow
                // connection may take longer while it makes progress.
                result = match timeout(WEBSOCKET_WRITE_TIMEOUT, sink.send(message)).await {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(_) => Err("timed out writing to it".to_owned()),
                };
                if result.is_err() {
                    break;
                }
            }
            if let Some(written) = outgoing.written {
                let _ = written.send(result.clone());
            }
            if let Err(error) = result {
                break error;
            }
        }
    };
    let silent = async {
        let mut seen = last_received.clone();
        loop {
            let last = *seen.borrow_and_update();
            tokio::select! {
                changed = seen.changed() => if changed.is_err() {
                    std::future::pending::<()>().await;
                },
                () = sleep_until(last + IDLE_TIMEOUT) => break "the Core stopped answering".to_owned(),
            }
        }
    };
    let reason = tokio::select! {
        reason = read => reason,
        reason = write => reason,
        reason = silent => reason,
    };
    routes.close(reason);
}
