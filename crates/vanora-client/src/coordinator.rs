//! Reconnecting session transport for native App clients.
//!
//! The coordinator owns a session socket, keeps its event cursor, and
//! reconnects with bounded exponential backoff until the server rejects access
//! or reports that the session no longer exists. Its update channel is bounded;
//! if the App stops draining updates, the socket reader backpressures instead
//! of dropping records. Commands are never automatically replayed. On resync,
//! the coordinator emits `RequestOutcomeUnknown` for sent commands without a
//! response and fetches persisted session state, messages, and tree. The
//! server persists bounded request-ID fingerprints and outcomes, while its
//! response replay cache remains worker-memory scoped. Callers can reuse a
//! stable `requestId` for an explicit retry, but must inspect history after an
//! unknown outcome before issuing a new operation ID. Persisted cursors should
//! only be reused alongside matching local session state.

use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::sync::{mpsc, oneshot};
use vanora_protocol::{
    GetMessagesResult, GetTreeResult, MAX_RPC_REQUEST_ID_BYTES, MAX_WEBSOCKET_MESSAGE_BYTES,
    RpcCommand, RpcInputRecord, RpcOutputRecord, RpcRequestEnvelope, RpcResponse, RpcSessionState,
    serialized_json_size,
};

use crate::{
    RemoteServerClient, RemoteServerHttpError, RemoteServerHttpErrorCode, RemoteSessionReader,
    RemoteSessionWriter, serialized_record_size,
};

const COMMAND_CHANNEL_CAPACITY: usize = 64;
const UPDATE_CHANNEL_CAPACITY: usize = 128;
const MAX_OUTSTANDING_REQUESTS: usize = 256;
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_millis(250);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(5);
const SNAPSHOT_ID_PREFIX: &str = "vanora-client-internal-snapshot";

static NEXT_SNAPSHOT_ID: AtomicU64 = AtomicU64::new(1);

/// Owns one reconnecting remote session stream.
///
/// Create it with [`RemoteSessionCoordinator::spawn`], then continuously drain
/// [`Self::next_update`]. Both command and update channels are bounded, so a
/// slow App naturally backpressures the actor. No records are silently
/// discarded by a full update queue; the server's cursor journal can request
/// a snapshot if the connection subsequently falls behind.
pub struct RemoteSessionCoordinator {
    commands: mpsc::Sender<ActorCommand>,
    updates: mpsc::Receiver<RemoteSessionUpdate>,
}

