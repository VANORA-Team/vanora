//! The queue between one attached connection and the transport that carries it.
//!
//! Every attachment has its own record and byte budget, so a client that reads
//! slowly holds back only its own conversation. Command replies and
//! interactions keep a reserved part of the queue and pass output that waits
//! for the client.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use futures_util::future::BoxFuture;
use tokio::sync::{Notify, oneshot};

use crate::protocol::{
    InteractionKind, MAX_WEBSOCKET_MESSAGE_BYTES, RpcOutputRecord, RpcResponse,
    connection::is_flow_controlled,
};
use crate::runtime::SessionId;
use crate::service::{
    sessions::{HostCoordinationTicket, SharedEvent},
    side_questions::SideQuestionOutput,
    sync::mutex_lock,
};

pub(crate) const OUTBOUND_CAPACITY: usize = 128;
/// Soft byte budget for ordinary session event records waiting for the client.
/// Control replies, approvals, and terminal records bypass this wait so they
/// can still use the reserved tail of the bounded queue.
pub(crate) const OUTBOUND_MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const OUTBOUND_CONTROL_RESERVE_RECORDS: usize = 16;

/// Tracks the outbound queues across all connections in one Core.
///
/// Bytes are estimated from the serialized payload when a record is queued and
/// subtracted when it leaves the queue. The peak is monotonic for the life
/// of the Core and is never reset by a connection closing.
#[derive(Default)]
pub(crate) struct ConnectionQueueMetrics {
    open_connections: AtomicUsize,
    attached_sessions: AtomicUsize,
    current_records: AtomicUsize,
    peak_records: AtomicUsize,
    current_bytes: AtomicUsize,
    peak_bytes: AtomicUsize,
    total_records: AtomicU64,
    total_bytes: AtomicU64,
}

/// A reading of [`ConnectionQueueMetrics`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ConnectionQueueTotals {
    pub(crate) open_connections: usize,
    pub(crate) attached_sessions: usize,
    pub(crate) current_records: usize,
    pub(crate) peak_records: usize,
    pub(crate) current_bytes: usize,
    pub(crate) peak_bytes: usize,
    pub(crate) total_records: u64,
    pub(crate) total_bytes: u64,
}

/// One open client connection, which may carry several attached sessions.
pub(crate) struct OpenConnection(Arc<ConnectionQueueMetrics>);