impl RemoteSessionCoordinator {
    /// Start the session actor inside the current Tokio runtime.
    ///
    /// Pass `after_cursor` only with the matching local session state. Passing
    /// `None` asks the coordinator to establish a fresh snapshot; a cursor
    /// without its corresponding local history cannot by itself reconstruct
    /// the App's view.
    pub fn spawn(
        client: RemoteServerClient,
        session_id: impl Into<String>,
        after_cursor: Option<u64>,
    ) -> Result<Self> {
        let session_id = session_id.into();
        if session_id.is_empty() {
            bail!("Vanora session ID must not be empty");
        }
        let runtime = tokio::runtime::Handle::try_current()
            .context("start a Vanora session coordinator inside a Tokio runtime")?;
        let (command_tx, command_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (update_tx, update_rx) = mpsc::channel(UPDATE_CHANNEL_CAPACITY);
        runtime.spawn(run_actor(
            client,
            session_id,
            after_cursor,
            command_rx,
            update_tx,
        ));
        Ok(Self {
            commands: command_tx,
            updates: update_rx,
        })
    }

    /// Send one raw RPC input record once. It is never queued for reconnect.
    /// Give commands a correlation `id` if the App needs an
    /// `RequestOutcomeUnknown` update when their response is lost. An error
    /// means the write failed; the server may still have received the record,
    /// so reconcile session history before deciding to submit again.
    pub async fn send_record(&self, record: RpcInputRecord) -> Result<()> {
        let size = serialized_record_size(&record)?;
        if size > MAX_WEBSOCKET_MESSAGE_BYTES {
            bail!(
                "Vanora WebSocket record is {size} bytes; limit is {MAX_WEBSOCKET_MESSAGE_BYTES} bytes"
            );
        }
        self.send_command(|response| ActorCommand::SendRecord { record, response })
            .await
    }

    /// Send a command once through the server's stable request ID envelope.
    ///
    /// The actor does not retry this request. After a reconnect with no resync,
    /// the caller may explicitly repeat the exact command with the same
    /// `requestId` if it knows continuity with the same worker is intact and
    /// has not already received `RequestOutcomeUnknown` for that ID. A later
    /// `SameWorker` status after recovery only proves continuity from that
    /// newer point; it does not restore an old response body from the
    /// worker-memory replay cache. The server's persisted claim still prevents
    /// a duplicate request ID from dispatching the operation again.
    /// The command needs an RPC response ID so the coordinator can clear its
    /// outstanding marker. `new_session`, `fork`, and `clone` are not accepted
    /// by the server's idempotency envelope. The server retains request claims
    /// for 15 minutes after completion; after a restart, a repeated ID returns
    /// an unknown/completed failure without dispatching the operation again.
    /// The response body is not persisted, so recover the result from session
    /// history/state. Oversized cached responses may also return a
    /// non-replayed failure.
    /// The coordinator reserves command IDs beginning with
    /// `vanora-client-internal-snapshot` for its own read requests.
    pub async fn send_request(
        &self,
        request_id: impl Into<String>,
        command: RpcCommand,
    ) -> Result<()> {
        let request_id = request_id.into();
        validate_request(&request_id, &command)?;
        let envelope = RpcRequestEnvelope::new(request_id.clone(), command.clone());
        let size = serialized_json_size(&envelope)?;
        if size > MAX_WEBSOCKET_MESSAGE_BYTES {
            bail!(
                "Vanora WebSocket request is {size} bytes; limit is {MAX_WEBSOCKET_MESSAGE_BYTES} bytes"
            );
        }
        self.send_command(|response| ActorCommand::SendRequest {
            request_id,
            command,
            response,
        })
        .await
    }

    /// Receive the next connection, snapshot, or server record update.
    pub async fn next_update(&mut self) -> Option<RemoteSessionUpdate> {
        self.updates.recv().await
    }

    /// Close the active socket and stop reconnecting.
    ///
    /// Closing the update receiver first wakes the actor if it is backpressured
    /// by a full update queue. Updates already buffered can still be drained
    /// with [`Self::next_update`].
    pub async fn close(&mut self) -> Result<()> {
        self.updates.close();
        let (response, receiver) = oneshot::channel();
        if self
            .commands
            .send(ActorCommand::Close { response })
            .await
            .is_err()
        {
            return Ok(());
        }
        match receiver.await {
            Ok(result) => result.map_err(anyhow::Error::msg),
            Err(_) => Ok(()),
        }
    }

    async fn send_command(
        &self,
        make: impl FnOnce(oneshot::Sender<std::result::Result<(), String>>) -> ActorCommand,
    ) -> Result<()> {
        let (response, receiver) = oneshot::channel();
        self.commands
            .send(make(response))
            .await
            .context("Vanora session coordinator has stopped")?;
        receiver
            .await
            .context("Vanora session coordinator dropped a command result")?
            .map_err(anyhow::Error::msg)
    }
}

/// Updates emitted by a [`RemoteSessionCoordinator`].
#[derive(Clone, Debug)]
pub enum RemoteSessionUpdate {
    Connection(RemoteSessionConnectionStatus),
    /// Clear the App's pending-ask/permission UI before applying subsequent
    /// `InteractionRequest` and `InteractionResolved` records.
    PendingInteractionsReset,
    /// A server RPC response, ask/permission record, or runtime event. Record
    /// order matches the WebSocket receive order.
    Record(RpcOutputRecord),
    /// Fresh persisted state fetched with separate read-only RPCs. These reads
    /// are not an atomic transaction; use subsequent records to apply changes
    /// that race with the snapshot.
    Snapshot(Box<RemoteSessionSnapshot>),
    SnapshotFailed {
        error: String,
    },
    /// A sent command had no response when the stream required resynchronizing.
    /// Its side effect is unknown; inspect the snapshot/history before deciding
    /// whether to submit anything again.
    RequestOutcomeUnknown {
        request_id: Option<String>,
        command_id: String,
        command: String,
    },
}

/// Connection state reported by the coordinator.
#[derive(Clone, Debug)]
pub enum RemoteSessionConnectionStatus {
    Connecting {
        attempt: u32,
    },
    Connected {
        session_id: String,
        after_cursor: Option<u64>,
    },
    Ready {
        cursor: Option<u64>,
        /// Whether the protocol proves the same worker still owns the session,
        /// or the App must use the recovered snapshot as its state boundary.
        continuity: RemoteSessionContinuity,
    },
    Resyncing {
        cursor: Option<u64>,
    },
    Disconnected {
        error: String,
        retry_in: Duration,
    },
    /// A terminal HTTP rejection. The coordinator stops after this update.
    Rejected {
        error: RemoteServerHttpError,
    },
}

/// What the reconnect handshake proves about the session worker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoteSessionContinuity {
    /// First connection made by this coordinator.
    Initial,
    /// Cursor replay completed without resync; the same worker still owns the
    /// session, so the caller may explicitly retry a request created on/after
    /// this continuity point and receive its bounded cached response. The
    /// persisted request claim also protects retries after recovery, but does
    /// not restore the response body or resolve a previously unknown outcome.
    SameWorker,
    /// A snapshot restored session state, but the same worker is not proven.
    /// Persistent request claims still prevent duplicate execution; inspect
    /// state/history before submitting a replacement with a new request ID.
    Recovered,
}

/// Recovered server-side session state and active-branch contents.
#[derive(Clone, Debug)]
pub struct RemoteSessionSnapshot {
    pub session_id: String,
    pub cursor: Option<u64>,
    pub state: RpcSessionState,
    pub messages: GetMessagesResult,
    pub tree: GetTreeResult,
}

enum ActorCommand {
    SendRecord {
        record: RpcInputRecord,
        response: oneshot::Sender<std::result::Result<(), String>>,
    },
    SendRequest {
        request_id: String,
        command: RpcCommand,
        response: oneshot::Sender<std::result::Result<(), String>>,
    },
    Close {
        response: oneshot::Sender<std::result::Result<(), String>>,
    },
}

struct OutstandingRequest {
    request_id: Option<String>,
    command: RpcCommand,
}

struct SnapshotAssembly {
    state_id: String,
    messages_id: String,
    tree_id: String,
    state: Option<RpcSessionState>,
    messages: Option<GetMessagesResult>,
    tree: Option<GetTreeResult>,
}

enum ActorExit {
    Closed,
    Stopped,
    Disconnected { error: String, stable: bool },
}

async fn run_actor(
    client: RemoteServerClient,
    session_id: String,
    mut cursor: Option<u64>,
    mut commands: mpsc::Receiver<ActorCommand>,
    updates: mpsc::Sender<RemoteSessionUpdate>,
) {
    let mut outstanding = HashMap::<(String, String), OutstandingRequest>::new();
    let mut attempt = 0_u32;
    let mut retry_delay = INITIAL_RECONNECT_DELAY;
    let mut needs_snapshot = cursor.is_none();
    let mut connected_once = false;

    loop {
        attempt = attempt.saturating_add(1);
        if !emit(
            &updates,
            RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Connecting { attempt }),
        )
        .await
        {
            return;
        }

        let resume_after = cursor;
        let previously_connected = connected_once;
        let connect = client.connect_session_after(&session_id, resume_after);
        tokio::pin!(connect);
        let connection = loop {
            tokio::select! {
                biased;
                command = commands.recv() => {
                    match command {
                        Some(ActorCommand::Close { response }) => {
                            let _ = response.send(Ok(()));
                            return;
                        }
                        Some(command) => reject_disconnected(command),
                        None => return,
                    }
                }
                result = &mut connect => break result,
            }
        };

        let (mut writer, mut reader) = match connection {
            Ok(connection) => {
                if !emit(
                    &updates,
                    RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Connected {
                        session_id: session_id.clone(),
                        after_cursor: resume_after,
                    }),
                )
                .await
                    || !emit(&updates, RemoteSessionUpdate::PendingInteractionsReset).await
                {
                    return;
                }
                if previously_connected && resume_after.is_none() {
                    needs_snapshot = true;
                    if !outstanding.is_empty()
                        && !report_outstanding_unknown(&mut outstanding, &updates).await
                    {
                        return;
                    }
                }
                connected_once = true;
                connection.into_parts()
            }
            Err(error) => {
                let http_error = error.downcast_ref::<RemoteServerHttpError>();
                if let Some(&http_error) = http_error.filter(|error| is_terminal_rejection(error)) {
                    emit(
                        &updates,
                        RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Rejected {
                            error: http_error,
                        }),
                    )
                    .await;
                    return;
                }
                let retry_in = retry_delay
                    .max(
                        http_error
                            .and_then(RemoteServerHttpError::retry_after)
                            .unwrap_or_default(),
                    )
                    .min(MAX_RECONNECT_DELAY);
                if !emit_disconnected(&updates, &format!("{error:#}"), retry_in).await {
                    return;
                }
                if !wait_retry_or_close(&mut commands, retry_in).await {
                    return;
                }
                retry_delay = next_retry_delay(retry_delay);
                continue;
            }
        };

        let mut snapshot = None;
        if needs_snapshot
            && let Err(error) = start_snapshot(&mut writer, &mut snapshot).await
            && !emit(&updates, RemoteSessionUpdate::SnapshotFailed { error }).await
        {
            return;
        }

        match run_connected(ConnectedRun {
            session_id: &session_id,
            resume_after,
            previously_connected,
            cursor: &mut cursor,
            needs_snapshot: &mut needs_snapshot,
            writer: &mut writer,
            reader: &mut reader,
            commands: &mut commands,
            updates: &updates,
            outstanding: &mut outstanding,
            snapshot: &mut snapshot,
        })
        .await
        {
            ActorExit::Closed => {
                let _ = writer.close().await;
                return;
            }
            ActorExit::Stopped => return,
            ActorExit::Disconnected { error, stable } => {
                if !report_outstanding_unknown(&mut outstanding, &updates).await {
                    return;
                }
                if !stable {
                    retry_delay = next_retry_delay(retry_delay);
                } else {
                    retry_delay = INITIAL_RECONNECT_DELAY;
                }
                if !emit_disconnected(&updates, &error, retry_delay).await {
                    return;
                }
                if !wait_retry_or_close(&mut commands, retry_delay).await {
                    return;
                }
            }
        }
    }
}