impl Drop for OpenConnection {
    fn drop(&mut self) {
        self.0.open_connections.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ConnectionQueueMetrics {
    /// Count a client connection for as long as the returned value lives.
    pub(crate) fn open_connection(self: &Arc<Self>) -> OpenConnection {
        self.open_connections.fetch_add(1, Ordering::AcqRel);
        OpenConnection(Arc::clone(self))
    }

    fn enqueued(&self, bytes: usize) {
        let records = self.current_records.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak_records.fetch_max(records, Ordering::AcqRel);
        let current = self.current_bytes.fetch_add(bytes, Ordering::AcqRel) + bytes;
        self.peak_bytes.fetch_max(current, Ordering::AcqRel);
        self.total_records.fetch_add(1, Ordering::Relaxed);
        self.total_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn dequeued(&self, bytes: usize) {
        self.current_records.fetch_sub(1, Ordering::AcqRel);
        self.current_bytes.fetch_sub(bytes, Ordering::AcqRel);
    }

    pub(crate) fn totals(&self) -> ConnectionQueueTotals {
        ConnectionQueueTotals {
            open_connections: self.open_connections.load(Ordering::Acquire),
            attached_sessions: self.attached_sessions.load(Ordering::Acquire),
            current_records: self.current_records.load(Ordering::Acquire),
            peak_records: self.peak_records.load(Ordering::Acquire),
            current_bytes: self.current_bytes.load(Ordering::Acquire),
            peak_bytes: self.peak_bytes.load(Ordering::Acquire),
            total_records: self.total_records.load(Ordering::Relaxed),
            total_bytes: self.total_bytes.load(Ordering::Relaxed),
        }
    }
}

/// One record from a session subscription on its way to the client.
#[allow(clippy::large_enum_variant)]
pub(super) enum SessionOutput {
    Record(RpcOutputRecord),
    /// A runtime event that was serialized once when it was published. The
    /// encoder adds only this connection's envelope fields around its JSON.
    Event {
        cursor: u64,
        replayed: bool,
        event: Arc<SharedEvent>,
    },
}

#[allow(clippy::large_enum_variant)]
pub(super) enum Output {
    Record(RpcOutputRecord),
    SessionEvent {
        session_id: SessionId,
        record: SessionOutput,
    },
    /// Everything before it belongs to the previous session.
    SetSession {
        session_id: SessionId,
        acknowledged: oneshot::Sender<()>,
    },
}

impl Output {
    fn flow_controlled(&self) -> bool {
        match self {
            Self::Record(record)
            | Self::SessionEvent {
                record: SessionOutput::Record(record),
                ..
            } => is_flow_controlled(record),
            Self::SessionEvent {
                record: SessionOutput::Event { .. },
                ..
            } => true,
            Self::SetSession { .. } => false,
        }
    }

    /// Estimated wire bytes for queue accounting before the record is encoded.
    fn queued_bytes(&self) -> usize {
        match self {
            Self::Record(record) => serde_json::to_string(record).map_or(0, |json| json.len()),
            Self::SessionEvent {
                record: SessionOutput::Event { event, .. },
                ..
            } => event.json().len() + 96,
            Self::SessionEvent {
                record: SessionOutput::Record(record),
                ..
            } => serde_json::to_string(record).map_or(64, |json| json.len() + 64),
            Self::SetSession { .. } => 128,
        }
    }
}

struct Queued {
    output: Output,
    bytes: usize,
    flow_controlled: bool,
}

/// What decides which queued records this client receives.
pub(super) struct Audience {
    pub(super) session_id: SessionId,
    pub(super) host_coordination: Option<HostCoordinationTicket>,
    /// Warnings and edit previews reach only clients that asked for Vanora's
    /// extensions to the Pi stream.
    pub(super) vanora_extensions: bool,
}

impl Audience {
    fn receives(&self, session_id: SessionId, record: &SessionOutput) -> bool {
        if session_id != self.session_id {
            return false;
        }
        match record {
            SessionOutput::Record(RpcOutputRecord::InteractionRequest(request)) => {
                !matches!(request.kind, InteractionKind::HostCoordination { .. })
                    || self
                        .host_coordination
                        .as_ref()
                        .is_some_and(HostCoordinationTicket::is_active)
            }
            SessionOutput::Record(RpcOutputRecord::Event(event)) => {
                self.vanora_extensions
                    || !crate::runtime::pi_events::is_vanora_extension_record(event)
            }
            _ => true,
        }
    }
}

#[derive(Default)]
struct QueueState {
    records: VecDeque<Queued>,
    bytes: usize,
    closed: bool,
    audience: Option<Audience>,
}

impl QueueState {
    fn has_room(&self, bytes: usize, flow_controlled: bool) -> bool {
        if !flow_controlled {
            return self.records.len() < OUTBOUND_CAPACITY;
        }
        self.records.len() + OUTBOUND_CONTROL_RESERVE_RECORDS < OUTBOUND_CAPACITY
            && (self.bytes == 0 || self.bytes.saturating_add(bytes) <= OUTBOUND_MAX_BYTES)
    }

    /// The next record to send. Without `credit` only replies and
    /// interactions may go, ahead of the output that waits.
    fn take(&mut self, credit: bool) -> Option<Queued> {
        if credit {
            return self.records.pop_front();
        }
        let next = self.records.iter().position(|queued| {
            !queued.flow_controlled && !matches!(queued.output, Output::SetSession { .. })
        })?;
        self.records.remove(next)
    }
}

struct Queue {
    state: Mutex<QueueState>,
    /// Wakes producers once records left or the client is gone.
    space: Notify,
    /// Wakes the one task that sends this queue's records.
    ready: Arc<Notify>,
    metrics: Arc<ConnectionQueueMetrics>,
}

/// The client's transport stopped reading this connection.
#[derive(Debug)]
pub(crate) struct ConnectionClosed;

/// The producing half, shared by everything that answers one client.
#[derive(Clone)]
pub(crate) struct ConnectionOutbound(Arc<Queue>);

/// The consuming half, owned by the transport. Dropping it closes the queue.
pub(crate) struct ConnectionOutput(Arc<Queue>);

/// Open the queue of one connection. `ready` wakes the task that sends its
/// records, which may serve several queues.
pub(crate) fn output_queue(
    ready: Arc<Notify>,
    metrics: Arc<ConnectionQueueMetrics>,
) -> (ConnectionOutbound, ConnectionOutput) {
    metrics.attached_sessions.fetch_add(1, Ordering::AcqRel);
    let queue = Arc::new(Queue {
        state: Mutex::default(),
        space: Notify::new(),
        ready,
        metrics,
    });
    (
        ConnectionOutbound(Arc::clone(&queue)),
        ConnectionOutput(queue),
    )
}

impl ConnectionOutbound {
    pub(super) fn set_audience(&self, audience: Audience) {
        mutex_lock(&self.0.state).audience = Some(audience);
    }

    /// Queue `output`, waiting for room. Replies and interactions wait only
    /// while the transport itself makes no progress.
    pub(super) async fn send(&self, output: Output) -> Result<(), ConnectionClosed> {
        let bytes = output.queued_bytes();
        let flow_controlled = output.flow_controlled();
        let mut queued = Some(Queued {
            output,
            bytes,
            flow_controlled,
        });
        loop {
            let space = self.0.space.notified();
            tokio::pin!(space);
            // Register the waiter before checking the condition so a record
            // that leaves between the check and `.await` cannot lose the wakeup.
            space.as_mut().enable();
            {
                let mut state = mutex_lock(&self.0.state);
                if state.closed {
                    return Err(ConnectionClosed);
                }
                if state.has_room(bytes, flow_controlled) {
                    state.bytes += bytes;
                    state.records.extend(queued.take());
                    self.0.metrics.enqueued(bytes);
                    break;
                }
            }
            space.await;
        }
        self.0.ready.notify_one();
        Ok(())
    }

    /// Answer a command. Returns false once the client is gone.
    pub(crate) async fn respond(&self, response: RpcResponse) -> bool {
        self.send(Output::Record(RpcOutputRecord::Response(response)))
            .await
            .is_ok()
    }
}

impl SideQuestionOutput for ConnectionOutbound {
    fn send(&self, record: RpcOutputRecord) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            ConnectionOutbound::send(self, Output::Record(record))
                .await
                .is_ok()
        })
    }
}