struct ConnectedRun<'a> {
    session_id: &'a str,
    resume_after: Option<u64>,
    previously_connected: bool,
    cursor: &'a mut Option<u64>,
    needs_snapshot: &'a mut bool,
    writer: &'a mut RemoteSessionWriter,
    reader: &'a mut RemoteSessionReader,
    commands: &'a mut mpsc::Receiver<ActorCommand>,
    updates: &'a mpsc::Sender<RemoteSessionUpdate>,
    outstanding: &'a mut HashMap<(String, String), OutstandingRequest>,
    snapshot: &'a mut Option<SnapshotAssembly>,
}

async fn run_connected(context: ConnectedRun<'_>) -> ActorExit {
    let ConnectedRun {
        session_id,
        resume_after,
        previously_connected,
        cursor,
        needs_snapshot,
        writer,
        reader,
        commands,
        updates,
        outstanding,
        snapshot,
    } = context;
    let mut stream_ready = false;
    let mut stable = false;
    let mut resync_pending = false;
    let mut stream_control_seen = false;
    let mut require_snapshot_before_ready = previously_connected && *needs_snapshot;

    loop {
        tokio::select! {
            biased;
            command = commands.recv() => {
                let Some(command) = command else {
                    return ActorExit::Closed;
                };
                match command {
                    ActorCommand::Close { response } => {
                        if !updates.is_closed()
                            && !report_outstanding_unknown(outstanding, updates).await
                        {
                            let result = writer
                                .close()
                                .await
                                .map_err(|error| format!("close remote WebSocket: {error:#}"));
                            let _ = response.send(result);
                            return ActorExit::Stopped;
                        }
                        let result = writer.close().await.map_err(|error| format!("close remote WebSocket: {error:#}"));
                        let _ = response.send(result);
                        return ActorExit::Stopped;
                    }
                    ActorCommand::SendRecord { record, response } => {
                        if !stream_ready {
                            let _ = response.send(Err("remote session is not ready; record was not queued".to_owned()));
                            continue;
                        }
                        let tracked = track_raw_command(outstanding, &record);
                        if let Err(error) = tracked {
                            let _ = response.send(Err(error));
                            continue;
                        }
                        match writer.send_record(record).await {
                            Ok(()) => {
                                let _ = response.send(Ok(()));
                            }
                            Err(error) => {
                                let error = format!("send remote RPC record: {error:#}");
                                let _ = response.send(Err(error.clone()));
                                return ActorExit::Disconnected { error, stable };
                            }
                        }
                    }
                    ActorCommand::SendRequest { request_id, command, response } => {
                        if !stream_ready {
                            let _ = response.send(Err("remote session is not ready; request was not queued".to_owned()));
                            continue;
                        }
                        if let Err(error) = track_idempotent_command(outstanding, &request_id, &command) {
                            let _ = response.send(Err(error));
                            continue;
                        }
                        match writer.send_request(request_id, command).await {
                            Ok(()) => {
                                let _ = response.send(Ok(()));
                            }
                            Err(error) => {
                                let error = format!("send idempotent remote RPC request: {error:#}");
                                let _ = response.send(Err(error.clone()));
                                return ActorExit::Disconnected { error, stable };
                            }
                        }
                    }
                }
            }
            record = reader.receive_record() => {
                let record = match record {
                    Ok(Some(record)) => record,
                    Ok(None) => return ActorExit::Disconnected {
                        error: "remote session WebSocket closed".to_owned(),
                        stable,
                    },
                    Err(error) => return ActorExit::Disconnected {
                        error: format!("read remote session WebSocket: {error:#}"),
                        stable,
                    },
                };
                let previous_cursor = *cursor;
                if reader.last_event_cursor().is_some() {
                    *cursor = reader.last_event_cursor();
                }
                let (explicit_resync, stream_control) = record_control(&record);
                let cursor_regressed = stream_control
                    && previous_cursor.zip(*cursor).is_some_and(|(previous, current)| current < previous);
                let cursor_gap = matches!(&record, RpcOutputRecord::SessionEvent(_))
                    && !explicit_resync
                    && !stream_control
                    && previous_cursor.zip(*cursor).is_some_and(|(previous, current)| {
                        current > previous.saturating_add(1)
                    });
                let duplicate_event = matches!(&record, RpcOutputRecord::SessionEvent(_))
                    && !explicit_resync
                    && !stream_control
                    && previous_cursor.zip(*cursor).is_some_and(|(previous, current)| current <= previous);
                if duplicate_event {
                    continue;
                }
                let resync = explicit_resync || cursor_regressed || cursor_gap;
                if resync {
                    stream_ready = false;
                    resync_pending = true;
                    require_snapshot_before_ready = true;
                    *needs_snapshot = true;
                    if !reset_pending_and_report_unknown(outstanding, updates).await
                        || !emit(
                            updates,
                            RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Resyncing {
                                cursor: *cursor,
                            }),
                        ).await
                    {
                        return ActorExit::Closed;
                    }
                    if let Err(error) = start_snapshot(writer, snapshot).await {
                        *snapshot = None;
                        if !emit(updates, RemoteSessionUpdate::SnapshotFailed { error }).await {
                            return ActorExit::Closed;
                        }
                        return ActorExit::Disconnected {
                            error: "could not request a session snapshot after resync".to_owned(),
                            stable,
                        };
                    }
                } else if stream_control {
                    stream_control_seen = true;
                    stable = true;
                    if !resync_pending
                        && (!require_snapshot_before_ready || !*needs_snapshot)
                    {
                        stream_ready = true;
                        if !emit(
                            updates,
                            RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Ready {
                                cursor: *cursor,
                                continuity: ready_continuity(resume_after, previously_connected),
                            }),
                        ).await {
                            return ActorExit::Closed;
                        }
                    }
                    if *needs_snapshot
                        && snapshot.is_none()
                        && let Err(error) = start_snapshot(writer, snapshot).await
                    {
                        if !emit(updates, RemoteSessionUpdate::SnapshotFailed { error }).await {
                            return ActorExit::Closed;
                        }
                        if require_snapshot_before_ready {
                            return ActorExit::Disconnected {
                                error: "could not request the required session recovery snapshot".to_owned(),
                                stable,
                            };
                        }
                    }
                }

                match record {
                    RpcOutputRecord::Response(response)
                        if is_internal_snapshot_id(response.id.as_deref()) =>
                    {
                        match snapshot_response(
                            response,
                            snapshot,
                            session_id,
                            *cursor,
                        ) {
                            SnapshotResponse::Ignored => {}
                            SnapshotResponse::Partial => {}
                            SnapshotResponse::Failed(error) => {
                                *needs_snapshot = true;
                                if !emit(updates, RemoteSessionUpdate::SnapshotFailed { error }).await {
                                    return ActorExit::Closed;
                                }
                                if resync_pending || require_snapshot_before_ready {
                                    return ActorExit::Disconnected {
                                        error: "required session recovery snapshot failed".to_owned(),
                                        stable,
                                    };
                                }
                            }
                            SnapshotResponse::Complete(value) => {
                                *needs_snapshot = false;
                                stable = true;
                                if resync_pending
                                    || (stream_control_seen && require_snapshot_before_ready)
                                {
                                    // Resync controls intentionally have no
                                    // following event_stream_ready record.
                                    let continuity = if resync_pending {
                                        RemoteSessionContinuity::Recovered
                                    } else {
                                        ready_continuity(resume_after, previously_connected)
                                    };
                                    stream_ready = true;
                                    resync_pending = false;
                                    require_snapshot_before_ready = false;
                                    stable = true;
                                    if !emit(
                                        updates,
                                        RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Ready {
                                            cursor: *cursor,
                                            continuity,
                                        }),
                                    ).await {
                                        return ActorExit::Closed;
                                    }
                                }
                                if !emit(
                                    updates,
                                    RemoteSessionUpdate::Snapshot(Box::new(*value)),
                                )
                                .await
                                {
                                    return ActorExit::Closed;
                                }
                            }
                        }
                    }
                    RpcOutputRecord::Response(response) => {
                        clear_outstanding(outstanding, &response);
                        if !emit(updates, RemoteSessionUpdate::Record(
                            RpcOutputRecord::Response(response)
                        )).await {
                            return ActorExit::Closed;
                        }
                    }
                    other => {
                        if !emit(updates, RemoteSessionUpdate::Record(other)).await {
                            return ActorExit::Closed;
                        }
                    }
                }
            }
        }
    }
}

fn record_control(record: &RpcOutputRecord) -> (bool, bool) {
    let event_type = match record {
        RpcOutputRecord::SessionEvent(envelope) => envelope
            .event
            .get("type")
            .and_then(serde_json::Value::as_str),
        RpcOutputRecord::Event(event) => event.get("type").and_then(serde_json::Value::as_str),
        _ => None,
    };
    (
        event_type == Some("server_resync_required"),
        event_type == Some("server_event_stream_ready"),
    )
}

fn ready_continuity(
    resume_after: Option<u64>,
    previously_connected: bool,
) -> RemoteSessionContinuity {
    if resume_after.is_some() {
        RemoteSessionContinuity::SameWorker
    } else if previously_connected {
        RemoteSessionContinuity::Recovered
    } else {
        RemoteSessionContinuity::Initial
    }
}

fn track_raw_command(
    outstanding: &mut HashMap<(String, String), OutstandingRequest>,
    record: &RpcInputRecord,
) -> std::result::Result<(), String> {
    let RpcInputRecord::Command(command) = record else {
        return Ok(());
    };
    let Some(id) = command.id().filter(|id| !id.is_empty()) else {
        return Ok(());
    };
    if is_internal_snapshot_id(Some(id)) {
        return Err(
            "RPC command IDs beginning with vanora-client-internal-snapshot are reserved"
                .to_owned(),
        );
    }
    track_outstanding(outstanding, id, command, None)
}