pub(crate) enum NextOutput {
    /// One record as the client receives it.
    Record {
        json: String,
        /// Whether the client's credit covers this record.
        flow_controlled: bool,
    },
    /// Nothing may be sent now. The `ready` notification follows.
    Empty,
    /// A record no message can carry. The connection cannot go on without
    /// leaving a gap the client would not notice.
    Unencodable,
}

impl ConnectionOutput {
    /// Take the next record this client receives. Without `credit`, replies
    /// and interactions pass the output that waits for it.
    pub(crate) fn try_next(&mut self, credit: bool) -> NextOutput {
        loop {
            let (queued, received) = {
                let mut state = mutex_lock(&self.0.state);
                let Some(queued) = state.take(credit) else {
                    return NextOutput::Empty;
                };
                state.bytes -= queued.bytes;
                self.0.metrics.dequeued(queued.bytes);
                let received = match (&queued.output, &state.audience) {
                    (Output::SessionEvent { session_id, record }, Some(audience)) => {
                        audience.receives(*session_id, record)
                    }
                    (Output::SessionEvent { .. }, None) => false,
                    (Output::Record(_) | Output::SetSession { .. }, _) => true,
                };
                if let (Output::SetSession { session_id, .. }, Some(audience)) =
                    (&queued.output, &mut state.audience)
                {
                    audience.session_id = *session_id;
                }
                (queued, received)
            };
            self.0.space.notify_waiters();
            if !received {
                continue;
            }
            let json = match queued.output {
                Output::SetSession { acknowledged, .. } => {
                    let _ = acknowledged.send(());
                    continue;
                }
                Output::Record(record)
                | Output::SessionEvent {
                    record: SessionOutput::Record(record),
                    ..
                } => record_json(&record),
                Output::SessionEvent {
                    session_id,
                    record:
                        SessionOutput::Event {
                            cursor,
                            replayed,
                            event,
                        },
                } => {
                    let json = session_event_json(session_id, cursor, replayed, event.json());
                    (json.len() <= MAX_WEBSOCKET_MESSAGE_BYTES).then_some(json)
                }
            };
            return match json {
                Some(json) => NextOutput::Record {
                    json,
                    flow_controlled: queued.flow_controlled,
                },
                None => NextOutput::Unencodable,
            };
        }
    }