fn track_idempotent_command(
    outstanding: &mut HashMap<(String, String), OutstandingRequest>,
    request_id: &str,
    command: &RpcCommand,
) -> std::result::Result<(), String> {
    validate_request(request_id, command).map_err(|error| format!("{error:#}"))?;
    let id = command.id().expect("request validation requires an ID");
    if let Some((key, existing)) = outstanding
        .iter()
        .find(|(_, existing)| existing.request_id.as_deref() == Some(request_id))
    {
        if command_request_payload(&existing.command)? != command_request_payload(command)? {
            return Err(format!(
                "request ID {request_id:?} is already used by an unacknowledged different RPC payload"
            ));
        }
        let key = (*key).clone();
        let next_key = (command.command_name().to_owned(), id.to_owned());
        if key != next_key && outstanding.contains_key(&next_key) {
            return Err(format!(
                "RPC correlation ID {id:?} is already used by another unacknowledged command"
            ));
        }
        outstanding.remove(&key);
    }
    track_outstanding(outstanding, id, command, Some(request_id.to_owned()))
}

fn command_request_payload(command: &RpcCommand) -> std::result::Result<serde_json::Value, String> {
    let mut value = serde_json::to_value(command)
        .map_err(|error| format!("serialize request for local correlation: {error}"))?;
    if let Some(object) = value.as_object_mut() {
        object.remove("id");
    }
    Ok(value)
}

fn track_outstanding(
    outstanding: &mut HashMap<(String, String), OutstandingRequest>,
    id: &str,
    command: &RpcCommand,
    request_id: Option<String>,
) -> std::result::Result<(), String> {
    let key = (command.command_name().to_owned(), id.to_owned());
    if let Some(existing) = outstanding.get(&key) {
        return if existing.command == *command && existing.request_id == request_id {
            Ok(())
        } else {
            Err(format!(
                "RPC correlation ID {id:?} is already used by an unacknowledged command"
            ))
        };
    }
    if outstanding.len() >= MAX_OUTSTANDING_REQUESTS {
        return Err(format!(
            "the coordinator already tracks {MAX_OUTSTANDING_REQUESTS} unacknowledged RPC commands"
        ));
    }
    outstanding.insert(
        key,
        OutstandingRequest {
            request_id,
            command: command.clone(),
        },
    );
    Ok(())
}

fn clear_outstanding(
    outstanding: &mut HashMap<(String, String), OutstandingRequest>,
    response: &RpcResponse,
) {
    if let Some(id) = response.id.as_deref() {
        outstanding.remove(&(response.command.clone(), id.to_owned()));
    }
}

async fn reset_pending_and_report_unknown(
    outstanding: &mut HashMap<(String, String), OutstandingRequest>,
    updates: &mpsc::Sender<RemoteSessionUpdate>,
) -> bool {
    if !emit(updates, RemoteSessionUpdate::PendingInteractionsReset).await {
        return false;
    }
    report_outstanding_unknown(outstanding, updates).await
}

async fn report_outstanding_unknown(
    outstanding: &mut HashMap<(String, String), OutstandingRequest>,
    updates: &mpsc::Sender<RemoteSessionUpdate>,
) -> bool {
    let mut requests = outstanding.drain().collect::<Vec<_>>();
    requests.sort_by(|left, right| left.0.cmp(&right.0));
    for ((command_name, command_id), request) in requests {
        if !emit(
            updates,
            RemoteSessionUpdate::RequestOutcomeUnknown {
                request_id: request.request_id,
                command_id,
                command: command_name,
            },
        )
        .await
        {
            return false;
        }
    }
    true
}

async fn start_snapshot(
    writer: &mut RemoteSessionWriter,
    assembly: &mut Option<SnapshotAssembly>,
) -> std::result::Result<(), String> {
    let (state_id, messages_id, tree_id) = next_snapshot_ids();
    *assembly = Some(SnapshotAssembly {
        state_id: state_id.clone(),
        messages_id: messages_id.clone(),
        tree_id: tree_id.clone(),
        state: None,
        messages: None,
        tree: None,
    });
    for command in [
        RpcCommand::GetState { id: Some(state_id) },
        RpcCommand::GetMessages {
            id: Some(messages_id),
        },
        RpcCommand::GetTree { id: Some(tree_id) },
    ] {
        if let Err(error) = writer.send_record(RpcInputRecord::Command(command)).await {
            *assembly = None;
            return Err(format!("request remote session snapshot: {error:#}"));
        }
    }
    Ok(())
}

enum SnapshotResponse {
    Ignored,
    Partial,
    Complete(Box<RemoteSessionSnapshot>),
    Failed(String),
}

#[derive(Clone, Copy)]
enum SnapshotField {
    State,
    Messages,
    Tree,
}

fn snapshot_response(
    response: RpcResponse,
    assembly: &mut Option<SnapshotAssembly>,
    session_id: &str,
    cursor: Option<u64>,
) -> SnapshotResponse {
    let Some(progress) = assembly.as_ref() else {
        return SnapshotResponse::Ignored;
    };
    let target = if response.id.as_deref() == Some(progress.state_id.as_str()) {
        SnapshotField::State
    } else if response.id.as_deref() == Some(progress.messages_id.as_str()) {
        SnapshotField::Messages
    } else if response.id.as_deref() == Some(progress.tree_id.as_str()) {
        SnapshotField::Tree
    } else {
        return SnapshotResponse::Ignored;
    };
    if !response.success {
        *assembly = None;
        return SnapshotResponse::Failed(
            response
                .error
                .unwrap_or_else(|| format!("server rejected snapshot command {}", target.name())),
        );
    }
    let Some(data) = response.data else {
        *assembly = None;
        return SnapshotResponse::Failed(format!(
            "server returned no data for snapshot command {}",
            target.name()
        ));
    };
    let Some(progress) = assembly.as_mut() else {
        return SnapshotResponse::Ignored;
    };
    let result = match target {
        SnapshotField::State => serde_json::from_value::<RpcSessionState>(data)
            .map(|state| progress.state = Some(state))
            .map_err(|error| format!("decode remote session state snapshot: {error}")),
        SnapshotField::Messages => serde_json::from_value::<GetMessagesResult>(data)
            .map(|messages| progress.messages = Some(messages))
            .map_err(|error| format!("decode remote session messages snapshot: {error}")),
        SnapshotField::Tree => serde_json::from_value::<GetTreeResult>(data)
            .map(|tree| progress.tree = Some(tree))
            .map_err(|error| format!("decode remote session tree snapshot: {error}")),
    };
    if let Err(error) = result {
        *assembly = None;
        return SnapshotResponse::Failed(error);
    }
    let complete = assembly.as_ref().is_some_and(|progress| {
        progress.state.is_some() && progress.messages.is_some() && progress.tree.is_some()
    });
    if !complete {
        return SnapshotResponse::Partial;
    }
    let progress = assembly.take().expect("complete snapshot remains present");
    SnapshotResponse::Complete(Box::new(RemoteSessionSnapshot {
        session_id: session_id.to_owned(),
        cursor,
        state: progress.state.expect("complete snapshot has state"),
        messages: progress.messages.expect("complete snapshot has messages"),
        tree: progress.tree.expect("complete snapshot has tree"),
    }))
}