    /// Wait for the next record on a connection without its own flow control.
    /// `None` means the connection cannot go on.
    pub(crate) async fn next(&mut self) -> Option<String> {
        loop {
            match self.try_next(true) {
                NextOutput::Record { json, .. } => return Some(json),
                NextOutput::Unencodable => return None,
                NextOutput::Empty => self.0.ready.notified().await,
            }
        }
    }
}

impl Drop for ConnectionOutput {
    fn drop(&mut self) {
        let records = {
            let mut state = mutex_lock(&self.0.state);
            state.closed = true;
            state.bytes = 0;
            std::mem::take(&mut state.records)
        };
        for queued in &records {
            self.0.metrics.dequeued(queued.bytes);
        }
        self.0
            .metrics
            .attached_sessions
            .fetch_sub(1, Ordering::AcqRel);
        self.0.space.notify_waiters();
    }
}

fn record_json(record: &RpcOutputRecord) -> Option<String> {
    // Serialize once and check the length of the text that is sent.
    let json = serde_json::to_string(record).ok()?;
    let size = json.len();
    if size <= MAX_WEBSOCKET_MESSAGE_BYTES {
        return Some(json);
    }
    drop(json);
    let RpcOutputRecord::Response(response) = record else {
        return None;
    };
    let id = response.id.as_ref().filter(|id| id.len() <= 1024).cloned();
    let replacement = serde_json::to_string(&RpcResponse::failure(
        id,
        response.command.clone(),
        format!(
            "response is {size} bytes; the WebSocket limit is {MAX_WEBSOCKET_MESSAGE_BYTES} bytes"
        ),
    ))
    .ok()?;
    (replacement.len() <= MAX_WEBSOCKET_MESSAGE_BYTES).then_some(replacement)
}