impl SnapshotField {
    fn name(self) -> &'static str {
        match self {
            Self::State => "get_state",
            Self::Messages => "get_messages",
            Self::Tree => "get_tree",
        }
    }
}

fn validate_request(request_id: &str, command: &RpcCommand) -> Result<()> {
    if request_id.trim().is_empty() || request_id.len() > MAX_RPC_REQUEST_ID_BYTES {
        bail!("Vanora request ID must contain 1 to {MAX_RPC_REQUEST_ID_BYTES} UTF-8 bytes");
    }
    if command.id().is_none_or(str::is_empty) {
        bail!("retry-safe command requires a non-empty RPC response correlation ID");
    }
    if is_internal_snapshot_id(command.id()) {
        bail!("RPC command IDs beginning with {SNAPSHOT_ID_PREFIX} are reserved");
    }
    if matches!(
        command,
        RpcCommand::NewSession { .. } | RpcCommand::Fork { .. } | RpcCommand::Clone { .. }
    ) {
        bail!("new_session, fork, and clone do not support request ID envelopes");
    }
    Ok(())
}

fn next_snapshot_ids() -> (String, String, String) {
    let sequence = NEXT_SNAPSHOT_ID.fetch_add(1, Ordering::Relaxed);
    let prefix = format!("{SNAPSHOT_ID_PREFIX}-{}-{sequence}", std::process::id());
    (
        format!("{prefix}-state"),
        format!("{prefix}-messages"),
        format!("{prefix}-tree"),
    )
}

fn is_internal_snapshot_id(id: Option<&str>) -> bool {
    id.is_some_and(|id| id.starts_with(SNAPSHOT_ID_PREFIX))
}

fn reject_disconnected(command: ActorCommand) {
    match command {
        ActorCommand::SendRecord { response, .. } => {
            let _ = response.send(Err(
                "remote session is disconnected; record was not queued or replayed".to_owned(),
            ));
        }
        ActorCommand::SendRequest { response, .. } => {
            let _ = response.send(Err(
                "remote session is disconnected; request was not queued or replayed".to_owned(),
            ));
        }
        ActorCommand::Close { response } => {
            let _ = response.send(Ok(()));
        }
    }
}

async fn wait_retry_or_close(commands: &mut mpsc::Receiver<ActorCommand>, delay: Duration) -> bool {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return true,
            command = commands.recv() => match command {
                Some(ActorCommand::Close { response }) => {
                    let _ = response.send(Ok(()));
                    return false;
                }
                Some(command) => reject_disconnected(command),
                None => return false,
            }
        }
    }
}

fn next_retry_delay(current: Duration) -> Duration {
    current.saturating_mul(2).min(MAX_RECONNECT_DELAY)
}

fn is_terminal_rejection(error: &RemoteServerHttpError) -> bool {
    matches!(error.status(), 401 | 403)
        || error.code() == Some(RemoteServerHttpErrorCode::SessionNotFound)
}

async fn emit_disconnected(
    updates: &mpsc::Sender<RemoteSessionUpdate>,
    error: &str,
    retry_in: Duration,
) -> bool {
    emit(
        updates,
        RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Disconnected {
            error: error.to_owned(),
            retry_in,
        }),
    )
    .await
}

async fn emit(updates: &mpsc::Sender<RemoteSessionUpdate>, update: RemoteSessionUpdate) -> bool {
    updates.send(update).await.is_ok()
}