/// The text for a session event that was serialized when it was published.
/// Only the envelope fields are written for this connection; the bytes match
/// serializing the equivalent [`crate::protocol::SessionEventEnvelope`].
fn session_event_json(session_id: SessionId, cursor: u64, replayed: bool, event: &str) -> String {
    // A session ID is a hyphenated UUID, which needs no JSON escaping.
    let session_id = session_id.to_string();
    let cursor = cursor.to_string();
    let mut json = String::with_capacity(event.len() + session_id.len() + cursor.len() + 80);
    json.push_str(r#"{"type":"session_event","sessionId":""#);
    json.push_str(&session_id);
    json.push_str(r#"","cursor":"#);
    json.push_str(&cursor);
    if replayed {
        json.push_str(r#","replayed":true"#);
    }
    json.push_str(r#","event":"#);
    json.push_str(event);
    json.push('}');
    json
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn queue() -> (ConnectionOutbound, ConnectionOutput) {
        output_queue(Arc::default(), Arc::default())
    }

    fn event(text: &str) -> Output {
        Output::Record(RpcOutputRecord::Event(
            json!({"type": "message_update", "text": text}),
        ))
    }

    fn response(id: &str) -> RpcResponse {
        RpcResponse::success(Some(id.to_owned()), "abort", None)
    }

    fn text(next: NextOutput) -> Option<String> {
        match next {
            NextOutput::Record { json, .. } => Some(json),
            _ => None,
        }
    }

    #[tokio::test]
    async fn ordinary_output_leaves_room_for_replies_and_resumes_when_records_leave() {
        let (outbound, mut output) = queue();
        for index in 0..OUTBOUND_CAPACITY - OUTBOUND_CONTROL_RESERVE_RECORDS {
            outbound.send(event(&index.to_string())).await.unwrap();
        }
        let blocked = outbound.send(event("blocked"));
        tokio::pin!(blocked);
        assert!(
            futures_util::poll!(blocked.as_mut()).is_pending(),
            "an ordinary event must wait while only reserved slots remain"
        );
        assert!(outbound.respond(response("reply")).await);
        assert!(text(output.try_next(true)).is_some());
        assert!(
            futures_util::poll!(blocked).is_pending(),
            "still at the reserve"
        );
        assert!(text(output.try_next(true)).is_some());
        outbound.send(event("resumed")).await.unwrap();
    }

    #[tokio::test]
    async fn a_client_without_credit_receives_replies_ahead_of_output_kept_in_order() {
        let (outbound, mut output) = queue();
        outbound.send(event("first")).await.unwrap();
        outbound.send(event("second")).await.unwrap();
        assert!(outbound.respond(response("reply")).await);

        assert!(text(output.try_next(false)).unwrap().contains("reply"));
        assert!(matches!(output.try_next(false), NextOutput::Empty));
        assert!(text(output.try_next(true)).unwrap().contains("first"));
        assert!(text(output.try_next(true)).unwrap().contains("second"));
    }

    #[tokio::test]
    async fn one_full_queue_does_not_hold_back_another_and_closing_releases_its_producer() {
        let metrics = Arc::new(ConnectionQueueMetrics::default());
        let (slow, slow_output) = output_queue(Arc::default(), Arc::clone(&metrics));
        let (other, _other_output) = output_queue(Arc::default(), Arc::clone(&metrics));
        slow.send(event(&"x".repeat(OUTBOUND_MAX_BYTES)))
            .await
            .unwrap();
        let blocked = slow.send(event("blocked"));
        tokio::pin!(blocked);
        assert!(futures_util::poll!(blocked.as_mut()).is_pending());

        other.send(event("independent")).await.unwrap();
        assert_eq!(metrics.totals().current_records, 2);

        drop(slow_output);
        assert!(blocked.await.is_err());
        assert_eq!(metrics.totals().current_records, 1);
        assert_eq!(metrics.totals().total_records, 2);
        assert!(metrics.totals().peak_bytes > OUTBOUND_MAX_BYTES);
    }

    #[test]
    fn oversized_responses_are_replaced_with_a_correlated_failure() {
        let json = record_json(&RpcOutputRecord::Response(RpcResponse::success(
            Some("big".to_owned()),
            "get_messages",
            Some(json!("x".repeat(MAX_WEBSOCKET_MESSAGE_BYTES))),
        )))
        .expect("an oversized response is replaced, not dropped");
        let replacement: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(replacement["id"], "big");
        assert_eq!(replacement["success"], false);
        assert!(
            replacement["error"]
                .as_str()
                .unwrap()
                .contains("the WebSocket limit")
        );
    }
}
